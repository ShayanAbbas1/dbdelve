use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};

use serde::de::{DeserializeSeed, IgnoredAny, MapAccess, SeqAccess, Visitor};
use serde::{Deserialize, Deserializer, Serialize};

use crate::channel::Channel;
use crate::db::{
    ConnectionConfig, DbError, EditTarget, Engine, ExplainMode, Plugin, QueryResult, RelationKind,
    Row, SshTunnel, Stopped, TokenScope, odbc_string,
};
pub(crate) use secrets::Pending;
use secrets::{Secret, SystemKeychain};

pub(crate) mod chats;
pub(crate) mod driver_migrations;
pub(crate) mod secrets;
pub(crate) mod stable_import;
pub(crate) mod window;

const PROFILES_FILE: &str = "profiles.toml";
/// The buffer file a build before per-tab buffers wrote. Read-only now, and
/// only for tab 0 -- see [`read_scratch`].
const LEGACY_SCRATCH_FILE: &str = ".scratch.sql";
const HISTORY_FILE: &str = ".history.jsonl";
/// How far back the history reads, and what [`compact_history`] leaves on
/// disk once the slack is used up.
pub const HISTORY_DEPTH: usize = 200;
/// How far past [`HISTORY_DEPTH`] the file may run before it is rewritten.
///
/// Rewriting on every run would cost a full write per statement to keep a
/// handful of lines off the end. Letting it drift and compacting in one go
/// amortises that to one rewrite per [`HISTORY_SLACK`] minus
/// [`HISTORY_DEPTH`] runs, and bounds the file either way -- which is what
/// makes reading the whole of it cheap.
const HISTORY_SLACK: usize = HISTORY_DEPTH * 4;
/// A grid past this many rows still runs and displays in full -- this is only
/// how much of it a snapshot keeps on disk, so reopening a tab is instant
/// without the cache growing as large as the result it is caching.
pub const GRID_ROW_CAP: usize = 5_000;

/// Field order is load-bearing: TOML cannot emit a scalar after a table, so
/// every scalar has to precede `ssh` and the `open_queries` and `open_objects`
/// arrays.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(remote = "Self")]
pub struct StoredProfile {
    pub id: String,
    pub name: String,
    pub host: String,
    pub port: Option<u16>,
    pub database: String,
    pub user: String,
    /// libpq's spelling, so a profile file stays readable and a mode dbdelve
    /// stops supporting reads back as a name rather than a number. Defaulted,
    /// so profiles written before TLS existed load as `prefer` — which is what
    /// they were connecting as.
    #[serde(default)]
    pub sslmode: Option<String>,
    #[serde(default)]
    pub root_certificate: Option<String>,
    /// Paths, as `root_certificate` is: the key itself never leaves its file.
    /// Absent for every engine without a client certificate.
    #[serde(default)]
    pub client_certificate: Option<String>,
    #[serde(default)]
    pub client_key: Option<String>,
    /// The engine's slug in memory; SSM adds a non-string guard on disk.
    /// Absent predates a second engine and still means Postgres.
    #[serde(default, getter = "StoredProfile::persisted_engine")]
    pub engine: Option<StoredEngine>,
    /// The built-in dialect a profile on a plugin speaks (`Engine::as_str()`),
    /// and its connection string as typed: a DSN or `key=value;` pairs. Both
    /// absent for every built-in engine.
    #[serde(default)]
    pub speaks: Option<String>,
    #[serde(default)]
    pub connection: Option<String>,
    /// The database file, for SQLite. Absent for a server engine.
    #[serde(default)]
    pub path: Option<String>,
    /// What Snowflake needs beyond the fields it shares with a server engine.
    /// All four absent for every other engine. `private_key` is a path: the
    /// key itself never leaves its file.
    #[serde(default)]
    pub account: Option<String>,
    #[serde(default)]
    pub private_key: Option<String>,
    #[serde(default)]
    pub warehouse: Option<String>,
    #[serde(default)]
    pub role: Option<String>,
    /// What MongoDB needs beyond a server engine's fields: whether the host is
    /// an SRV name, and the connection string's options as typed. Both absent
    /// for every other engine.
    #[serde(default)]
    pub srv: Option<bool>,
    #[serde(default)]
    pub options: Option<String>,
    /// MongoDB's database to log in to, once Select Database has moved the
    /// profile off it. Absent until then, and for every other engine.
    #[serde(default)]
    pub login_database: Option<String>,
    /// The AWS profile and region a MongoDB login signed with AWS credentials
    /// resolves them with. Names, never the credentials. Absent is the AWS
    /// SDK's own choice of each, and every other engine.
    #[serde(default)]
    pub aws_profile: Option<String>,
    #[serde(default)]
    pub aws_region: Option<String>,
    /// The schema unqualified names resolve in first, as picked in the
    /// titlebar. Absent leaves the server's `search_path` as it is, which is
    /// what every profile written before it could be picked connected with.
    #[serde(default)]
    pub schema: Option<String>,
    /// The connection service file section a Postgres profile names. Absent
    /// is every other profile, which spells out where it connects.
    #[serde(default)]
    pub service: Option<String>,
    /// The editor's zoom, back when it was a per-profile setting. Read only:
    /// the live value is [`StoredSettings::editor_font_size`] now, and this is
    /// what the migration seeds it from for anyone upgrading -- dropping the
    /// field would take their zoom with it on the next save.
    #[serde(default)]
    pub editor_font_size: Option<f32>,
    /// Seconds a statement may run before the engine stops it, or 0 / absent
    /// for no limit. Absent is a profile written before the field existed, and
    /// no limit is exactly what it was running with.
    #[serde(default)]
    pub statement_timeout: Option<u32>,
    /// The command a login runs for its password, as typed, and for how many
    /// seconds its output is reused (absent or 0: every login runs it). Both
    /// absent for a profile without one. The output is never written anywhere.
    #[serde(default, deserialize_with = "readable_or_none")]
    pub password_command: Option<String>,
    #[serde(default, deserialize_with = "readable_or_none")]
    pub password_expires: Option<u32>,
    /// The id the next query buffer will be given. Persisted rather than
    /// derived from the open buffers, because deriving it hands a closed tab's
    /// id back out -- and a new buffer with a dead tab's id reads that tab's
    /// snapshot as its own. Absent is a profile written before it was kept, and
    /// the loader falls back to the derived value for one.
    #[serde(default)]
    pub next_query_id: Option<u64>,
    /// `theme::ConnectionColor::slug()`. Absent is a profile written before a
    /// connection could carry one, and reads back as no colour -- which is
    /// exactly how it has always been drawn.
    #[serde(default)]
    pub color: Option<String>,
    /// `sql::Mode::slug()`. Absent is a profile written before modes existed,
    /// and reads back as Read-write -- which is what it has always been
    /// connecting as. Stored as the raw slug and decoded in `restore_profile`
    /// for the same reason `color` is: a value written by a build this one is
    /// older than must cost the user that one field, not every connection in
    /// the file.
    #[serde(default)]
    pub mode: Option<String>,
    /// Whether an agent may reach this connection over MCP. Absent is a
    /// profile written before agents could see any, and reads back as hidden:
    /// every profile that exists before this field does is invisible to agents
    /// after the upgrade. Left out when false, so a hidden profile is written
    /// exactly as it always was. A build without the field ignores the key and
    /// drops it on its next save, which hides the profile -- the safe
    /// direction. Written only by `Workspace::set_agent_visible`, and read from
    /// disk only at load.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub agent_visible: bool,
    /// `sql::Destructive::slug()`, for the kinds whose confirmation this
    /// connection has silenced. Per connection and per kind: silencing DROP on
    /// a scratch database says nothing about whether you want to be asked on
    /// prod. Raw slugs, and an entry this build cannot read is dropped -- that
    /// kind simply keeps asking, which is the safe direction.
    #[serde(default)]
    pub confirmed: Vec<String>,
    /// The name of the one query buffer a profile had, before a profile could
    /// have several. Read only: nothing writes it any more, and it is kept
    /// because every profile on disk today carries its open query here and
    /// removing the field would drop it on the next save.
    #[serde(default)]
    pub open_query: Option<String>,
    /// The rows of the connections tree this profile had open, by row id, in
    /// tree order: complex mode only. Rows, not objects: an id is compared
    /// against the rows a loaded subtree has and never parsed into an action,
    /// so one that names something gone opens nothing. Left out when empty,
    /// which is every profile written before the tree remembered, and every
    /// profile in simple mode. A build without the key drops it on its next
    /// save, and the tree then starts folded.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub open_rows: Vec<String>,
    /// The rows of the connections tree this profile held selected, in the
    /// order they were picked. Same rules as `open_rows`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub selected_rows: Vec<String>,
    /// The `.sql` files last opened or saved on this connection, most
    /// recently used first, each resolved through its links: the sidebar's
    /// Files group. Left out when empty, so a profile without any is written
    /// as before.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub recent_files: Vec<PathBuf>,
    /// The same files in the order each entered the list, which the Files
    /// group can be sorted by. Its own list rather than a reordering of
    /// `recent_files`, which an older build reads as most recently used
    /// first and evicts from the end of.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub recent_added: Vec<PathBuf>,
    /// The databases of the server this profile shows: exact names or `*`/`?`
    /// globs, case ignored. Empty shows every database. A scalar array, so it
    /// comes before `ssh`. Left out when empty, which is every profile written
    /// before the filter existed; a build without the key drops it on its next
    /// save, and the profile then shows everything.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub include_databases: Vec<String>,
    /// The schemas this profile shows, by the same rules as `include_databases`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub include_schemas: Vec<String>,
    /// The relations each schema shows, one entry per schema: see
    /// [`StoredTableFilter`]. Left out when empty, so a profile without any
    /// is written as it always was; a build without the key drops it on its
    /// next save, and the profile then shows every relation. Entries pass
    /// through `Include::with_tables` on load, as the two lists above pass
    /// through `Include::from_stored`.
    #[serde(
        default,
        skip_serializing_if = "Vec::is_empty",
        deserialize_with = "readable_entries"
    )]
    pub include_tables: Vec<StoredTableFilter>,
    /// The slug of the connect-time loads this profile runs; absent is every
    /// load, which is every profile written before the setting existed. A slug
    /// this build cannot read reads as every load, so a newer build's value
    /// costs this one field and nothing else. A scalar, so it comes before `ssh`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub introspection_depth: Option<String>,
    /// User SQL run on connect and on every session beside it, gated first.
    /// Plain text like the query history, not a secret store; a hand-edited
    /// one is judged at every connect, never trusted from disk. A scalar, so
    /// it comes before `ssh`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub startup_script: Option<String>,
    /// Seconds between pings of the sessions this profile holds open, so an
    /// idle cut-off between here and the server does not close them. Absent is
    /// off, which is every profile written before the setting existed; a value
    /// under 10, or on an engine that keeps no session, reads as off. A scalar,
    /// so it comes before `ssh`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub keep_alive_seconds: Option<u32>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub auto_reconnect: bool,
    /// Whole minutes without use after which this profile closes its
    /// sessions. Absent is off, which is every profile written
    /// before the setting existed; 0 reads as off. The unit is in the name so a
    /// later change of unit is a rename. A scalar, so it comes before `ssh`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub idle_timeout_minutes: Option<u32>,
    /// The session time zone this profile connects with: a name or an offset,
    /// checked when read. Absent leaves the server's own. A scalar, so it comes
    /// before `ssh`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub time_zone: Option<String>,
    /// The driver settings this profile sets, allow-listed per engine when
    /// read. An inline array of pairs, never a table, so it stays before
    /// `ssh`. Left out when empty, which is every profile written before the
    /// setting existed.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub driver_properties: Vec<(String, String)>,
    /// The SSH tunnel this profile dials through, or absent for a direct
    /// connection -- which is every profile written before tunnels existed. A
    /// table, so it has to come after every scalar above. Nothing secret is in
    /// it: the key's passphrase and the SSH password are skipped here and kept
    /// in the Keychain.
    #[serde(default)]
    pub ssh: Option<SshTunnel>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ssm: Option<crate::db::SsmTunnel>,
    /// The proxy this profile dials through. Its password is skipped here and
    /// kept in the Keychain.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub proxy: Option<crate::db::proxy::Proxy>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kubernetes: Option<crate::db::K8sTunnel>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cloud_sql: Option<crate::db::CloudSqlTunnel>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub chat_files: bool,
    /// Read-only file grants, explicit even when the profile is visible.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub file_grants: Vec<FileGrant>,
    /// The query buffers this profile had open, in strip order.
    #[serde(default)]
    pub open_queries: Vec<StoredQueryTab>,
    #[serde(default)]
    pub open_objects: Vec<StoredObject>,
    /// The saved dashboards left open. A list of their own, since a build
    /// that does not know it would open one among the objects as a table.
    #[serde(
        default,
        skip_serializing_if = "Vec::is_empty",
        deserialize_with = "readable_entries"
    )]
    pub open_boards: Vec<StoredBoard>,
    /// The explorer's folders and pins, both after the tables above. Left out
    /// when empty, so a profile without any is written as it always was.
    #[serde(
        default,
        skip_serializing_if = "Vec::is_empty",
        deserialize_with = "readable_entries"
    )]
    pub folders: Vec<StoredFolder>,
    /// In the order they were pinned.
    #[serde(
        default,
        skip_serializing_if = "Vec::is_empty",
        deserialize_with = "readable_entries"
    )]
    pub pins: Vec<StoredShortcut>,
    /// Whether each of the explorer's top-level rows was left open, by row
    /// id. A table, so last; left out when empty. A row it does not name
    /// opens as `explorer::root_folds` says.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub folds: BTreeMap<String, bool>,
}

/// Older readers ignore unknown fields, including `ssm` and `proxy`, but
/// their engine field is a string. A table makes them hold this profile back
/// (or refuse the file), even on their plain-reader fallback, before any
/// connection. A proxy's guard is a key no SSM-aware build knows, so one of
/// those holds a proxied profile back too, SSM or not, rather than connecting
/// around the proxy.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(untagged, deny_unknown_fields)]
pub enum StoredEngine {
    Plain(String),
    // A string tag would let older builds open a server path on this machine.
    SshFile { ssh_file: String },
    Ssm { ssm: GuardedEngine },
    Proxy { proxy: GuardedEngine },
    Kubernetes { kubernetes: GuardedEngine },
    CloudSql { cloud_sql: GuardedEngine },
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct GuardedEngine {
    engine: Option<String>,
}

impl std::ops::Deref for StoredEngine {
    type Target = str;

    fn deref(&self) -> &str {
        match self {
            Self::Plain(engine) | Self::SshFile { ssh_file: engine } => engine,
            Self::Ssm { ssm: guarded }
            | Self::Proxy { proxy: guarded }
            | Self::Kubernetes {
                kubernetes: guarded,
            }
            | Self::CloudSql { cloud_sql: guarded } => {
                guarded.engine.as_deref().unwrap_or("postgres")
            }
        }
    }
}

impl From<String> for StoredEngine {
    fn from(engine: String) -> Self {
        Self::Plain(engine)
    }
}

impl From<&str> for StoredEngine {
    fn from(engine: &str) -> Self {
        Self::Plain(engine.to_owned())
    }
}

impl StoredEngine {
    /// `engine` behind the guard a profile with these transports is written
    /// with, or `None` for one that needs none.
    fn guarded(
        engine: Option<&str>,
        ssm: bool,
        proxy: bool,
        kubernetes: bool,
        cloud_sql: bool,
    ) -> Option<Self> {
        let guarded = GuardedEngine {
            engine: engine.map(str::to_owned),
        };
        if cloud_sql {
            Some(Self::CloudSql { cloud_sql: guarded })
        } else if kubernetes {
            Some(Self::Kubernetes {
                kubernetes: guarded,
            })
        } else if proxy {
            Some(Self::Proxy { proxy: guarded })
        } else if ssm {
            Some(Self::Ssm { ssm: guarded })
        } else {
            None
        }
    }
}

impl StoredProfile {
    fn persisted_engine(&self) -> Option<StoredEngine> {
        if matches!(self.engine, Some(StoredEngine::SshFile { .. })) {
            return self.engine.clone();
        }
        StoredEngine::guarded(
            self.engine.as_deref(),
            self.ssm.is_some(),
            self.proxy.is_some(),
            self.kubernetes.is_some(),
            self.cloud_sql.is_some(),
        )
        .or_else(|| self.engine.clone())
    }
}

// The remote derive keeps the field schema in one place. Every serializer,
// including unavailable-profile retention, must write the downgrade guard.
impl Serialize for StoredProfile {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        Self::serialize(self, serializer)
    }
}

impl<'de> Deserialize<'de> for StoredProfile {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let mut profile = Self::deserialize(deserializer)?;
        match &profile.engine {
            Some(StoredEngine::Ssm { .. }) if profile.ssm.is_none() => Err(
                serde::de::Error::custom("SSM engine requires an SSM tunnel"),
            ),
            Some(StoredEngine::Proxy { .. }) if profile.proxy.is_none() => {
                Err(serde::de::Error::custom("proxy engine requires a proxy"))
            }
            Some(StoredEngine::Kubernetes { .. }) if profile.kubernetes.is_none() => Err(
                serde::de::Error::custom("Kubernetes engine requires a Kubernetes tunnel"),
            ),
            Some(StoredEngine::CloudSql { .. }) if profile.cloud_sql.is_none() => Err(
                serde::de::Error::custom("Cloud SQL engine requires a Cloud SQL tunnel"),
            ),
            Some(
                StoredEngine::Ssm { ssm: guarded }
                | StoredEngine::Proxy { proxy: guarded }
                | StoredEngine::Kubernetes {
                    kubernetes: guarded,
                }
                | StoredEngine::CloudSql { cloud_sql: guarded },
            ) => {
                profile.engine = guarded.engine.clone().map(StoredEngine::Plain);
                Ok(profile)
            }
            _ => Ok(profile),
        }
    }
}

/// One schema's table list, as `db::TableFilter` holds it. `database` is left
/// out where the schema has no database over it in the tree.
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
pub struct StoredTableFilter {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub database: Option<String>,
    pub schema: String,
    #[serde(default)]
    pub tables: Vec<String>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
pub struct StoredFolder {
    pub name: String,
    #[serde(
        default,
        skip_serializing_if = "Vec::is_empty",
        deserialize_with = "readable_entries"
    )]
    pub members: Vec<StoredShortcut>,
}

/// Every entry this build can read, less those it cannot: a folder or a pin
/// is only grouping, and one bad entry moving the whole file aside would cost
/// every connection in it.
fn readable_entries<'de, D, T>(deserializer: D) -> Result<Vec<T>, D::Error>
where
    D: Deserializer<'de>,
    T: Deserialize<'de>,
{
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum Entry<T> {
        Read(T),
        Unread(IgnoredAny),
    }
    Ok(Vec::<Entry<T>>::deserialize(deserializer)?
        .into_iter()
        .filter_map(|entry| match entry {
            Entry::Read(entry) => Some(entry),
            Entry::Unread(_) => None,
        })
        .collect())
}

/// The value, or none when this build cannot read it: a bad value costs its
/// one field, not every connection in the file.
fn readable_or_none<'de, D, T>(deserializer: D) -> Result<Option<T>, D::Error>
where
    D: Deserializer<'de>,
    T: Deserialize<'de>,
{
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum Value<T> {
        Read(T),
        Unread(IgnoredAny),
    }
    Ok(match Value::<T>::deserialize(deserializer)? {
        Value::Read(value) => Some(value),
        Value::Unread(_) => None,
    })
}

/// [`readable_or_none`] for `[settings.csv_export]` as a whole, which says in
/// the log that it was dropped. Called only for a key that is there, so none
/// is always a value this build cannot read, and `workspace` then has nothing
/// to say about it. Only a table reads: serde's derive would take an array's
/// elements as the fields in order. The value is never logged.
fn csv_export_or_none<'de, D>(deserializer: D) -> Result<Option<StoredCsvExport>, D::Error>
where
    D: Deserializer<'de>,
{
    let value = readable_or_none::<_, toml::Table>(deserializer)?
        .and_then(|table| toml::Value::Table(table).try_into().ok());
    if value.is_none() {
        // Once: the file is read again at every save and export.
        static WARNED: std::sync::Once = std::sync::Once::new();
        WARNED.call_once(|| {
            tracing::warn!("csv export options in profiles.toml could not be read; using defaults");
        });
    }
    Ok(value)
}

/// One entry in a folder or the pins: a saved query by `query`, a folder by
/// `folder` (a pin only), or else a database object. Every field optional
/// rather than an enum, so an entry a newer build wrote costs that entry, not
/// the file: the loader drops what it cannot read.
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
pub struct StoredShortcut {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub query: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub folder: Option<String>,
    /// Only where the catalog is one database's.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub database: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub schema: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// `explorer::ObjectKind::slug`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kind: Option<String>,
}

/// A chat attachment has no query tab. A tab grant ends with that tab.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct FileGrant {
    pub path: PathBuf,
    pub stamp: String,
    pub tab: Option<u64>,
}

/// One query buffer in the strip. The SQL itself is not here: a file tab's
/// is in its file, an untitled one's in its scratch file, and a file tab's
/// unsaved text in its scratch file too.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct StoredQueryTab {
    pub id: u64,
    /// A saved query's name, as a build before file tabs wrote it. Read once,
    /// into [`Self::path`], kept on the restored tab to tell its scratch from
    /// an older build's, and never written.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// The file this tab is bound to, or absent for an untitled one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<PathBuf>,
    /// For a reconnect prompt only. Never a SQL file binding or a grant.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub data_file_hint: Option<PathBuf>,
    /// Reconnect an unchanged local file without granting agent access.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub data_file_stamp: Option<String>,
    #[serde(default)]
    pub active: bool,
    /// How many of this buffer's queued results are on disk, under
    /// [`queued_grid_key`]. Without the count, a tab that ran five statements
    /// and later two would restore three results it has no statements for:
    /// the later run overwrites the first two files and nothing removes the
    /// rest.
    #[serde(default)]
    pub queued_results: usize,
    /// The database this tab runs on, as the server listed it, or absent for
    /// a tab on the connection's own session. A name the server no longer
    /// has fails the tab's run; it never retargets the tab.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub database: Option<String>,
    /// The schema in that database the tab runs in, where the engine picks one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub schema: Option<String>,
    /// A file tab left with unsaved text: [`crate::sql_file::text_hash`] of
    /// the file's text that text was written against, empty for a file gone.
    /// A file that reads differently at relaunch was changed meanwhile, and
    /// the tab asks. Never absent on such a tab, which is how a scratch file
    /// a build before file tabs left beside a clean one is told apart.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub saved_hash: Option<String>,
    /// Keep Mine was chosen and nothing saved since, so Save still asks.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub kept_mine: bool,
    /// The tab's bar was up, unanswered. Its own flag because a tab that
    /// came back asking took the file's new text as `saved_hash`, which
    /// would match at the next relaunch.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub asking: bool,
}

/// An opened table, view or routine, stored by name rather than by content: the
/// catalog is the source of truth for what it holds, so a restored tab shows
/// today's definition and one that has been dropped simply does not come back.
///
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct StoredObject {
    pub schema: String,
    pub name: String,
    #[serde(default)]
    pub routine: bool,
    /// A relation's structure tab rather than its rows.
    #[serde(default)]
    pub structure: bool,
    /// A schema's ER diagram, named by [`Self::schema`] alone: [`Self::name`]
    /// is empty and [`Self::diagram_view`] holds the rest. Left out when
    /// false, so every other tab is written as it always was.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub diagram: bool,
    /// A relation's kind, which the catalog would otherwise be the only source
    /// of -- and waiting for it is what kept a restored relation out of the tab
    /// strip. Meaningless for a routine.
    #[serde(default)]
    pub kind: RelationKind,
    /// The `WHERE` expression this tab narrows the relation by, without the
    /// keyword. Part of the tab's identity, not a setting on it: a tab that
    /// forgot its filter would come back from a restart as a different tab and
    /// collide with its sibling. Absent is a profile written before filters
    /// existed, and reads back as the whole relation -- which is what that tab
    /// had open. Meaningless for a routine.
    #[serde(default)]
    pub filter: String,
    /// The column-and-value bars a build before operators wrote. Read only:
    /// [`Self::bars`] supersedes it and is written in its place, and a pair
    /// read back here is the equality joined by `AND` that it was.
    #[serde(default)]
    pub filters: Vec<(String, String)>,
    /// Which tab was in front. A flag on the object rather than a pointer to
    /// it: a name can contain anything, including whatever would separate a
    /// schema from a relation in a key.
    #[serde(default)]
    pub active: bool,
    /// The engine [`Self::filter`] was written for (`Engine::as_str`). On that
    /// engine the filter reopens exactly as it ran, literals spelled by column
    /// types a restore has not loaded yet included. Absent, from a file
    /// written before it was kept, the filter is re-derived from the bars.
    #[serde(default)]
    pub filter_engine: Option<String>,
    /// A structure tab's way back to Data: the filter of the data tab that
    /// switched to it, that tab's identity once ids are reassigned on restore.
    /// Absent is a structure tab opened from the sidebar, or one written before
    /// it was kept, and goes back to any data tab for the relation.
    #[serde(default)]
    pub origin: Option<String>,
    /// The database this tab's object is in, as the server listed it, or
    /// absent for the connection's own. A name the server no longer has fails
    /// the tab's reads; it never retargets the tab.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub database: Option<String>,
    /// The filter bars [`Self::filter`] was derived from. The bars are the
    /// editable state and the expression is what runs, so both are kept:
    /// nothing here parses a `WHERE` back into controls. Last, because TOML
    /// cannot emit a scalar after a table and every bar is one. Meaningless for
    /// a routine.
    #[serde(default)]
    pub bars: Vec<StoredFilter>,
    /// A diagram tab's view. A table, so after [`Self::bars`]; one this build
    /// cannot read costs only itself, and the diagram opens fitted.
    #[serde(default, deserialize_with = "readable_or_none")]
    pub diagram_view: Option<StoredDiagram>,
}

/// An open dashboard, by the name it was saved under. Its rows stay in the
/// connection's saved boards and are read when the tab is first shown.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct StoredBoard {
    pub name: String,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub active: bool,
}

/// How a diagram tab was being looked at. Where its cards were moved and
/// what sizes they were given are not here but in a file of their own per
/// schema ([`write_diagram`]), so that however many there are, they never
/// grow the file that is moved aside when it breaks.
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
pub struct StoredDiagram {
    /// The table the neighbourhood view centres on; absent, the schema view.
    #[serde(default)]
    pub centre: Option<String>,
    /// Absent until the diagram was first read, when the size of the schema
    /// decides it.
    #[serde(default)]
    pub keys_only: Option<bool>,
    /// The zoom, and the pan `x`, `y` it goes with, in pixels. Absent until
    /// the diagram was first drawn, which fits it to the view.
    #[serde(default)]
    pub zoom: Option<f64>,
    #[serde(default)]
    pub x: f64,
    #[serde(default)]
    pub y: f64,
}

/// A card of a diagram that the user moved or sized, by its table's schema
/// and name; each part is absent where the layout's own stands. Names are
/// values here, never keys or paths, so any name is safe.
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
pub struct StoredCard {
    pub schema: String,
    pub name: String,
    #[serde(default)]
    pub x: Option<f64>,
    #[serde(default)]
    pub y: Option<f64>,
    #[serde(default)]
    pub width: Option<f64>,
    #[serde(default)]
    pub height: Option<f64>,
}

#[derive(Deserialize)]
struct DiagramFile {
    #[serde(default, deserialize_with = "readable_entries")]
    cards: Vec<StoredCard>,
}

#[derive(Serialize)]
struct DiagramFileOut<'a> {
    cards: &'a [StoredCard],
}

/// One filter bar on disk (spec §2.4). Every field defaults, so a bar written
/// by a build that knew fewer of them still loads -- and an operator or joiner
/// this build cannot read comes back as the equality joined by `AND` that every
/// bar was before they existed.
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
pub struct StoredFilter {
    #[serde(default)]
    pub column: String,
    #[serde(default)]
    pub value: String,
    /// `main::Operator::slug`. A name rather than an index, so inserting an
    /// operator cannot silently rewrite what everyone's saved bars mean.
    #[serde(default)]
    pub operator: String,
    /// `AND` or `OR`: how this bar joins to the one above it.
    #[serde(default)]
    pub conjunction: String,
    /// Whether the value is the user's own SQL rather than a column and an
    /// operator.
    #[serde(default)]
    pub raw: bool,
}

/// A tab's last-seen grid, kept so reopening a profile shows a query's or a
/// table's data immediately rather than an empty grid until it reruns. A
/// cache, not a source of truth -- [`read_grid`] hands back `None` rather than
/// an error for anything it cannot make sense of, and nothing here is ever
/// written back to the database it came from.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct StoredGrid {
    pub columns: Vec<String>,
    pub rows: Vec<Row>,
    /// Whether a result without columns came from a document row set.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub empty_document_rows: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ambiguous_json: Option<bool>,
    /// The row count before [`GRID_ROW_CAP`] trimmed it, so the UI can say
    /// "5000 of N" for a result that did not fit whole.
    pub total_rows: usize,
    /// Set when the statement was stopped before it finished, so
    /// [`Self::total_rows`] is what had arrived and not what it would have
    /// returned. Absent from a snapshot written before it was kept.
    #[serde(default)]
    pub stopped: Option<crate::db::Stopped>,
    #[serde(default)]
    pub sort: Vec<(usize, bool)>,
    /// A relation tab's `ORDER BY`, as expression and direction. [`Self::sort`]
    /// is what the headers draw; this is what rebuilds the statement, and
    /// without it a refresh asks for no order at all and returns rows in a
    /// different order than the snapshot it replaces.
    #[serde(default)]
    pub order_by: Vec<(String, bool)>,
    /// A view sorted in memory: its keys as expression and direction, `[]`
    /// for one with nothing sorted yet. Absent for a view the server sorts.
    /// Kept apart from [`Self::order_by`], which rebuilds the statement: an
    /// in-memory sort must never reach the server unasked.
    #[serde(default)]
    pub client_sort: Option<Vec<(String, bool)>>,
    #[serde(default)]
    pub widths: Vec<f32>,
    /// Which of [`Self::widths`] the user dragged, and which the grid fitted
    /// and may widen when the rows change. Absent from a snapshot written
    /// before it was kept, whose widths are all taken as fitted.
    #[serde(default)]
    pub dragged: Vec<bool>,
    /// Hidden columns, as name and which of the same-named columns it is.
    #[serde(default)]
    pub hidden: Vec<(String, usize)>,
    /// Pinned columns in pinned order, keyed like [`Self::hidden`].
    #[serde(default)]
    pub pinned: Vec<(String, usize)>,
    /// Binary columns drawn as something other than the server's spelling,
    /// keyed like [`Self::hidden`], with `result_grid::BinaryForm::slug`.
    #[serde(default)]
    pub parsed: Vec<(String, usize, String)>,
    #[serde(default)]
    pub active: Option<(usize, usize)>,
    #[serde(default)]
    pub last_query: Option<String>,
    /// The batch chip that shared this grid, or the batch length for a
    /// separate primary slot. Absent on standalone grids and older snapshots.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub queued_slot: Option<usize>,
    /// One save of a batch may replace its chips while leaving the primary
    /// snapshot on disk. Only files from the same save can share a grid.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub batch_save: Option<[u8; 16]>,
    /// A relation tab's row limit, `0` for none: absent already means a
    /// snapshot from before it was kept, which takes the Settings default.
    #[serde(default)]
    pub limit: Option<usize>,
    /// The relation tab's filter, so reopening dbdelve lands on the rows that
    /// were being read rather than on the whole table. Kept for the same reason
    /// [`Self::order_by`] is, and unlike the page offset, which is not part of
    /// what a tab is showing.
    #[serde(default)]
    pub filter: String,
    #[serde(default)]
    pub captured: u64,
    /// Where the rows can be written back to, and each column's type -- the
    /// type is what keeps a binary column read-only. Absent from a snapshot
    /// written before these were kept, which reads back as not editable.
    #[serde(default)]
    pub edit: Option<EditTarget>,
    #[serde(default)]
    pub data_types: Vec<Option<String>>,
    /// Each cell's type, where the engine types cells rather than columns
    /// (`QueryResult::cell_types`): what tells a missing field from a null.
    #[serde(default)]
    pub cell_types: Vec<Vec<String>>,
    /// The plan a query tab had beside these rows. Absent from a snapshot
    /// written before plans were kept, which restores with none.
    #[serde(default)]
    pub plan: Option<StoredPlan>,
    /// What the server said running the statement, even if it returned no rows.
    #[serde(default)]
    pub messages: Vec<String>,
}

/// What rebuilds a query tab's plan: the rows `explain::parse` read it from,
/// never the parsed tree, so a parser that has learned more since reads them
/// afresh.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct StoredPlan {
    pub mode: ExplainMode,
    pub sql: String,
    /// A typed `EXPLAIN`'s rows are the snapshot's own, and are not kept twice.
    #[serde(default)]
    pub typed: bool,
    /// Whether the pane was turned to the plan rather than the rows.
    #[serde(default)]
    pub showing: bool,
    /// The Explain command's answer, which never reaches the grid. Empty for a
    /// typed plan.
    #[serde(default)]
    pub columns: Vec<String>,
    #[serde(default)]
    pub rows: Vec<Row>,
}

/// The three font families in use. App-level rather than per-profile: the face
/// dbdelve is read in belongs to the person reading, not to the database they
/// happen to be connected to. Every field is optional, so a file written before
/// fonts were pickable reads back as the defaults -- which is what it was drawn
/// in.
#[derive(Clone, Default, Debug, PartialEq, Serialize, Deserialize)]
pub struct StoredFonts {
    #[serde(default)]
    pub chrome: Option<String>,
    #[serde(default)]
    pub editor: Option<String>,
    #[serde(default)]
    pub grid: Option<String>,
}

/// What the app is set to, as opposed to what a connection is. App-level for
/// the same reason the fonts are: the theme, the zoom and how many rows a
/// preview asks for belong to the person reading, not to the database they
/// happen to be connected to. Every field is optional, so a file written
/// before settings existed reads back as the defaults -- which is what it was
/// running with.
#[derive(Clone, Default, Debug, PartialEq, Serialize, Deserialize)]
pub struct StoredSettings {
    #[serde(default)]
    pub theme: Option<String>,
    #[serde(
        default,
        deserialize_with = "readable_or_none",
        skip_serializing_if = "Option::is_none"
    )]
    pub match_system_colors: Option<bool>,
    /// Whether the theme follows the system between `light_theme` and
    /// `dark_theme`. `theme` is still written while it does, as the one on
    /// screen at the save, so an older build opens on that; the system
    /// changing side alone saves nothing.
    #[serde(default)]
    pub match_system_appearance: Option<bool>,
    #[serde(default)]
    pub light_theme: Option<String>,
    #[serde(default)]
    pub dark_theme: Option<String>,
    #[serde(default)]
    pub chrome_font_size: Option<f32>,
    #[serde(default)]
    pub editor_font_size: Option<f32>,
    #[serde(default)]
    pub grid_font_size: Option<f32>,
    /// The row limit a new tab starts with, `0` for none and absent for the
    /// default. A number either way: anything else fails an older build's
    /// decode of the whole file, which it reads as no profiles at all.
    #[serde(default)]
    pub preview_rows: Option<usize>,
    #[serde(default)]
    pub opacity: Option<f32>,
    #[serde(default)]
    pub check_for_updates: Option<bool>,
    #[serde(default)]
    pub driver_setup_dismissed: Option<bool>,
    #[serde(default)]
    pub color_titlebar: Option<bool>,
    #[serde(default)]
    pub client_sort: Option<bool>,
    #[serde(default)]
    pub qualify_completions: Option<bool>,
    #[serde(default)]
    pub alias_completions: Option<bool>,
    pub run_unreadable: Option<bool>,
    #[serde(default)]
    pub verbose_logging: Option<bool>,
    /// Whether the first-run greeting has played. Absent in a file written
    /// before there was one.
    #[serde(default)]
    pub welcomed: Option<bool>,
    /// Which sidebar the window draws, `simple` or `complex`. Absent reads as
    /// simple, which is what every file written before it showed. A scalar,
    /// so it stays above the tables below.
    #[serde(default)]
    pub view_mode: Option<String>,
    /// Which connections the sidebar lists, `all` or `current` (only the
    /// project in front). Absent reads as `all`. A scalar, above the tables.
    #[serde(default)]
    pub listing_scope: Option<String>,
    /// How tall the connections tree's rows are: `compact`, `standard` or
    /// `comfortable`. Absent reads as standard, and is not written back until
    /// a save has a value. A scalar, above the tables.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sidebar_density: Option<String>,
    /// Whether the connections tree's rows show their host. Absent reads as on.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sidebar_show_host: Option<bool>,
    /// Whether either tree shows table sizes, and whether DBDelve reads them
    /// at all. Absent reads as on.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sidebar_show_sizes: Option<bool>,
    /// Whether the connections tree's rows show how many items they hold.
    /// Absent reads as on.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sidebar_show_counts: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auto_load_data: Option<bool>,
    #[serde(
        default,
        alias = "sidebar_animation",
        skip_serializing_if = "Option::is_none"
    )]
    pub use_animations: Option<bool>,
    /// Whether the results grid's headers show each column's type. Absent
    /// reads as on.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub grid_show_types: Option<bool>,
    /// Whether the offer to move the saved queries out of the support
    /// directory was turned down or taken. Absent until either.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub queries_move_dismissed: Option<bool>,
    /// The edit mode a new table tab starts in: `classic`, `draft` or `row`.
    /// Absent reads as classic, which is how every file written before it
    /// edited, and a slug this build cannot read reads as classic too. Not
    /// written while the default is classic. A scalar, above the tables.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub edit_mode: Option<String>,
    /// Whether the map under a spatial value may fetch street tiles from
    /// openstreetmap.org: `allowed` or `declined`. Absent, or a slug this build
    /// cannot read, is unasked, and nothing is fetched. Not written while it is
    /// unasked. A scalar, above the tables.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub map_tiles: Option<String>,
    /// How the sidebar's Files group orders its rows: `name` or `added`.
    /// Absent, or a slug this build cannot read, reads as name. Not written
    /// while it is name. A scalar, above the tables.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub files_order: Option<String>,
    /// Master switch for AI Features (MCP server, titlebar mark, policy).
    /// Off by default; a saved `agent_access = true` alone never turns it on.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ai_features: Option<bool>,
    /// Whether agents may reach this variant's windows over the socket.
    /// Absent reads as off, including in a file written before the field
    /// existed. Only a window's own access actions write it, through
    /// `Workspace::agent_access_to_save`: every other save carries the file's
    /// value forward, so one window's save never undoes another's choice.
    #[serde(default)]
    pub agent_access: Option<bool>,
    /// Display language preference: `auto` (absent), `en` or `zh-CN`.
    /// Unknown slugs fall back to `auto`. A scalar, above the tables.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub language: Option<String>,
    /// Keybinding overrides, keyed by the action id in
    /// `keybindings::REGISTRY`. Only the ones a user actually changed --
    /// everything else stays on whatever the running build defaults to.
    #[serde(default)]
    pub custom_keybindings: Option<HashMap<String, String>>,
    /// Opacity per theme name. A table like `custom_keybindings`, so it stays
    /// below the scalars.
    #[serde(default)]
    pub theme_opacity: Option<HashMap<String, f32>>,
    /// The CSV Options a file export is written with. Absent while every
    /// option is its default, and then only the options that differ: an
    /// older build ignores the table, and a default set writes nothing. One
    /// this build cannot read costs the CSV Options, not the file.
    #[serde(
        default,
        deserialize_with = "csv_export_or_none",
        skip_serializing_if = "Option::is_none"
    )]
    pub csv_export: Option<StoredCsvExport>,
    /// Per-tool and per-class AI Features policy overrides, keyed by
    /// `PolicyRow::slug()` and valued by `PolicyLevel::slug()`. A table, so it
    /// stays below the scalars.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_policy: Option<BTreeMap<String, String>>,
}

/// `[settings.csv_export]`: strings and bools only. A value of the wrong type
/// reads as absent and sets `unread`, and one of the right type that is no
/// option is dropped field by field in `workspace`, so either costs that
/// option alone, and `workspace` says once that one was dropped.
#[derive(Clone, Default, Debug, PartialEq, Serialize, Deserialize)]
#[serde(from = "ReadCsvExport")]
pub struct StoredCsvExport {
    /// Exactly one character. TOML has no character type.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub delimiter: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub header: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub null: Option<String>,
    /// `as-needed` or `all`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub quote: Option<String>,
    /// `lf` or `crlf`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub line_end: Option<String>,
    /// Whether the table held a value of the wrong type. Never written.
    #[serde(skip)]
    pub unread: bool,
}

/// [`StoredCsvExport`] as the file holds it, each value read or not.
#[derive(Deserialize)]
struct ReadCsvExport {
    #[serde(default)]
    delimiter: Option<Readable<String>>,
    #[serde(default)]
    header: Option<Readable<bool>>,
    #[serde(default)]
    null: Option<Readable<String>>,
    #[serde(default)]
    quote: Option<Readable<String>>,
    #[serde(default)]
    line_end: Option<Readable<String>>,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum Readable<T> {
    Read(T),
    Unread(IgnoredAny),
}

impl From<ReadCsvExport> for StoredCsvExport {
    fn from(read: ReadCsvExport) -> Self {
        fn take<T>(value: Option<Readable<T>>, unread: &mut bool) -> Option<T> {
            match value? {
                Readable::Read(value) => Some(value),
                Readable::Unread(_) => {
                    *unread = true;
                    None
                }
            }
        }
        let mut unread = false;
        Self {
            delimiter: take(read.delimiter, &mut unread),
            header: take(read.header, &mut unread),
            null: take(read.null, &mut unread),
            quote: take(read.quote, &mut unread),
            line_end: take(read.line_end, &mut unread),
            unread,
        }
    }
}

impl StoredSettings {
    pub fn row_limit(&self) -> Option<usize> {
        match self.preview_rows {
            Some(0) => None,
            Some(rows) if rows <= crate::explorer::MAX_ROW_LIMIT => Some(rows),
            _ => Some(crate::explorer::PREVIEW_ROW_LIMIT),
        }
    }
}

/// A named collection of connections. A connection is listed by at most one
/// project, and one listed by none is under No project. Membership lives here
/// rather than on the profile so a project with no connections yet is still a
/// project.
#[derive(Clone, Default, Debug, PartialEq, Serialize, Deserialize)]
pub struct StoredProject {
    /// Unique, and where it is nested: `Clients/Acme` sits in a project called
    /// `Clients` if there is one.
    pub name: String,
    /// Profile ids, in the order they were added.
    #[serde(default)]
    pub connections: Vec<String>,
    /// `simple` or `complex`: this project's sidebar, over the global
    /// `[settings] view_mode`. Absent follows the global value, as does one
    /// this build does not know.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub view_mode: Option<String>,
    /// `all` or `current`: which connections the sidebar lists while this
    /// project is in front, over `[settings] listing_scope`. Absent follows
    /// the global value, as does one this build does not know.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub listing_scope: Option<String>,
}

/// A decoded profile file: the profiles, the id of the one that was in front,
/// the fonts, the settings and the projects. No `Default`, so whoever writes
/// one names every field.
#[derive(Debug, PartialEq)]
pub struct ProfileList {
    pub profiles: Vec<StoredProfile>,
    pub active: Option<String>,
    pub fonts: Option<StoredFonts>,
    pub settings: Option<StoredSettings>,
    pub projects: Vec<StoredProject>,
    /// Profiles on an engine this build cannot read, held as they were read
    /// so a save writes them back. Empty for every file without one.
    pub unavailable: Vec<UnavailableProfile>,
}

/// A profile whose engine this build cannot read: one written by a newer
/// build, or for a plugin that is not installed. It is never decoded into a
/// [`StoredProfile`], since the keys it needs may be ones this build has
/// never heard of; only what the palette shows is read out of its table, and
/// the table is written back with its keys sorted. The only migration here
/// is the downgrade guard for an earlier development build's SSM profile
/// and a hand-written proxied one.
#[derive(Clone, Debug, PartialEq)]
pub struct UnavailableProfile {
    pub id: String,
    pub name: String,
    /// The underlying engine for a recognized guard, otherwise the tag as
    /// written (or a non-string tag as TOML writes it).
    pub engine: String,
    /// What a `plugin:` profile's reason is read from.
    pub speaks: Option<String>,
    pub connection: Option<String>,
    /// The supported profiles above it in the file, nearest last, each as its
    /// id and how many above it share that id: what [`interleaved`] puts it
    /// back after.
    follows: Vec<(String, usize)>,
    table: toml::Table,
}

impl UnavailableProfile {
    /// Removing a preceding profile can move this entry without changing
    /// it. Compare everything it stores, including keys we cannot read.
    pub(crate) fn same_entry(&self, other: &Self) -> bool {
        // Saving a legacy transport can add its downgrade guard to
        // `engine`. Compare the two tables as they would be saved now.
        self.table == other.table
            || matches!(
                (toml::Table::try_from(self), toml::Table::try_from(other)),
                (Ok(a), Ok(b)) if a == b
            )
    }

    fn from_table(table: toml::Table, follows: Vec<(String, usize)>) -> Result<Self, String> {
        let text = |key: &str| {
            table
                .get(key)
                .and_then(toml::Value::as_str)
                .map(str::to_string)
        };
        let id = text("id").ok_or("a profile on an engine this build cannot read has no id")?;
        let name =
            text("name").ok_or("a profile on an engine this build cannot read has no name")?;
        let engine = match table.get("engine") {
            Some(toml::Value::String(engine)) => engine.clone(),
            Some(engine) => engine
                .clone()
                .try_into::<StoredEngine>()
                .map(|engine| engine.to_string())
                .unwrap_or_else(|_| engine.to_string()),
            None => String::new(),
        };
        Ok(Self {
            id,
            name,
            engine,
            speaks: text("speaks"),
            connection: text("connection"),
            follows,
            table,
        })
    }

    /// A profile the restore cannot open after all, which only a file the
    /// mixed reader fell back on reaches: held back as it was decoded, after
    /// the supported profiles `above` it. Keys the decode did not know are
    /// already gone by then; that is the fallback's ceiling, not this one's.
    pub fn held_back<'a>(
        stored: &StoredProfile,
        above: impl Iterator<Item = &'a str>,
    ) -> Result<Self, String> {
        let table = toml::Table::try_from(stored).map_err(|error| error.to_string())?;
        Self::from_table(table, follows(above))
    }

    /// The SSH key its tunnel names, which removing another profile must not
    /// delete from under it.
    pub fn identity_file(&self) -> Option<&str> {
        self.table.get("ssh")?.get("identity_file")?.as_str()
    }
}

impl Serialize for UnavailableProfile {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        // A development SSM profile, or a hand-written proxied one, can be
        // held back because its plugin is absent. It still needs the guard
        // before an older build with that plugin installed sees it. Change
        // only its legacy engine spelling; unknown fields and
        // already-guarded/future engine tables stay whole.
        let spelled = self.table.get("engine");
        if spelled.is_none_or(toml::Value::is_str)
            && let Some(engine) = StoredEngine::guarded(
                spelled.and_then(toml::Value::as_str),
                self.table.contains_key("ssm"),
                self.table.contains_key("proxy"),
                self.table.contains_key("kubernetes"),
                self.table.contains_key("cloud_sql"),
            )
        {
            let mut table = self.table.clone();
            table.insert(
                "engine".into(),
                toml::Value::try_from(engine).map_err(serde::ser::Error::custom)?,
            );
            return table.serialize(serializer);
        }
        self.table.serialize(serializer)
    }
}

/// Field order is load-bearing here too: `active` is a scalar, so it has to
/// precede every table, and `fonts` and `settings` are tables, so both have to
/// precede the profile table array.
#[derive(Default, Debug, PartialEq, Serialize, Deserialize)]
struct ProfileFile {
    /// The profile that was in front. An id rather than a flag on the profile,
    /// unlike [`StoredObject::active`]: an id is a validated slug, so there is
    /// nothing in one that could be mistaken for a key.
    #[serde(default)]
    active: Option<String>,
    #[serde(default)]
    fonts: Option<StoredFonts>,
    #[serde(default)]
    settings: Option<StoredSettings>,
    #[serde(default)]
    projects: Vec<StoredProject>,
    #[serde(default)]
    profiles: Vec<StoredProfile>,
}

/// Why the profile list could not be loaded, and whether the file that would
/// not load is out of the way of the next save.
#[derive(Debug)]
pub struct LoadFailure {
    pub message: String,
    pub moved_aside: bool,
}

/// The profile list and the id of the one that was last in front. A missing
/// file is the first run, and reads as an empty list. Every other failure is
/// reported, an unreachable data directory included -- `save_profiles` refuses
/// on that too, and an empty list here is what the next save writes back.
pub fn load_profiles(plugins: &[&'static Plugin]) -> Result<ProfileList, LoadFailure> {
    let path = dbdelve_directory()
        .map_err(|message| LoadFailure {
            message,
            moved_aside: false,
        })?
        .join(PROFILES_FILE);
    let (what, error) = match read_profiles(&path, plugins) {
        Ok(restored) => return Ok(restored),
        Err(failure) => failure,
    };
    // The next save rewrites this path, so moving the file aside first is
    // what keeps a profile list a bad byte or a bad permission would cost.
    let kept = path.with_file_name(format!("{PROFILES_FILE}.broken"));
    Err(match fs::rename(&path, &kept) {
        Ok(()) => LoadFailure {
            message: crate::i18n::tf(
                "store.could_not_read_and_it_has_been",
                &[
                    ("path", &(path.display())),
                    ("what", &(what)),
                    ("kept", &(kept.display())),
                    ("error", &(error)),
                ],
            ),
            moved_aside: true,
        },
        Err(rename_error) => LoadFailure {
            message: crate::i18n::tf(
                "store.could_not_read_and_it_could_not",
                &[
                    ("path", &(path.display())),
                    ("what", &(what)),
                    ("rename_error", &(rename_error)),
                    ("error", &(error)),
                ],
            ),
            moved_aside: false,
        },
    })
}

/// The profile file without `load_profiles`' moving it aside on a failure,
/// for a read that only peeks, ahead of the one that reports.
/// When `profiles.toml` last changed and its length, or `None` when it cannot
/// be read: [`peek_profiles`] can answer differently only once this does.
pub fn profiles_stamp() -> Option<(std::time::SystemTime, u64)> {
    let meta = fs::metadata(dbdelve_directory().ok()?.join(PROFILES_FILE)).ok()?;
    Some((meta.modified().ok()?, meta.len()))
}

pub fn peek_profiles(plugins: &[&'static Plugin]) -> Option<ProfileList> {
    read_profiles(&dbdelve_directory().ok()?.join(PROFILES_FILE), plugins).ok()
}

/// A failure is what could not be read -- `" as TOML"` for a file that could
/// -- and why.
fn read_profiles(
    path: &Path,
    plugins: &[&'static Plugin],
) -> Result<ProfileList, (&'static str, String)> {
    match fs::read_to_string(path) {
        Ok(text) => decode_profiles(&text, plugins)
            .map_err(|error| (crate::i18n::t("store.as_toml"), error)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(ProfileList {
            profiles: Vec::new(),
            active: None,
            fonts: None,
            settings: None,
            projects: Vec::new(),
            unavailable: Vec::new(),
        }),
        Err(error) => Err(("", error.to_string())),
    }
}

pub(crate) fn decode_profiles(
    text: &str,
    plugins: &[&'static Plugin],
) -> Result<ProfileList, String> {
    // Only the engine tags: a file this pass cannot read goes to the plain
    // decode below, which reports it in its own words.
    let unavailable: Vec<bool> = toml::from_str::<Tags>(text)
        .map(|tags| {
            tags.profiles
                .iter()
                .map(|tag| !readable(tag, plugins))
                .collect()
        })
        .unwrap_or_default();
    // A file with an unavailable profile that the mixed reader cannot hold
    // takes the plain decode too, so no file an earlier build read is newly
    // refused.
    if unavailable.contains(&true)
        && !names_a_private_key(text)
        && let Ok(list) = decode_mixed(text, &unavailable)
    {
        return Ok(list);
    }
    toml::from_str::<ProfileFile>(text)
        .map(|file| ProfileList {
            profiles: file.profiles,
            active: file.active,
            fonts: file.fonts,
            settings: file.settings,
            projects: file.projects,
            unavailable: Vec::new(),
        })
        .map_err(|error| error.to_string())
}

pub(crate) fn encode_profiles(list: &ProfileList) -> Result<String, String> {
    // The form refuses such a string before it is ever saved; this is the last
    // gate before the disk, for any path that reaches here without the form.
    for profile in &list.profiles {
        if let Some(Err(refusal)) = profile.connection.as_deref().map(odbc_string::storable) {
            return Err(crate::i18n::tf(
                "store.could_not_save_the_profile_list_s",
                &[
                    ("profile_name", &(profile.name)),
                    ("refusal_0", &(refusal.0)),
                ],
            ));
        }
    }
    if list.unavailable.is_empty() {
        toml::to_string_pretty(&ProfileFile {
            active: list.active.clone(),
            fonts: list.fonts.clone(),
            settings: list.settings.clone(),
            projects: list.projects.clone(),
            profiles: list.profiles.clone(),
        })
    } else {
        toml::to_string_pretty(&MixedFileOut {
            active: &list.active,
            fonts: &list.fonts,
            settings: &list.settings,
            projects: &list.projects,
            profiles: interleaved(&list.profiles, &list.unavailable),
        })
    }
    .map_err(|error| {
        crate::i18n::tf(
            "store.could_not_encode_the_profile_list",
            &[("error", &(error))],
        )
    })
}

/// Whether any key in the document, as toml reads it once unescaped, is one
/// of toml's private markers. `Value` reads a table whose first key is the
/// datetime marker as a datetime and drops every other key in it, and a key
/// can spell the marker with escapes the text never shows. A real datetime is
/// its own kind of value here, never a table, so only a key can be mistaken.
/// A document this cannot parse counts too: the mixed reader is not for it.
fn names_a_private_key(text: &str) -> bool {
    fn in_table(table: &toml::de::DeTable) -> bool {
        table.iter().any(|(key, value)| {
            key.get_ref().contains("__toml_private") || in_value(value.get_ref())
        })
    }
    fn in_value(value: &toml::de::DeValue) -> bool {
        match value {
            toml::de::DeValue::Table(table) => in_table(table),
            toml::de::DeValue::Array(array) => array.iter().any(|item| in_value(item.get_ref())),
            _ => false,
        }
    }
    toml::de::DeTable::parse(text).map_or(true, |document| in_table(document.get_ref()))
}

/// Each profile's engine tag, and what a plugin profile is read by; every
/// other key is skipped unread.
#[derive(Deserialize)]
struct Tags {
    #[serde(default)]
    profiles: Vec<Tag>,
}

#[derive(Deserialize)]
struct Tag {
    #[serde(default)]
    engine: Option<toml::Value>,
    #[serde(default)]
    speaks: Option<toml::Value>,
    #[serde(default)]
    connection: Option<toml::Value>,
}

/// What precedes a plugin's id in a profile's `engine`. An older build reads
/// the whole tag as an engine it does not have, and holds the profile back.
pub(crate) const PLUGIN_TAG: &str = "plugin:";

/// No tag is a profile written before there was a second engine, and reads as
/// Postgres; a tag that is not a string is not one any build wrote for an
/// engine this one has.
fn readable(tag: &Tag, plugins: &[&'static Plugin]) -> bool {
    fn text(value: &Option<toml::Value>) -> Result<Option<&str>, ()> {
        match value {
            None => Ok(None),
            Some(toml::Value::String(text)) => Ok(Some(text)),
            Some(_) => Err(()),
        }
    }
    match tag
        .engine
        .clone()
        .map(toml::Value::try_into::<StoredEngine>)
    {
        None => true,
        Some(Ok(engine)) => match engine.strip_prefix(PLUGIN_TAG) {
            Some(id) => match (text(&tag.speaks), text(&tag.connection)) {
                (Ok(speaks), Ok(connection)) => {
                    through_plugin(id, speaks, connection, plugins).is_ok()
                }
                _ => false,
            },
            None => {
                &*engine == "libsql"
                    || Engine::parse(&engine).is_ok_and(Engine::has_built_in_driver)
            }
        },
        Some(_) => false,
    }
}

/// The plugin and dialect a profile tagged `plugin:<id>` connects through, or
/// why it cannot, in the words the palette shows. A dialect no plugin may
/// carry and a string that may not be stored are refused here, as `open` and
/// the form refuse them, so a hand-edited file reaches neither.
pub(crate) fn through_plugin(
    id: &str,
    speaks: Option<&str>,
    connection: Option<&str>,
    plugins: &[&'static Plugin],
) -> Result<(&'static Plugin, Engine), String> {
    let plugin = plugins
        .iter()
        .find(|plugin| plugin.id == id)
        .ok_or_else(|| crate::i18n::tf("store.needs_the_plugin", &[("id", &(id))]))?;
    let speaks = speaks.ok_or(crate::i18n::t("store.names_no_sql_dialect"))?;
    let engine = Engine::parse(speaks).map_err(|_| {
        crate::i18n::tf(
            "store.made_by_a_newer_dbdelve_dialect",
            &[("speaks", &(speaks))],
        )
    })?;
    if !engine.speaks_through_plugins() {
        return Err(crate::i18n::tf(
            "store.s_sql_cannot_be_spoken_through_a",
            &[("engine_label", &(engine.label()))],
        ));
    }
    let connection = connection.ok_or(crate::i18n::t("store.names_no_connection_string"))?;
    odbc_string::storable(connection).map_err(|refusal| refusal.0)?;
    Ok((plugin, engine))
}

enum Entry {
    Supported(Box<StoredProfile>),
    Unavailable(toml::Table),
}

fn decode_mixed(text: &str, unavailable: &[bool]) -> Result<ProfileList, String> {
    let (file, entries) = toml::Deserializer::parse(text)
        .and_then(|deserializer| MixedFile(unavailable).deserialize(deserializer))
        .map_err(|error| error.to_string())?;
    let mut list = ProfileList {
        profiles: Vec::new(),
        active: file.active,
        fonts: file.fonts,
        settings: file.settings,
        projects: file.projects,
        unavailable: Vec::new(),
    };
    for entry in entries {
        match entry {
            Entry::Supported(profile) => list.profiles.push(*profile),
            Entry::Unavailable(table) => {
                let follows = follows(list.profiles.iter().map(|profile| profile.id.as_str()));
                list.unavailable
                    .push(UnavailableProfile::from_table(table, follows)?);
            }
        }
    }
    Ok(list)
}

/// Each supported profile above an unavailable one, as its id and how many
/// above it share that id: where [`interleaved`] puts it back.
fn follows<'a>(ids: impl Iterator<Item = &'a str>) -> Vec<(String, usize)> {
    // A missing plugin can leave many profiles to place. Count each id as
    // it passes rather than searching the whole prefix for every occurrence.
    let mut seen = HashMap::with_capacity(ids.size_hint().0);
    ids.map(|id| {
        let count = seen.entry(id).or_insert(0);
        let before = *count;
        *count += 1;
        (id.to_owned(), before)
    })
    .collect()
}

/// The profile file the way `ProfileFile`'s derive reads it, but with its
/// profiles read by [`Entries`]. The slice says which `[[profiles]]` index is
/// unavailable.
struct MixedFile<'a>(&'a [bool]);

impl<'de> DeserializeSeed<'de> for MixedFile<'_> {
    type Value = (ProfileFile, Vec<Entry>);

    fn deserialize<D: Deserializer<'de>>(self, deserializer: D) -> Result<Self::Value, D::Error> {
        deserializer.deserialize_struct(
            "ProfileFile",
            &["active", "fonts", "settings", "projects", "profiles"],
            self,
        )
    }
}

impl<'de> Visitor<'de> for MixedFile<'_> {
    type Value = (ProfileFile, Vec<Entry>);

    fn expecting(&self, formatter: &mut std::fmt::Formatter) -> std::fmt::Result {
        formatter.write_str("struct ProfileFile")
    }

    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
        let mut file = ProfileFile::default();
        let mut entries = Vec::new();
        while let Some(key) = map.next_key::<String>()? {
            match key.as_str() {
                "active" => file.active = map.next_value()?,
                "fonts" => file.fonts = map.next_value()?,
                "settings" => file.settings = map.next_value()?,
                "projects" => file.projects = map.next_value()?,
                "profiles" => entries = map.next_value_seed(Entries(self.0))?,
                _ => {
                    map.next_value::<IgnoredAny>()?;
                }
            }
        }
        Ok((file, entries))
    }
}

/// A supported entry goes through `StoredProfile::deserialize` on the very
/// element deserializer a `Vec<StoredProfile>` is handed, so it reads exactly
/// as it would in a file with no unavailable profile. An unavailable one is
/// read as a `Table` straight off toml's deserializer, which keeps a datetime
/// a `Datetime` rather than its string.
struct Entries<'a>(&'a [bool]);

impl<'de> DeserializeSeed<'de> for Entries<'_> {
    type Value = Vec<Entry>;

    fn deserialize<D: Deserializer<'de>>(self, deserializer: D) -> Result<Self::Value, D::Error> {
        deserializer.deserialize_seq(self)
    }
}

impl<'de> Visitor<'de> for Entries<'_> {
    type Value = Vec<Entry>;

    fn expecting(&self, formatter: &mut std::fmt::Formatter) -> std::fmt::Result {
        formatter.write_str("a sequence of profiles")
    }

    fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
        let mut entries = Vec::new();
        loop {
            let entry = if self.0.get(entries.len()) == Some(&true) {
                seq.next_element::<toml::Table>()?.map(Entry::Unavailable)
            } else {
                seq.next_element::<StoredProfile>()?
                    .map(|profile| Entry::Supported(Box::new(profile)))
            };
            match entry {
                Some(entry) => entries.push(entry),
                None => return Ok(entries),
            }
        }
    }
}

/// `ProfileFile` borrowed, for a file with an unavailable profile; the same
/// load-bearing field order.
#[derive(Serialize)]
struct MixedFileOut<'a> {
    active: &'a Option<String>,
    fonts: &'a Option<StoredFonts>,
    settings: &'a Option<StoredSettings>,
    projects: &'a [StoredProject],
    profiles: Vec<ProfileEntry<'a>>,
}

#[derive(Serialize)]
#[serde(untagged)]
enum ProfileEntry<'a> {
    Supported(&'a StoredProfile),
    Unavailable(&'a UnavailableProfile),
}

/// Each unavailable profile goes back after the nearest profile above it in
/// the file that is still there -- the same occurrence of its id, when ids
/// repeat -- or with none left, at the start. The supported order is only
/// ever pushed to or removed from, so this needs no bookkeeping, and every
/// unavailable profile has exactly one place, so none is written twice.
fn interleaved<'a>(
    profiles: &'a [StoredProfile],
    unavailable: &'a [UnavailableProfile],
) -> Vec<ProfileEntry<'a>> {
    let anchors = unavailable
        .iter()
        .map(|gone| {
            gone.follows.iter().rev().find_map(|(id, before)| {
                profiles
                    .iter()
                    .enumerate()
                    .filter(|(_, profile)| &profile.id == id)
                    .nth(*before)
                    .map(|(at, _)| at)
            })
        })
        .collect::<Vec<_>>();
    let after = |anchor: Option<usize>| {
        unavailable
            .iter()
            .zip(&anchors)
            .filter(move |(_, at)| **at == anchor)
            .map(|(gone, _)| ProfileEntry::Unavailable(gone))
    };
    after(None)
        .chain(profiles.iter().enumerate().flat_map(|(index, profile)| {
            std::iter::once(ProfileEntry::Supported(profile)).chain(after(Some(index)))
        }))
        .collect()
}

/// Hold every other DBDelve process off `profiles.toml` until the answer is
/// dropped, for a window's read, merge and write of it. Every window writes the
/// file whole, so without it a save landing between another window's read and
/// its write is written over: a kill switch turned back on, a hidden profile
/// shown again. The file itself is replaced by a rename on each save, so the
/// lock is on a file beside it that is never replaced.
pub fn lock_profiles() -> Result<fs::File, String> {
    let path = dbdelve_directory()?.join("profiles.lock");
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)
            .map_err(|error| format!("Could not create {}: {error}", parent.display()))?;
    }
    let file = fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(&path)
        .map_err(|error| format!("Could not open {}: {error}", path.display()))?;
    file.lock()
        .map_err(|error| format!("Could not lock {}: {error}", path.display()))?;
    Ok(file)
}

pub fn save_profiles(list: &ProfileList) -> Result<(), String> {
    let path = dbdelve_directory()?.join(PROFILES_FILE);
    let encoded = encode_profiles(list)?;
    // What a newer build saved that this one has no field for is written back
    // as the file holds it now, so switching builds never wipes a newer
    // build's settings.
    let encoded = match fs::read_to_string(&path) {
        Ok(saved) => keeping_unknown_keys(&saved, &encoded),
        Err(_) => encoded,
    };
    write_file(&path, &encoded)
}

/// The keys of `[settings]`, and of each profile, that `saved` holds and this
/// build reads no field from.
#[derive(Default)]
struct UnknownKeys {
    settings: toml::Table,
    /// By profile id, for an id the file holds once.
    profiles: HashMap<String, toml::Table>,
}

/// A table read as `T`, with what `T` did not take set aside. Serde hands a
/// flattened struct its own fields first, so `rest` holds only the others.
#[derive(Deserialize)]
struct Rest<T> {
    #[serde(flatten)]
    _known: T,
    #[serde(flatten)]
    rest: toml::Table,
}

#[derive(Deserialize)]
struct SavedFile {
    #[serde(default)]
    settings: Option<Rest<StoredSettings>>,
    #[serde(default)]
    profiles: Vec<toml::Table>,
}

fn unknown_keys(saved: &str) -> UnknownKeys {
    let Ok(file) = toml::from_str::<SavedFile>(saved) else {
        return UnknownKeys::default();
    };
    let mut profiles: HashMap<String, Option<toml::Table>> = HashMap::new();
    for table in file.profiles {
        let Some(id) = table
            .get("id")
            .and_then(toml::Value::as_str)
            .map(str::to_string)
        else {
            continue;
        };
        let rest = toml::Value::Table(table)
            .try_into::<Rest<StoredProfile>>()
            .ok()
            .map(|read| read.rest);
        profiles
            .entry(id)
            // A repeated id cannot say which entry a key was saved on.
            .and_modify(|seen| *seen = None)
            .or_insert(rest);
    }
    UnknownKeys {
        settings: file.settings.map(|read| read.rest).unwrap_or_default(),
        profiles: profiles
            .into_iter()
            .filter_map(|(id, rest)| Some((id, rest?)))
            .filter(|(_, rest)| !rest.is_empty())
            .collect(),
    }
}

/// `encoded` with the keys only `saved` knows put back: into `[settings]`, and
/// into the profile of the same id. `encoded` as it is when there are none, or
/// when it cannot be read back.
fn keeping_unknown_keys(saved: &str, encoded: &str) -> String {
    let unknown = unknown_keys(saved);
    if unknown.settings.is_empty() && unknown.profiles.is_empty() {
        return encoded.to_string();
    }
    let Ok(mut file) = toml::from_str::<toml::Table>(encoded) else {
        return encoded.to_string();
    };
    if !unknown.settings.is_empty() {
        let settings = file
            .entry("settings")
            .or_insert_with(|| toml::Value::Table(toml::Table::new()));
        if let Some(settings) = settings.as_table_mut() {
            for (key, value) in unknown.settings {
                settings.entry(key).or_insert(value);
            }
        }
    }
    if let Some(profiles) = file.get_mut("profiles").and_then(toml::Value::as_array_mut) {
        for profile in profiles.iter_mut().filter_map(toml::Value::as_table_mut) {
            let id = profile.get("id").and_then(toml::Value::as_str);
            if let Some(rest) = id.and_then(|id| unknown.profiles.get(id)) {
                for (key, value) in rest {
                    profile.entry(key.clone()).or_insert_with(|| value.clone());
                }
            }
        }
    }
    toml::to_string_pretty(&file).unwrap_or_else(|_| encoded.to_string())
}

pub fn profile_id(name: &str, existing: &[String]) -> String {
    let slug: String = name
        .chars()
        .map(|character| {
            if character.is_ascii_alphanumeric() {
                character.to_ascii_lowercase()
            } else {
                '-'
            }
        })
        .collect();
    let parts = slug
        .split('-')
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>();
    let base = if parts.is_empty() {
        "profile".to_string()
    } else {
        parts.join("-")
    };

    let mut candidate = base.clone();
    let mut suffix = 2;
    while existing.iter().any(|id| id == &candidate) {
        candidate = format!("{base}-{suffix}");
        suffix += 1;
    }
    candidate
}

/// Keychain and profile updates can fail independently. Bind a token to
/// its endpoint even when the profile ID survives an edit or failed save.
#[derive(Serialize, Deserialize)]
struct TokenItem {
    host: String,
    token: String,
}

fn token_item(host: &str, token: &str) -> String {
    serde_json::to_string(&TokenItem {
        host: host.to_owned(),
        token: token.to_owned(),
    })
    .expect("a pair of strings serializes")
}

fn bound_token(item: &str, host: &str) -> Option<String> {
    let item: TokenItem = serde_json::from_str(item).ok()?;
    (item.host == host).then_some(item.token)
}

fn token_slot(scope: &TokenScope) -> (Secret, &str) {
    match scope {
        TokenScope::Databricks(host) => (Secret::DatabricksToken, host),
        TokenScope::Libsql(url) => (Secret::LibsqlToken, url),
    }
}

pub(crate) fn password_kind(scope: Option<&TokenScope>) -> Secret {
    scope.map_or(Secret::Password, |scope| token_slot(scope).0)
}

/// `Ok(None)` for no password matching this profile and endpoint. A denied
/// prompt, a locked keychain and a secret that is not text are failures: a
/// blank password is valid, so none of them can be inferred from the connect
/// attempt that would follow.
///
/// Waits for every change to the keychain asked for before it, and for a
/// prompt: never call it on the UI thread.
pub fn password(profile_id: &str, scope: Option<&TokenScope>) -> Result<Option<String>, String> {
    match scope {
        Some(scope) => {
            let (kind, host) = token_slot(scope);
            Ok(secret(kind, profile_id)?.and_then(|item| bound_token(&item, host)))
        }
        None => secret(Secret::Password, profile_id),
    }
}

/// Queued behind every keychain read and change asked for before it,
/// returning at once.
pub fn set_password(profile_id: &str, scope: Option<&TokenScope>, password: &str) -> Pending<()> {
    match scope {
        Some(scope) => {
            let (kind, host) = token_slot(scope);
            set_secret(kind, profile_id, &token_item(host, password))
        }
        None => set_secret(Secret::Password, profile_id, password),
    }
}

/// Fill a blank login on the blocking thread that will open it. The key
/// passphrase is local to Snowflake and must never reach a server password
/// field, even if the profile changes engines.
pub(crate) fn fill_login(profile_id: &str, config: &mut ConnectionConfig) -> Result<(), String> {
    if let ConnectionConfig::Snowflake(account) = config {
        if account.needs_passphrase()
            && let Some(saved) = snowflake_passphrase(profile_id)?
        {
            account.passphrase = saved;
        }
    } else if config.password_command().is_none()
        && !config.signs_with_aws()
        && config.password().is_some_and(str::is_empty)
        && let Some(saved) = password(profile_id, config.token_scope().as_ref())?
        && let Some(slot) = config.password_mut()
    {
        *slot = saved;
    }
    Ok(())
}

pub(crate) fn snowflake_passphrase(profile_id: &str) -> Result<Option<String>, String> {
    secret(Secret::SnowflakePassphrase, profile_id)
}

pub(crate) fn set_snowflake_passphrase(profile_id: &str, passphrase: &str) -> Pending<()> {
    set_secret(Secret::SnowflakePassphrase, profile_id, passphrase)
}

pub(crate) fn delete_snowflake_passphrase(profile_id: &str) -> Pending<()> {
    delete_secret(Secret::SnowflakePassphrase, profile_id)
}

/// The passphrase of the key a profile's SSH tunnel logs in with, read as
/// [`password`] is.
pub fn ssh_passphrase(profile_id: &str) -> Result<Option<String>, String> {
    secret(Secret::SshPassphrase, profile_id)
}

pub fn set_ssh_passphrase(profile_id: &str, passphrase: &str) -> Pending<()> {
    set_secret(Secret::SshPassphrase, profile_id, passphrase)
}

/// An SSH password as its Keychain item holds it: with the SSH host, port
/// and user it was typed for. No `Debug`, so it reaches no log line.
#[derive(Serialize, Deserialize)]
struct SshPasswordItem {
    host: String,
    port: Option<u16>,
    user: String,
    password: String,
}

/// The password `ssh`'s login was saved with, read as [`password`] is. None
/// when the saved one was typed for another SSH host, port or user, so a
/// delete that was skipped or failed, or a hand-edited `profiles.toml`, never
/// hands it to a login it was not for; and none for an item this build did
/// not write.
pub fn ssh_password(profile_id: &str, ssh: &SshTunnel) -> Result<Option<String>, String> {
    Ok(secret(Secret::SshPassword, profile_id)?.and_then(|item| bound_password(&item, ssh)))
}

fn bound_password(item: &str, ssh: &SshTunnel) -> Option<String> {
    let item: SshPasswordItem = serde_json::from_str(item).ok()?;
    let saved_for = SshTunnel {
        host: item.host,
        port: item.port,
        user: item.user,
        ..SshTunnel::default()
    };
    saved_for.same_login(ssh).then_some(item.password)
}

/// `ssh`'s password, kept with its login. Queued as [`set_password`] is.
pub fn set_ssh_password(profile_id: &str, ssh: &SshTunnel) -> Pending<()> {
    set_secret(Secret::SshPassword, profile_id, &ssh_password_item(ssh))
}

fn ssh_password_item(ssh: &SshTunnel) -> String {
    serde_json::to_string(&SshPasswordItem {
        host: ssh.host.clone(),
        port: ssh.port,
        user: ssh.user.clone(),
        password: ssh.password.clone(),
    })
    .expect("strings and a port serialize")
}

/// The saved password, removed from an edit by asking. Queued as
/// [`set_password`] is.
pub fn delete_password(profile_id: &str, scope: Option<&TokenScope>) -> Pending<()> {
    delete_secret(password_kind(scope), profile_id)
}

/// The same, for the key passphrase.
pub fn delete_ssh_passphrase(profile_id: &str) -> Pending<()> {
    delete_secret(Secret::SshPassphrase, profile_id)
}

/// A profile that no longer has an SSH tunnel keeps no SSH password, for the
/// reason [`delete_proxy_password`] gives. Queued as [`set_password`] is.
pub fn delete_ssh_password(profile_id: &str) -> Pending<()> {
    delete_secret(Secret::SshPassword, profile_id)
}

/// The password a profile's proxy is logged in to with, read as [`password`]
/// is.
pub fn proxy_password(profile_id: &str) -> Result<Option<String>, String> {
    secret(Secret::ProxyPassword, profile_id)
}

pub fn set_proxy_password(profile_id: &str, password: &str) -> Pending<()> {
    set_secret(Secret::ProxyPassword, profile_id, password)
}

/// A profile that no longer has a proxy login keeps no proxy password: on the
/// macOS vault one left behind holds the vault at a version older builds
/// cannot read. Queued as [`set_password`] is.
pub fn delete_proxy_password(profile_id: &str) -> Pending<()> {
    delete_secret(Secret::ProxyPassword, profile_id)
}

fn delete_secret(kind: Secret, profile_id: &str) -> Pending<()> {
    let profile_id = profile_id.to_string();
    queued(move || {
        let variant = variant_name()?;
        let failed = |error: String| format!("Could not delete the {}: {error}", kind.what());
        if secrets::ONE_ITEM {
            return secrets::VAULTS
                .delete(&SystemKeychain, &variant, kind, &profile_id)
                .map_err(failed);
        }
        match keychain_entry(kind, &variant, &profile_id)?.delete_credential() {
            Ok(()) | Err(keyring::Error::NoEntry) => Ok(()),
            Err(error) => Err(failed(error.to_string())),
        }
    })
}

/// Every one of a profile's secrets, queued as [`set_password`] is.
pub fn delete_secrets(profile_id: &str) {
    let profile_id = profile_id.to_string();
    drop(queued(move || {
        let variant = variant_name()?;
        if secrets::ONE_ITEM {
            secrets::VAULTS.forget(&SystemKeychain, &variant, &profile_id);
            return Ok(());
        }
        for kind in Secret::ALL {
            if let Ok(entry) = keychain_entry(kind, &variant, &profile_id) {
                let _ = entry.delete_credential();
            }
        }
        Ok(())
    }));
}

/// Resolves once every keychain change asked for before it has run.
pub fn keychain_settled() -> Pending<()> {
    queued(|| Ok(()))
}

/// `job` on the keychain worker, behind every read and change before it.
pub(crate) fn queued<T: Send + 'static>(
    job: impl FnOnce() -> Result<T, String> + Send + 'static,
) -> Pending<T> {
    let pending = secrets::WORKER.queue(job);
    // A job finds its lock file under HOME, which a test sets to its own only
    // until it returns, so a test waits for the job, behind it in the queue.
    // That also has the reply there before GPUI's test scheduler polls for
    // it, as a wake from the worker's thread would fail the test. The cost:
    // no test sees a change still running once its caller goes on, which
    // only the worker's own tests in `secrets` show.
    #[cfg(test)]
    let _ = secrets::WORKER.queue(|| Ok(())).block();
    pending
}

/// A service apart from the passwords', so no profile id, however
/// hand-edited, names another profile's passphrase as its password. A `/`,
/// which `unsafe_component` refuses in a variant, so no variant's own
/// service can spell this one either.
fn passphrase_service(variant: &str) -> String {
    format!("{variant}/ssh-passphrase")
}

/// Apart from the others for the reason [`passphrase_service`] is.
fn proxy_password_service(variant: &str) -> String {
    format!("{variant}/proxy-password")
}

/// Apart from the others for the reason [`passphrase_service`] is.
fn ssh_password_service(variant: &str) -> String {
    format!("{variant}/ssh-password")
}

fn secret(kind: Secret, profile_id: &str) -> Result<Option<String>, String> {
    let profile_id = profile_id.to_string();
    secrets::WORKER.wait(move || read_secret(kind, &profile_id))
}

fn read_secret(kind: Secret, profile_id: &str) -> Result<Option<String>, String> {
    let what = kind.what();
    let variant = variant_name()?;
    if secrets::ONE_ITEM {
        return secrets::VAULTS
            .read(&SystemKeychain, &variant, kind, profile_id)
            .map_err(|error| format!("Could not read the {what} from the keychain: {error}"));
    }
    match keychain_entry(kind, &variant, profile_id)?.get_password() {
        Ok(secret) => Ok(Some(secret)),
        Err(keyring::Error::NoEntry) => Ok(None),
        Err(keyring::Error::BadEncoding(_)) => {
            Err(format!("The keychain {what} is not valid text."))
        }
        Err(error) => Err(format!(
            "Could not read the {what} from the keychain: {error}"
        )),
    }
}

fn set_secret(kind: Secret, profile_id: &str, secret: &str) -> Pending<()> {
    let (profile_id, secret) = (profile_id.to_string(), secret.to_string());
    queued(move || save_secret(kind, &profile_id, &secret))
}

fn save_secret(kind: Secret, profile_id: &str, secret: &str) -> Result<(), String> {
    let variant = variant_name()?;
    let saved = if secrets::ONE_ITEM {
        secrets::VAULTS.write(&SystemKeychain, &variant, kind, profile_id, secret)
    } else {
        keychain_entry(kind, &variant, profile_id)?
            .set_password(secret)
            .map_err(|error| error.to_string())
    };
    saved.map_err(|error| {
        format!(
            "Could not save the {} to the keychain: {error}",
            kind.what()
        )
    })
}

/// Secret Service on Linux, Credential Manager on Windows: an item per
/// secret. The account is the profile id and the service comes from the
/// variant name, which is what keeps a dev build's passwords apart from a
/// release build's. macOS keeps them in [`secrets::Vaults`].
fn keychain_entry(kind: Secret, variant: &str, profile_id: &str) -> Result<keyring::Entry, String> {
    keyring::Entry::new(&kind.item_service(variant), profile_id)
        .map_err(|error| format!("Could not reach the keychain: {error}"))
}

pub fn saved_queries(profile_id: &str) -> Vec<String> {
    let Ok(directory) = query_directory(profile_id) else {
        return Vec::new();
    };
    let Ok(entries) = fs::read_dir(directory) else {
        return Vec::new();
    };
    let mut names = entries
        .flatten()
        .filter_map(|entry| {
            let name = entry
                .file_name()
                .to_str()?
                .strip_suffix(".sql")?
                .to_string();
            validate_query_name(&name).ok()?;
            Some(name)
        })
        .collect::<Vec<_>>();
    names.sort();
    names
}

#[cfg(test)]
pub fn read_query(profile_id: &str, name: &str) -> Result<Option<String>, String> {
    read_file(&query_path(profile_id, name)?)
}

#[cfg(test)]
pub fn write_query(profile_id: &str, name: &str, sql: &str) -> Result<(), String> {
    write_file(&query_path(profile_id, name)?, sql)
}

/// Every query a profile saved, on its way out with the profile.
///
/// `profile_id` derives from the name, so a profile recreated under the name of
/// a removed one is handed the same id -- and would open a dead profile's
/// queries as its own. Leaving the directory behind is what makes that happen.
pub fn delete_queries(profile_id: &str) -> Result<(), String> {
    let directory = query_directory(profile_id)?;
    match fs::remove_dir_all(&directory) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(format!("Could not delete {}: {error}", directory.display())),
    }
}

pub fn delete_query(profile_id: &str, name: &str) -> Result<(), String> {
    let path = query_path(profile_id, name)?;
    match fs::remove_file(&path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(format!("Could not delete {}: {error}", path.display())),
    }
}

/// Move the query `previous` to `name` and nothing else: its bytes and
/// permissions stay as they are, since a tab bound to it may hold text the
/// user has not saved, and the file may have been edited outside DBDelve.
pub fn rename_saved_query(profile_id: &str, previous: &str, name: &str) -> Result<(), String> {
    if let Some(taken) = saved_queries(profile_id)
        .into_iter()
        .find(|taken| taken != previous && same_query_name(taken, name))
    {
        return Err(format!("A query named {taken} already exists."));
    }
    let from = query_path(profile_id, previous)?;
    let to = query_path(profile_id, name)?;
    rename_no_replace(&from, &to).map_err(|error| match error.kind() {
        io::ErrorKind::NotFound => format!("{previous} no longer exists."),
        _ => format!(
            "Could not rename {} to {}: {error}",
            from.display(),
            to.display()
        ),
    })
}

/// Whether two query names would name one file on a filesystem that ignores
/// case, which macOS's and Windows's do by default.
pub fn same_query_name(a: &str, b: &str) -> bool {
    a.to_lowercase() == b.to_lowercase()
}

pub fn validate_query_name(name: &str) -> Result<(), String> {
    match unsafe_component(name) {
        Some(reason) => Err(format!("Query name {reason}.")),
        None => Ok(()),
    }
}

/// The unsaved buffer for one tab. Tab 0 falls back to the single file a build
/// before per-tab buffers wrote, so a profile from such a build comes back with
/// its buffer rather than an empty editor.
///
/// The legacy file is read, never removed: the next write lands in the new
/// name, and deleting the old one would take the buffer away from an older
/// build run against the same directory afterwards.
pub fn read_scratch(profile_id: &str, tab: u64) -> Result<Option<String>, String> {
    match read_own_scratch(profile_id, tab)? {
        Some(sql) => Ok(Some(sql)),
        None if tab == 0 => read_file(&query_directory(profile_id)?.join(LEGACY_SCRATCH_FILE)),
        None => Ok(None),
    }
}

/// [`read_scratch`] without the fallback, for a file tab: what an older
/// build left is no file tab's unsaved text.
pub fn read_own_scratch(profile_id: &str, tab: u64) -> Result<Option<String>, String> {
    read_file(&query_directory(profile_id)?.join(scratch_file(tab)))
}

pub fn write_scratch(profile_id: &str, tab: u64, sql: &str) -> Result<(), String> {
    write_file(&query_directory(profile_id)?.join(scratch_file(tab)), sql)
}

/// Move tab `tab`'s scratch file, which would not read, out of the way of
/// the tab's own writes, to a name nothing writes or deletes, and say where.
/// A rename needs only the directory, so this works where the file cannot
/// be read, and the bytes stay as they were for the user to recover.
pub fn set_aside_scratch(profile_id: &str, tab: u64) -> Result<PathBuf, String> {
    let directory = query_directory(profile_id)?;
    let from = directory.join(scratch_file(tab));
    let to = (1..)
        .map(|n| directory.join(format!(".scratch-{tab}.unread-{n}.sql")))
        .find(|to| fs::symlink_metadata(to).is_err())
        .expect("some name is free");
    fs::rename(&from, &to)
        .map(|()| to)
        .map_err(|error| format!("Could not move {}: {error}", from.display()))
}

/// A file that is not there is not a failure: closing a buffer nothing was ever
/// typed into leaves no file to delete.
pub fn delete_scratch(profile_id: &str, tab: u64) -> Result<(), String> {
    let path = query_directory(profile_id)?.join(scratch_file(tab));
    match fs::remove_file(&path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(format!("Could not delete {}: {error}", path.display())),
    }
}

/// How much of a failed run's error a history line keeps. The file is read
/// whole on every connect, and a server can answer with pages of context.
const HISTORY_ERROR_CHARS: usize = 500;

/// One run of a statement, as the history keeps it.
///
/// Everything but the statement is optional, and omitted from the line when
/// unknown: a line from before runs were timed is a bare statement, and a run
/// whose answer never came back (the app quit under it) has only its start.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct HistoryEntry {
    /// The start, outcome, palette and its recall command can keep the same
    /// statement alive at once. A shared string still serializes as plain text.
    pub sql: gpui::SharedString,
    /// When the run was sent, in milliseconds since the epoch. With `sql`, what
    /// names the run: its outcome is written under the same pair.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub at: Option<u64>,
    /// How long it took, in milliseconds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ms: Option<u64>,
    /// How many rows it returned, for a statement that returns any columns.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rows: Option<u64>,
    /// The server's row count, for a statement that returned no columns.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub affected: Option<u64>,
    /// Whether the row limit kept fewer rows than it returned.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub capped: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub cancelled: bool,
}

/// A history line as either build wrote it: a bare statement before runs were
/// timed, an entry after.
#[derive(Deserialize)]
#[serde(untagged)]
enum HistoryLine {
    Bare(gpui::SharedString),
    Entry(HistoryEntry),
}

impl HistoryEntry {
    /// A run about to be sent, stamped with the wall clock: it is read back
    /// across launches, which an `Instant` cannot be.
    pub fn started(sql: impl Into<gpui::SharedString>) -> Self {
        let at = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |since| since.as_millis() as u64);
        Self {
            sql: sql.into(),
            at: Some(at),
            ..Self::default()
        }
    }

    /// This run, answered with `result`. Rows only for a statement with
    /// columns: the server's count is the answer to one without, and a
    /// `SELECT` that came back empty still returned zero rows.
    pub fn succeeded(&self, result: &QueryResult) -> Self {
        let returned = !result.columns.is_empty();
        Self {
            ms: Some(result.elapsed.as_millis() as u64),
            rows: returned.then(|| result.total_rows() as u64),
            affected: result.rows_affected.filter(|_| !returned),
            capped: result.capped_from.is_some() || result.stopped == Some(Stopped::AtLimit),
            cancelled: result.stopped == Some(Stopped::Cancelled),
            ..self.clone()
        }
    }

    /// This run, ended by `error`. A cancel keeps no error: it is the stop the
    /// user asked for, not something the statement got wrong.
    pub fn failed(&self, error: &DbError, elapsed: std::time::Duration, cancelled: bool) -> Self {
        Self {
            ms: Some(elapsed.as_millis() as u64),
            error: (!cancelled).then(|| error.message.chars().take(HISTORY_ERROR_CHARS).collect()),
            cancelled,
            ..self.clone()
        }
    }
}

/// One run on its way into a profile's history, newest at the end.
///
/// JSON per line rather than the SQL itself: a statement holds newlines,
/// semicolons and comments, so there is no separator to put between two of
/// them that is not also SQL. Appended rather than rewritten, so a run costs
/// one write and no history can be lost to a rewrite that failed halfway --
/// see [`compact_history`] for the one rewrite that does happen.
///
/// A run is written twice, as it is sent and again as it lands, the second
/// line carrying the outcome under the same `sql` and `at`. Reading keeps a
/// statement's latest run, the later line of it, so the outcome supersedes
/// the start without either line naming the other, and a run whose answer
/// never came still has its start. Rewriting the start line in place instead
/// would make every run a rewrite of the file.
pub fn append_history(profile_id: &str, entry: &HistoryEntry) -> Result<(), String> {
    let directory = query_directory(profile_id)?;
    fs::create_dir_all(&directory)
        .map_err(|error| format!("Could not create {}: {error}", directory.display()))?;
    let path = directory.join(HISTORY_FILE);
    let line = serde_json::to_string(entry)
        .map_err(|error| format!("Could not encode the statement: {error}"))?;
    let mut file = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path)
        .map_err(|error| format!("Could not open {}: {error}", path.display()))?;
    secure(&path)?;
    writeln!(file, "{line}")
        .map_err(|error| format!("Could not write {}: {error}", path.display()))?;
    compact_history(&path);
    Ok(())
}

/// Drops everything past [`HISTORY_DEPTH`] once the file has run
/// [`HISTORY_SLACK`] lines long, so the append in `append_history` cannot grow
/// it without bound.
///
/// Written through [`write_file`] rather than in place: the same
/// temporary-then-rename that protects every other file here, so a compaction
/// that fails halfway leaves the history it was trimming intact.
///
/// The rewrite is what [`decode_history`] would have returned anyway -- newest
/// first, each statement once, with what is known of its last run -- put back
/// oldest first so a later read walks it the same way. A bare line goes back
/// as an entry holding only its statement, which reads the same. Failures are
/// dropped: the history is still correct to read, it just costs the disk it
/// already had.
fn compact_history(path: &Path) {
    let Ok(text) = fs::read_to_string(path) else {
        return;
    };
    if text.lines().count() <= HISTORY_SLACK {
        return;
    }
    let mut kept = String::new();
    for entry in decode_history(&text).iter().rev() {
        let Ok(line) = serde_json::to_string(entry) else {
            return;
        };
        kept.push_str(&line);
        kept.push('\n');
    }
    let _ = write_file(path, &kept);
}

/// What this profile has run, newest first and each statement once, with what
/// is known of its last run. A missing or unreadable file reads as no history:
/// there is nothing here that the user wrote and cannot get back another way.
pub fn history(profile_id: &str) -> Vec<HistoryEntry> {
    let Ok(directory) = query_directory(profile_id) else {
        return Vec::new();
    };
    match fs::read_to_string(directory.join(HISTORY_FILE)) {
        Ok(text) => decode_history(&text),
        Err(_) => Vec::new(),
    }
}

/// A line that will not decode is skipped rather than ending the read: the file
/// is appended to on every run, and the half-written last line a crash leaves
/// behind is not a reason to lose everything before it.
///
/// Each statement is its latest run, by `at` rather than by line: two runs of
/// one statement can land in either order, and the earlier one's outcome,
/// written last, must not stand in for the run after it. A tie is one run, and
/// its later line is its outcome. A line with no `at`, from before runs were
/// timed, is older than any that has one. Statements are ordered by where that
/// run's line is, newest first, which is the order
/// [`crate::sql::remember_statement`] keeps them in as they are run.
fn decode_history(text: &str) -> Vec<HistoryEntry> {
    let mut latest: HashMap<gpui::SharedString, (usize, HistoryEntry)> = HashMap::new();
    let lines = text.lines().enumerate().filter_map(|(at_line, line)| {
        let entry = match serde_json::from_str(line).ok()? {
            HistoryLine::Bare(sql) => HistoryEntry {
                sql,
                ..HistoryEntry::default()
            },
            HistoryLine::Entry(entry) => entry,
        };
        Some((at_line, entry))
    });
    for (at_line, entry) in lines {
        match latest.get(&entry.sql) {
            Some((_, kept)) if kept.at > entry.at => {}
            _ => {
                latest.insert(entry.sql.clone(), (at_line, entry));
            }
        }
    }
    let mut kept: Vec<_> = latest.into_values().collect();
    kept.sort_by_key(|(at_line, _)| std::cmp::Reverse(*at_line));
    kept.into_iter()
        .take(HISTORY_DEPTH)
        .map(|(_, entry)| entry)
        .collect()
}

/// A missing or unreadable file reads as no cached grid: a stale or corrupt
/// snapshot is worth exactly as much as none, and must never be the reason
/// the app fails to start.
/// When a snapshot was taken, and the clock a snapshot's age is measured
/// against. A clock set before the epoch reads as 0 rather than refusing to
/// write a grid over it.
pub fn captured_at() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |since| since.as_secs())
}

pub fn read_grid(profile_id: &str, key: &str) -> Option<StoredGrid> {
    let path = grid_path(profile_id, key).ok()?;
    let text = fs::read_to_string(path).ok()?;
    serde_json::from_str(&text).ok()
}

/// Writes the first [`GRID_ROW_CAP`] rows atomically; `total_rows` is kept as
/// given, so a capped snapshot still reports the query's real size.
pub fn write_grid(profile_id: &str, key: &str, grid: &StoredGrid) -> Result<(), String> {
    let path = grid_path(profile_id, key)?;
    let capped;
    let grid = if grid.rows.len() > GRID_ROW_CAP {
        // Field by field rather than `..grid.clone()`: that clones the whole
        // row vector -- tens of megabytes, on the frame thread -- to keep the
        // first few thousand of it and drop the rest.
        capped = StoredGrid {
            columns: grid.columns.clone(),
            rows: grid.rows[..GRID_ROW_CAP].to_vec(),
            empty_document_rows: grid.empty_document_rows,
            ambiguous_json: grid.ambiguous_json,
            total_rows: grid.total_rows,
            stopped: grid.stopped,
            sort: grid.sort.clone(),
            order_by: grid.order_by.clone(),
            client_sort: grid.client_sort.clone(),
            widths: grid.widths.clone(),
            dragged: grid.dragged.clone(),
            hidden: grid.hidden.clone(),
            pinned: grid.pinned.clone(),
            parsed: grid.parsed.clone(),
            active: grid.active,
            last_query: grid.last_query.clone(),
            queued_slot: grid.queued_slot,
            batch_save: grid.batch_save,
            limit: grid.limit,
            filter: grid.filter.clone(),
            captured: grid.captured,
            edit: grid.edit.clone(),
            data_types: grid.data_types.clone(),
            cell_types: grid.cell_types.iter().take(GRID_ROW_CAP).cloned().collect(),
            plan: grid.plan.clone(),
            messages: grid.messages.clone(),
        };
        &capped
    } else {
        grid
    };
    // Even a capped snapshot can hold large cells. Stream to the staging
    // file so the grid and its entire JSON encoding never coexist in RAM.
    write_file_with(
        &path,
        |file| {
            let mut out = io::BufWriter::with_capacity(64 * 1024, file);
            serde_json::to_writer(&mut out, grid)?;
            out.flush()
        },
        |from, to| fs::rename(from, to),
    )
}

/// Every grid snapshot a profile cached, on its way out with the profile.
///
/// `profile_id` derives from the name, so a profile recreated under the name
/// of a removed one is handed the same id -- and would read a dead profile's
/// cached rows as its own. Leaving the directory behind is what makes that
/// happen.
pub fn delete_grids(profile_id: &str) -> Result<(), String> {
    let directory = grids_directory(profile_id)?;
    match fs::remove_dir_all(&directory) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(format!("Could not delete {}: {error}", directory.display())),
    }
}

/// Snapshots that belong to no tab any more.
///
/// A tab's key is made of what identifies it -- a query buffer's id, a
/// relation's schema and name -- so renaming a table strands its snapshot under
/// the old name with nothing left to remove it by. `live` is every key the
/// profile on disk still has a tab for, so a file that is in use is never the
/// one deleted. Failures are dropped: this is cache housekeeping, and a file
/// that could not be read or removed costs disk, not work.
pub fn prune_grids(profile_id: &str, live: &HashSet<String>) {
    let Ok(directory) = grids_directory(profile_id) else {
        return;
    };
    let Ok(entries) = fs::read_dir(&directory) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        // Only the snapshots themselves: a `.tmp` beside one is `write_file`
        // mid-write, and removing that is a different bug.
        if path.extension().and_then(|extension| extension.to_str()) != Some("json") {
            continue;
        }
        let Some(key) = path.file_stem().and_then(|stem| stem.to_str()) else {
            continue;
        };
        if !live.contains(key) {
            let _ = fs::remove_file(&path);
        }
    }
}

/// The cards of `schema`'s diagram the user moved or sized, in `database`,
/// which is none where a schema names its database or a profile has only
/// one. A file that is not there, will not read or will not parse is none:
/// the diagram is laid out afresh, which is all a lost arrangement costs.
pub fn read_diagram(profile_id: &str, database: Option<&str>, schema: &str) -> Vec<StoredCard> {
    let Ok(path) = diagram_path(profile_id, database, schema) else {
        return Vec::new();
    };
    let Ok(text) = fs::read_to_string(&path) else {
        return Vec::new();
    };
    match toml::from_str::<DiagramFile>(&text) {
        Ok(file) => file.cards,
        // Not the parser's message: it quotes the file, table names and all.
        Err(_) => {
            tracing::debug!("a diagram's saved arrangement did not parse");
            Vec::new()
        }
    }
}

/// Writes `schema`'s arranged cards in `database` atomically, or with none
/// left, removes the file.
pub fn write_diagram(
    profile_id: &str,
    database: Option<&str>,
    schema: &str,
    cards: &[StoredCard],
) -> Result<(), String> {
    let path = diagram_path(profile_id, database, schema)?;
    if cards.is_empty() {
        return match fs::remove_file(&path) {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(format!("Could not delete {}: {error}", path.display())),
        };
    }
    let text = toml::to_string(&DiagramFileOut { cards })
        .map_err(|error| format!("Could not encode the diagram: {error}"))?;
    write_file(&path, &text)
}

/// Every diagram arrangement a profile kept, on its way out with the
/// profile, for the reason [`delete_grids`] gives.
pub fn delete_diagrams(profile_id: &str) -> Result<(), String> {
    let directory = diagrams_directory(profile_id)?;
    match fs::remove_dir_all(&directory) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(format!("Could not delete {}: {error}", directory.display())),
    }
}

/// A snapshot nothing ever wrote has no file to remove.
pub fn remove_grid(profile_id: &str, key: &str) -> Result<(), String> {
    let path = grid_path(profile_id, key)?;
    match fs::remove_file(&path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(format!("Could not delete {}: {error}", path.display())),
    }
}

/// A query tab's grid key. The id alone is enough -- it is already a bare
/// integer, so nothing in it can collide with the escaping [`object_grid_key`]
/// does for schema and relation names.
pub fn query_grid_key(id: u64) -> String {
    format!("q-{id}")
}

/// One of a query tab's queued results. Two bare integers for the same reason
/// [`query_grid_key`] is one: neither can hold the `.` that separates them, so
/// no pair of them collides, and `q-{id}` itself has no separator to be read as
/// a queue result of some other tab.
pub fn queued_grid_key(id: u64, index: usize) -> String {
    format!("q-{id}.{index}")
}

/// An object tab's grid key. A schema or relation name can hold anything --
/// `/`, `.`, spaces, non-ASCII -- so every byte outside `[A-Za-z0-9_-]` is
/// percent-encoded, `.` included: it is this function's own separator, and a
/// name that happened to contain one would otherwise let two different tables
/// collide on one key (`"a.b"` + `"c"` and `"a"` + `"b.c"` would both read
/// `"a.b.c"` if `.` were left unescaped). The filter is a third component
/// under the same escaping, because it is part of the tab's identity.
///
/// An empty filter emits the two-component key it always has: a third
/// component on every key would orphan every snapshot already on disk, and
/// every restored relation tab would open empty and re-query.
pub fn object_grid_key(schema: &str, name: &str, filter: &str) -> String {
    let key = format!("o-{}.{}", escape_grid_key(schema), escape_grid_key(name));
    if filter.is_empty() {
        key
    } else {
        format!("{key}.{}", escape_grid_key(filter))
    }
}

/// [`object_grid_key`] for a tab of `database`, another database of the
/// connection's server, where the same schema and name name another table.
/// Under a prefix of its own, so it collides with no key of the connection's
/// own tabs; a tab with none has the key it always had.
pub fn object_grid_key_in(
    database: Option<&str>,
    schema: &str,
    name: &str,
    filter: &str,
) -> String {
    let key = object_grid_key(schema, name, filter);
    match database {
        Some(database) => format!("d-{}.{key}", escape_grid_key(database)),
        None => key,
    }
}

fn escape_grid_key(value: &str) -> String {
    let mut escaped = String::with_capacity(value.len());
    for byte in value.bytes() {
        if byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'-' {
            escaped.push(byte as char);
        } else {
            escaped.push_str(&format!("%{byte:02X}"));
        }
    }
    escaped
}

pub(crate) fn unsafe_component(value: &str) -> Option<&'static str> {
    if value.trim().is_empty() {
        Some("is empty")
    } else if value.contains(['/', '\\']) {
        Some("contains a path separator")
    } else if value.contains('\0') {
        Some("contains a NUL character")
    } else if value.starts_with('.') {
        Some("starts with a dot")
    } else {
        None
    }
}

/// `name` as one folder name on every platform: what a path separator, a
/// character Windows refuses or a control character would break becomes `-`,
/// a leading dot (hidden) or a trailing dot or space (dropped by Windows)
/// goes, and a name Windows keeps for a device is prefixed, since a suffix
/// after its extension leaves it one.
pub(crate) fn path_component(name: &str) -> String {
    let replaced: String = name
        .chars()
        .map(|character| match character {
            '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|' => '-',
            character if character.is_control() => '-',
            character => character,
        })
        .collect();
    let trimmed = replaced
        .trim()
        .trim_start_matches('.')
        .trim_end_matches(['.', ' '])
        .trim();
    match trimmed {
        "" => "Connection".to_string(),
        _ if windows_reserved(trimmed) => format!("_{trimmed}"),
        _ => trimmed.to_string(),
    }
}

/// Whether Windows takes `name` for a device: by what comes before its first
/// dot, whatever follows, so `CON.reports` is one too.
fn windows_reserved(name: &str) -> bool {
    let stem = name.split('.').next().unwrap_or(name).trim_end();
    let upper = stem.to_uppercase();
    let numbered = ["COM", "LPT"].iter().any(|device| {
        upper.strip_prefix(device).is_some_and(|number| {
            let mut digits = number.chars();
            matches!(
                (digits.next(), digits.next()),
                (Some('0'..='9' | '\u{b9}' | '\u{b2}' | '\u{b3}'), None)
            )
        })
    });
    numbered || matches!(upper.as_str(), "CON" | "PRN" | "AUX" | "NUL")
}

/// A folder name per connection, in `names`' order, from [`path_component`],
/// with ` 2`, ` 3`… after a name an earlier one took. Compared without case,
/// since macOS and Windows would make `Prod` and `prod` one folder.
pub(crate) fn connection_folders(names: &[&str]) -> Vec<String> {
    let mut taken = HashSet::new();
    names
        .iter()
        .map(|name| {
            let base = path_component(name);
            let folder = std::iter::once(base.clone())
                .chain((2..).map(|n| format!("{base} {n}")))
                .find(|folder| !taken.contains(&folder.to_lowercase()))
                .expect("some suffix is free");
            taken.insert(folder.to_lowercase());
            folder
        })
        .collect()
}

/// The channel's slug with `DBDELVE_VARIANT` unset or empty,
/// `<slug>-<variant>` otherwise.
///
/// The support directory, the keychain service and the log directory all come
/// from here, and they have to move together: a dev build that suffixed only
/// one of them would read the release's saved passwords or write its
/// `profiles.toml`. A variant that cannot be a path component is an error
/// rather than a fallback to the release name, for the same reason.
pub(crate) fn variant_name() -> Result<String, String> {
    variant_of(
        Channel::current(),
        std::env::var("DBDELVE_VARIANT").ok().as_deref(),
    )
}

fn variant_of(channel: Channel, variant: Option<&str>) -> Result<String, String> {
    let Some(variant) = variant.filter(|variant| !variant.is_empty()) else {
        return Ok(channel.slug().to_string());
    };
    if let Some(reason) = unsafe_component(variant) {
        return Err(format!("DBDELVE_VARIANT {reason}."));
    }
    // Stable's `nightly` and `nightly-<x>` would be Nightly's own names. Any
    // case, as macOS and Windows match directory names without it.
    let nightlys = variant
        .get(..7)
        .is_some_and(|start| start.eq_ignore_ascii_case("nightly"))
        && matches!(variant.as_bytes().get(7), None | Some(b'-'));
    if channel == Channel::Stable && nightlys {
        return Err("DBDELVE_VARIANT names DBDelve Nightly's own data.".into());
    }
    Ok(format!("{}-{variant}", channel.slug()))
}

/// Whether this is a channel's shipped build, on its own data and keychain,
/// rather than a dev or other variant's.
#[cfg(any(target_os = "macos", target_os = "linux", windows))]
pub(crate) fn is_shipped_build() -> bool {
    variant_name().is_ok_and(|name| name == Channel::current().slug())
}

/// macOS keeps Application Support, where every install before this already
/// has its data. Linux follows the XDG base directory spec. Windows uses the
/// roaming profile, which follows the user the way Application Support does.
pub(crate) fn dbdelve_directory() -> Result<PathBuf, String> {
    Ok(data_root()?.join(variant_name()?))
}

pub(crate) fn data_root() -> Result<PathBuf, String> {
    #[cfg(target_os = "macos")]
    {
        Ok(home()?.join("Library/Application Support"))
    }
    #[cfg(target_os = "windows")]
    {
        if let Some(appdata) = std::env::var_os("APPDATA").filter(|value| !value.is_empty()) {
            return Ok(PathBuf::from(appdata));
        }
        Ok(home()?.join("AppData").join("Roaming"))
    }
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    {
        Ok(
            match std::env::var_os("XDG_DATA_HOME").filter(|value| !value.is_empty()) {
                Some(data_home) => PathBuf::from(data_home),
                None => home()?.join(".local/share"),
            },
        )
    }
}

pub(crate) fn home() -> Result<PathBuf, String> {
    #[cfg(target_os = "windows")]
    let (key, value) = ("USERPROFILE", std::env::var_os("USERPROFILE"));
    #[cfg(not(target_os = "windows"))]
    let (key, value) = ("HOME", std::env::var_os("HOME"));
    value
        .filter(|home| !home.is_empty())
        .map(PathBuf::from)
        .ok_or_else(|| format!("{key} is not set."))
}

/// `~/x` as `x` under the home directory, the way a shell would have read it.
/// A path typed into the form never passes through a shell, so left alone the
/// `~` names a directory called `~` and the file is reported missing. Only the
/// current user's `~/`: `~other/x` would need the password database, and is
/// left as written along with everything else.
pub(crate) fn home_expanded(path: &str) -> PathBuf {
    expanded_against(path, home().ok().as_deref())
}

fn expanded_against(path: &str, home: Option<&Path>) -> PathBuf {
    // `is_separator` is `/` everywhere and also `\` on Windows.
    let rest = path
        .strip_prefix('~')
        .and_then(|rest| rest.strip_prefix(std::path::is_separator));
    match (rest, home) {
        (Some(rest), Some(home)) => home.join(rest),
        _ => PathBuf::from(path),
    }
}

pub fn query_directory(profile_id: &str) -> Result<PathBuf, String> {
    if let Some(reason) = unsafe_component(profile_id) {
        return Err(format!("Profile id {reason}."));
    }
    Ok(dbdelve_directory()?.join("queries").join(profile_id))
}

fn scratch_file(tab: u64) -> String {
    format!(".scratch-{tab}.sql")
}

fn query_path(profile_id: &str, name: &str) -> Result<PathBuf, String> {
    validate_query_name(name)?;
    Ok(query_directory(profile_id)?.join(format!("{name}.sql")))
}

/// A profile's queries and dashboards share a lifecycle. Removing a
/// profile removes both, even when its ID is reused on the next launch.
pub(crate) fn dashboard_path(
    profile_id: &str,
    config: &crate::db::ConnectionConfig,
) -> Result<PathBuf, String> {
    Ok(query_directory(profile_id)?.join(format!(".dashboard-{}.json", config.snapshot_key())))
}

fn grids_directory(profile_id: &str) -> Result<PathBuf, String> {
    if let Some(reason) = unsafe_component(profile_id) {
        return Err(format!("Profile id {reason}."));
    }
    Ok(dbdelve_directory()?.join("grids").join(profile_id))
}

fn diagrams_directory(profile_id: &str) -> Result<PathBuf, String> {
    if let Some(reason) = unsafe_component(profile_id) {
        return Err(format!("Profile id {reason}."));
    }
    Ok(dbdelve_directory()?.join("diagrams").join(profile_id))
}

/// A database's and a schema's names can hold anything, so each is escaped
/// ([`escape_file_name`]), `.` included, and the `.` between them is the only
/// one in the name. Behind a prefix that keeps empty names a file name.
///
/// Escaping can triple a name, so a pair too long for one file name (255 bytes
/// on ext4 and APFS, staging name included) keeps a prefix of its key and ends
/// in `~` and a hash of the whole key. Escaping never writes `~`, so no key
/// that fits can meet one cut short, and a key that fits keeps the name it
/// always had.
fn diagram_path(profile_id: &str, database: Option<&str>, schema: &str) -> Result<PathBuf, String> {
    let mut key = format!(
        "d-{}.{}",
        escape_file_name(database.unwrap_or_default()),
        escape_file_name(schema)
    );
    if key.len() > DIAGRAM_STEM_LIMIT {
        let digest = ring::digest::digest(&ring::digest::SHA256, key.as_bytes());
        let hash = hex::encode(&digest.as_ref()[..16]);
        key.truncate(DIAGRAM_STEM_LIMIT - "~".len() - hash.len());
        key = format!("{key}~{hash}");
    }
    Ok(diagrams_directory(profile_id)?.join(format!("{key}.toml")))
}

/// [`write_file_with`] stages beside the file as `<stem>.tmp-<pid>-<n>`: a
/// `u32` pid and a `u64` counter put at most 36 bytes after the stem.
const DIAGRAM_STEM_LIMIT: usize = 255 - ".tmp-".len() - 10 - "-".len() - 20;

/// Like [`escape_grid_key`], but upper-case letters are escaped too and the
/// hex is lower-case, so nothing it writes has a letter to fold: on a
/// case-insensitive file system (macOS, Windows) `"Sales"` and `"sales"`
/// would otherwise share one file.
fn escape_file_name(value: &str) -> String {
    let mut escaped = String::with_capacity(value.len());
    for byte in value.bytes() {
        if byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'_' || byte == b'-' {
            escaped.push(byte as char);
        } else {
            escaped.push_str(&format!("%{byte:02x}"));
        }
    }
    escaped
}

fn grid_path(profile_id: &str, key: &str) -> Result<PathBuf, String> {
    if let Some(reason) = unsafe_component(key) {
        return Err(format!("Grid key {reason}."));
    }
    Ok(grids_directory(profile_id)?.join(format!("{key}.json")))
}

/// `Ok(None)` for a file that is not there, which every caller has a sensible
/// answer for. A file that exists and could not be read does not get the same
/// answer -- that is the one that sends a person looking for lost work.
pub(crate) fn read_file(path: &Path) -> Result<Option<String>, String> {
    match fs::read_to_string(path) {
        Ok(text) => Ok(Some(text)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(format!("Could not read {}: {error}", path.display())),
    }
}

pub(crate) fn write_file(path: &Path, contents: &str) -> Result<(), String> {
    write_file_with(
        path,
        |file| file.write_all(contents.as_bytes()),
        |from, to| fs::rename(from, to),
    )
}

pub(crate) fn write_file_with(
    path: &Path,
    write: impl FnOnce(&mut fs::File) -> io::Result<()>,
    install: impl FnOnce(&Path, &Path) -> io::Result<()>,
) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)
            .map_err(|error| format!("Could not create {}: {error}", parent.display()))?;
    }
    use std::sync::atomic::{AtomicU64, Ordering};

    static NEXT_WRITE: AtomicU64 = AtomicU64::new(0);
    // Each writer owns its staging file, even across application instances.
    let temporary = path.with_extension(format!(
        "tmp-{}-{}",
        std::process::id(),
        NEXT_WRITE.fetch_add(1, Ordering::Relaxed)
    ));
    let mut options = fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options
        .open(&temporary)
        .map_err(|error| format!("Could not create {}: {error}", temporary.display()))?;
    let written = write(&mut file)
        .map_err(|error| format!("Could not write {}: {error}", temporary.display()))
        .and_then(|()| secure(&temporary))
        .and_then(|()| {
            drop(file);
            install(&temporary, path)
                .map_err(|error| format!("Could not replace {}: {error}", path.display()))
        });
    if written.is_err() {
        // Nothing reads a leftover temporary, and every failed write would
        // otherwise leave one behind for good.
        let _ = fs::remove_file(&temporary);
    }
    written
}

/// The filesystem, not a preceding existence check, decides whether the
/// destination is free or is the source entry under different casing.
pub(crate) fn rename_no_replace(from: &Path, to: &Path) -> io::Result<()> {
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    {
        use std::ffi::CString;
        use std::os::unix::ffi::OsStrExt;

        let from = CString::new(from.as_os_str().as_bytes())?;
        let to = CString::new(to.as_os_str().as_bytes())?;
        // SAFETY: both paths are valid NUL-terminated strings for this call.
        #[cfg(target_os = "macos")]
        let result = unsafe { libc::renamex_np(from.as_ptr(), to.as_ptr(), libc::RENAME_EXCL) };
        #[cfg(target_os = "linux")]
        let result = unsafe {
            libc::renameat2(
                libc::AT_FDCWD,
                from.as_ptr(),
                libc::AT_FDCWD,
                to.as_ptr(),
                libc::RENAME_NOREPLACE,
            )
        };
        if result == 0 {
            Ok(())
        } else {
            Err(io::Error::last_os_error())
        }
    }
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt;
        use windows_sys::Win32::Storage::FileSystem::MoveFileExW;

        let from: Vec<_> = from.as_os_str().encode_wide().chain(Some(0)).collect();
        let to: Vec<_> = to.as_os_str().encode_wide().chain(Some(0)).collect();
        // SAFETY: both paths are NUL-terminated; omitting REPLACE_EXISTING
        // makes the move refuse an occupied destination.
        if unsafe { MoveFileExW(from.as_ptr(), to.as_ptr(), 0) } != 0 {
            Ok(())
        } else {
            Err(io::Error::last_os_error())
        }
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux", windows)))]
    {
        let _ = (from, to);
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "An atomic no-overwrite query rename is unavailable on this platform.",
        ))
    }
}

/// Where the theme files a user drops in, and the themes imported from other
/// apps, are read from at startup.
pub(crate) fn theme_directory() -> Result<PathBuf, String> {
    Ok(dbdelve_directory()?.join("themes"))
}

/// Where map tiles fetched from the tile server are kept between runs. A
/// cache: deleting it costs a download and nothing else.
pub(crate) fn tile_directory() -> Result<PathBuf, String> {
    Ok(dbdelve_directory()?.join("tiles"))
}

/// Zed's native themes directory, then its Flatpak's on Linux.
pub(crate) fn zed_theme_directories() -> Result<Vec<PathBuf>, String> {
    #[cfg(target_os = "macos")]
    {
        Ok(vec![home()?.join(".config/zed/themes")])
    }
    #[cfg(target_os = "windows")]
    {
        Ok(vec![data_root()?.join("Zed").join("themes")])
    }
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    {
        let config = match std::env::var_os("XDG_CONFIG_HOME").filter(|value| !value.is_empty()) {
            Some(config_home) => PathBuf::from(config_home),
            None => home()?.join(".config"),
        };
        let directories = std::iter::once(config.join("zed").join("themes"));
        #[cfg(target_os = "linux")]
        let directories = directories.chain(
            home()
                .ok()
                .map(|home| home.join(".var/app/dev.zed.Zed/config/zed/themes")),
        );
        Ok(directories.collect())
    }
}

/// Where Zed installs extensions, each one a directory that may carry a
/// `themes/` of its own. Unlike the config, Windows keeps these under the local
/// profile rather than the roaming one.
pub(crate) fn zed_extension_directories() -> Result<Vec<PathBuf>, String> {
    #[cfg(target_os = "macos")]
    let root = data_root()?.join("Zed");
    #[cfg(target_os = "windows")]
    let root = match std::env::var_os("LOCALAPPDATA").filter(|value| !value.is_empty()) {
        Some(local) => PathBuf::from(local),
        None => home()?.join("AppData").join("Local"),
    }
    .join("Zed");
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    let root = data_root()?.join("zed");
    let directories = std::iter::once(root.join("extensions").join("installed"));
    #[cfg(target_os = "linux")]
    let directories = directories.chain(
        home()
            .ok()
            .map(|home| home.join(".var/app/dev.zed.Zed/data/zed/extensions/installed")),
    );
    Ok(directories.collect())
}

/// Where a private key another client kept in its own store is written, since
/// ssh reads a key only from a file.
pub(crate) fn ssh_key_directory() -> Result<PathBuf, String> {
    Ok(dbdelve_directory()?.join("ssh-keys"))
}

/// Replaces `path` whole, so importing again rewrites the same file. The
/// temporary is created `0600` rather than narrowed after its first write, and
/// `create_new` because `mode` applies only to a file being created. OpenSSH
/// refuses a key without a final newline, so one is added.
pub(crate) fn write_private_key(path: &Path, key: &[u8]) -> io::Result<()> {
    let directory = path.parent().ok_or(io::ErrorKind::InvalidInput)?;
    let mut builder = fs::DirBuilder::new();
    builder.recursive(true);
    let mut options = fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
        builder.mode(0o700);
        options.mode(0o600);
    }
    builder.create(directory)?;
    let mut temporary = path.as_os_str().to_owned();
    temporary.push(".tmp");
    let temporary = PathBuf::from(temporary);
    let _ = fs::remove_file(&temporary);
    let written = options
        .open(&temporary)
        .and_then(|mut file| {
            file.write_all(key)?;
            if !key.ends_with(b"\n") {
                file.write_all(b"\n")?;
            }
            Ok(())
        })
        .and_then(|()| fs::rename(&temporary, path));
    if written.is_err() {
        let _ = fs::remove_file(&temporary);
    }
    written
}

/// Connection settings live in these files -- host, port, user, database --
/// so `0600` holds regardless of whether `path` is being created or replaced.
/// `OpenOptions::mode` only sets this at creation, which is not enough for a
/// file that already existed with looser permissions from before this rule.
///
/// Windows has no mode bits. The file is created under the user's roaming
/// profile, and that directory's ACL is what keeps other users out.
fn secure(path: &Path) -> Result<(), String> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path, fs::Permissions::from_mode(0o600))
            .map_err(|error| format!("Could not set permissions on {}: {error}", path.display()))
    }
    #[cfg(windows)]
    {
        let _ = path;
        Ok(())
    }
}

/// Where what an agent's approved statements did is recorded, beside
/// `profiles.toml`.
pub(crate) const AGENT_AUDIT_FILE: &str = "agent-audit.jsonl";

// ponytail: the audit is rewritten to its newest `AUDIT_KEEP` lines once it
// passes `AUDIT_SLACK`, so a rewrite comes once per two thousand appends, and
// the line count is read from the file once and then kept, so an append never
// reads it. The upgrade is a size bound or rotation, if a user's audit ever
// needs to reach further back. Two windows can append to one file (a write
// outlives the bridge that started it), so every append and rewrite holds
// [`AGENT_AUDIT_LOCK`], and a kept count is trusted only while the file is the
// one it was counted on.
pub(crate) const AUDIT_KEEP: usize = 2_000;
/// Locked for the whole of an append and the rewrite it may make, beside the
/// audit and not the audit itself: a rewrite replaces the audit's file, and a
/// lock on the old one would no longer keep anyone out.
const AGENT_AUDIT_LOCK: &str = ".agent-audit.lock";
pub(crate) const AUDIT_SLACK: usize = 4_000;

/// The record of agent calls: append-only, one JSON object per line, never a
/// row value.
#[derive(Default)]
pub(crate) struct AuditLog {
    /// How many lines the file holds, read from it by the first append and
    /// kept from then on, with the length and file stamp the file had when it was
    /// last written here: a file another window has written since is counted
    /// again. `None` until then, and again after a write that failed, which
    /// may have left the end of the file cut.
    lines: Option<(usize, u64, u64)>,
}

impl AuditLog {
    /// Append `line`, which must hold no newline, as one line of the file.
    ///
    /// Private as profiles.toml is. The line and its newline go out in a
    /// single `write_all`: two writes could leave a line without its end. A
    /// file whose last line a crash left without one is ended first, so the
    /// two never run together, and the cut line stays where it is: lines are
    /// never parsed or rewritten here, only counted.
    ///
    /// Once the file passes [`AUDIT_SLACK`] lines it is rewritten to its
    /// newest [`AUDIT_KEEP`]. They are kept verbatim and never merged the way
    /// the history's are: a call's `started` line must stay a line of its own
    /// beside its `outcome`, since the pair is the proof that a statement was
    /// sent before it was answered.
    ///
    /// ponytail: the cut is by count, so a call still running when the file is
    /// rewritten (an approved write may run ten minutes) can lose its `started`
    /// line and keep its `outcome`, which still names the call, its statement
    /// and its decision. The upgrade is moving the cut back to the first line
    /// no earlier unmatched `started` line precedes.
    pub(crate) fn append(&mut self, line: &str) -> Result<(), String> {
        #[cfg(unix)]
        use std::os::unix::fs::{MetadataExt, OpenOptionsExt};

        let directory = dbdelve_directory()?;
        fs::create_dir_all(&directory)
            .map_err(|error| format!("Could not create {}: {error}", directory.display()))?;
        // Held to the end of this call, the rewrite included.
        let _locked = lock_audit(&directory.join(AGENT_AUDIT_LOCK))?;
        let path = directory.join(AGENT_AUDIT_FILE);
        let stamp = || {
            let meta = fs::metadata(&path).ok()?;
            #[cfg(unix)]
            let version = meta.ino();
            #[cfg(windows)]
            let version = std::os::windows::fs::MetadataExt::last_write_time(&meta);
            Some((meta.len(), version))
        };
        let known = self
            .lines
            .filter(|&(_, len, version)| stamp() == Some((len, version)));
        let (mut lines, cut) = match known {
            Some((lines, _, _)) => (lines, false),
            None => match fs::read(&path) {
                Ok(bytes) => {
                    let cut = bytes.last().is_some_and(|last| *last != b'\n');
                    let ended = bytes.iter().filter(|byte| **byte == b'\n').count();
                    (ended + usize::from(cut), cut)
                }
                Err(error) if error.kind() == io::ErrorKind::NotFound => (0, false),
                Err(error) => {
                    return Err(format!("Could not read {}: {error}", path.display()));
                }
            },
        };
        let mut options = fs::OpenOptions::new();
        #[cfg(unix)]
        options.mode(0o600);
        let mut file = options
            .create(true)
            .append(true)
            .open(&path)
            .map_err(|error| format!("Could not open {}: {error}", path.display()))?;
        // A file that existed before with looser bits keeps none of them.
        secure(&path)?;
        let mut text = String::with_capacity(line.len() + 2);
        if cut {
            text.push('\n');
        }
        text.push_str(line);
        text.push('\n');
        if let Err(error) = file.write_all(text.as_bytes()) {
            self.lines = None;
            return Err(format!("Could not write {}: {error}", path.display()));
        }
        drop(file);
        lines += 1;
        if lines > AUDIT_SLACK
            && let Some(kept) = keep_newest_audit_lines(&path)
        {
            lines = kept;
        }
        self.lines = stamp().map(|(len, version)| (lines, len, version));
        Ok(())
    }
}

fn lock_audit(path: &Path) -> Result<fs::File, String> {
    let mut options = fs::OpenOptions::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let file = options
        .create(true)
        .truncate(false)
        .write(true)
        .open(path)
        .map_err(|error| format!("Could not open {}: {error}", path.display()))?;
    file.lock()
        .map_err(|error| format!("Could not lock {}: {error}", path.display()))?;
    Ok(file)
}

/// Rewrite the audit to its newest [`AUDIT_KEEP`] lines, through
/// [`write_file`] so a rewrite that fails halfway leaves the file as it was.
/// Answers how many lines it holds now, or `None` when the rewrite did not
/// happen: the file is still correct to read, it just keeps its length, and
/// the next append tries again.
///
/// The text is read lossily: only a line cut by a crash can end in half a
/// character, and it is not a line anything reads.
fn keep_newest_audit_lines(path: &Path) -> Option<usize> {
    let bytes = fs::read(path).ok()?;
    let text = String::from_utf8_lossy(&bytes);
    let lines: Vec<&str> = text.split_inclusive('\n').collect();
    let kept = &lines[lines.len().saturating_sub(AUDIT_KEEP)..];
    write_file(path, &kept.concat()).ok()?;
    Some(kept.len())
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::db::rows;
    use crate::theme::ConnectionColor;

    /// The save path's own decode-then-encode, so the golden is what it writes.
    fn resaved(text: &str) -> String {
        encode_profiles(&decode_profiles(text, &[]).expect("the fixture loads"))
            .expect("the fixture encodes")
    }

    #[test]
    fn a_profiles_lock_keeps_every_other_holder_out_until_it_is_dropped() {
        with_home(|| {
            let held = lock_profiles().expect("the lock is taken");
            let path = dbdelve_directory().unwrap().join("profiles.lock");
            let other = fs::OpenOptions::new().write(true).open(&path).unwrap();
            assert!(
                matches!(other.try_lock(), Err(fs::TryLockError::WouldBlock)),
                "another window waits"
            );
            drop(held);
            other.try_lock().expect("the lock is free once dropped");
        });
    }

    #[test]
    fn every_engines_profile_saves_back_as_it_did() {
        let golden = include_str!("testdata/every-engine.resaved.toml");
        assert_eq!(resaved(include_str!("testdata/every-engine.toml")), golden);
        // Saving what was saved changes nothing.
        assert_eq!(resaved(golden), golden);
    }

    #[test]
    fn a_query_tabs_binding_round_trips_and_an_old_tab_reads_unbound() {
        let text = supported_stub(
            None,
            "[[profiles.open_queries]]\nid = 0\n\n\
             [[profiles.open_queries]]\nid = 1\ndatabase = \"other\"\nschema = \"s\"\n\n\
             [[profiles.open_queries]]\nid = 2\ndatabase = \"main\"\n",
        );
        let decoded = decode_profiles(&text, &[]).expect("the file loads");
        let tabs = &decoded.profiles[0].open_queries;
        assert_eq!(
            (tabs[0].database.clone(), tabs[0].schema.clone()),
            (None, None)
        );
        assert_eq!(
            (tabs[1].database.as_deref(), tabs[1].schema.as_deref()),
            (Some("other"), Some("s"))
        );
        assert_eq!(
            (tabs[2].database.as_deref(), tabs[2].schema.as_deref()),
            (Some("main"), None)
        );

        let saved = resaved(&text);
        assert_eq!(saved.matches("database = \"other\"").count(), 1, "{saved}");
        assert_eq!(saved.matches("schema = ").count(), 1, "{saved}");
        let again = decode_profiles(&saved, &[]).expect("what was written loads");
        assert_eq!(again.profiles[0].open_queries, *tabs);
        assert_eq!(
            resaved(&saved),
            saved,
            "saving what was saved changes nothing"
        );

        // A file from before the keys held tabs with neither, and writes
        // them back with neither.
        let old = supported_stub(None, "[[profiles.open_queries]]\nid = 0\n");
        let old_saved = resaved(&old);
        assert_eq!(old_saved.matches("database = ").count(), 1, "{old_saved}");
        assert!(!old_saved.contains("schema = "), "{old_saved}");
    }

    #[test]
    fn a_database_is_part_of_an_object_tabs_grid_key() {
        assert_eq!(
            object_grid_key_in(None, "main", "t", ""),
            object_grid_key("main", "t", ""),
            "a tab of the connection's own database keeps the key it always had"
        );
        let keys = [
            object_grid_key_in(None, "main", "t", ""),
            object_grid_key_in(Some("other"), "main", "t", ""),
            object_grid_key_in(Some("third"), "main", "t", ""),
            object_grid_key_in(Some("other"), "main", "t", "id = 1"),
        ];
        for (at, key) in keys.iter().enumerate() {
            assert_eq!(keys.iter().filter(|other| *other == key).count(), 1, "{at}");
        }
    }

    #[test]
    fn an_object_tabs_database_round_trips_and_an_old_tab_reads_as_the_profiles() {
        let text = supported_stub(
            None,
            "[[profiles.open_objects]]\nschema = \"main\"\nname = \"t\"\n\n\
             [[profiles.open_objects]]\nschema = \"main\"\nname = \"t\"\ndatabase = \"other\"\n",
        );
        let decoded = decode_profiles(&text, &[]).expect("the file loads");
        let tabs = &decoded.profiles[0].open_objects;
        assert_eq!(
            tabs.iter()
                .map(|tab| tab.database.as_deref())
                .collect::<Vec<_>>(),
            [None, Some("other")]
        );

        let saved = resaved(&text);
        assert_eq!(saved.matches("database = \"other\"").count(), 1, "{saved}");
        let again = decode_profiles(&saved, &[]).expect("what was written loads");
        assert_eq!(again.profiles[0].open_objects, *tabs);
        assert_eq!(
            resaved(&saved),
            saved,
            "saving what was saved changes nothing"
        );

        // A file from before the key held tabs without it, and writes them
        // back without it: the profile's own `database` is the only one.
        let old = supported_stub(
            None,
            "[[profiles.open_objects]]\nschema = \"main\"\nname = \"t\"\n",
        );
        let old_saved = resaved(&old);
        assert_eq!(old_saved.matches("database = ").count(), 1, "{old_saved}");
    }

    /// `decode_profiles` as it was before any profile could be unavailable:
    /// the reference every file with no unavailable profile must still match.
    fn decoded_as_before(text: &str) -> Result<ProfileList, String> {
        toml::from_str::<ProfileFile>(text)
            .map(|file| ProfileList {
                profiles: file.profiles,
                active: file.active,
                fonts: file.fonts,
                settings: file.settings,
                projects: file.projects,
                unavailable: Vec::new(),
            })
            .map_err(|error| error.to_string())
    }

    fn supported_stub(engine: Option<&str>, extra: &str) -> String {
        let engine = engine.map_or(String::new(), |engine| format!("engine = \"{engine}\"\n"));
        format!(
            "[[profiles]]\nid = 'a'\nname = 'A'\nhost = 'h'\ndatabase = 'd'\nuser = 'u'\n{engine}{extra}\n"
        )
    }

    #[test]
    fn a_save_keeps_what_a_newer_build_saved_and_this_one_does_not_read() {
        let saved = format!(
            "[settings]\ntheme = 'Old'\nnewer_switch = true\n\n\
             [settings.newer_table]\nrow = 'ask'\n\n{}",
            supported_stub(None, "newer_flag = true\n")
        );
        // This window's own list: a theme changed here, and nothing of the
        // keys it has no field for.
        let mut list = decode_profiles(&saved, &[]).expect("the file loads");
        list.settings.as_mut().expect("settings").theme = Some("New".to_string());
        let written: toml::Table = toml::from_str(&keeping_unknown_keys(
            &saved,
            &encode_profiles(&list).unwrap(),
        ))
        .expect("the save is TOML");
        let settings = written["settings"].as_table().expect("settings");
        assert_eq!(
            settings["theme"].as_str(),
            Some("New"),
            "this build's own value"
        );
        assert_eq!(settings["newer_switch"].as_bool(), Some(true));
        assert_eq!(settings["newer_table"]["row"].as_str(), Some("ask"));
        let profile = &written["profiles"][0];
        assert_eq!(profile["newer_flag"].as_bool(), Some(true));
        assert_eq!(profile["name"].as_str(), Some("A"));
        // Reads back as it did, and saving again changes nothing more.
        let again = toml::to_string_pretty(&written).unwrap();
        assert_eq!(
            decode_profiles(&again, &[]).unwrap(),
            decode_profiles(&encode_profiles(&list).unwrap(), &[]).unwrap()
        );
        assert_eq!(
            keeping_unknown_keys(&again, &encode_profiles(&list).unwrap()),
            again
        );

        // A file with nothing unknown is written exactly as encoded.
        let plain = encode_profiles(&list).unwrap();
        assert_eq!(keeping_unknown_keys(&plain, &plain), plain);
        // A repeated id cannot say which entry a key belongs to.
        let twice = format!(
            "{}{}",
            supported_stub(None, "newer_flag = true\n"),
            supported_stub(None, "")
        );
        assert!(unknown_keys(&twice).profiles.is_empty());
    }

    #[test]
    fn every_engine_spelling_decodes_as_it_does_today() {
        let mut engines = vec![None];
        for (spelling, _) in Engine::schemes().filter(|(_, engine)| engine.has_built_in_driver()) {
            engines.extend([
                Some(spelling.to_string()),
                Some(spelling.to_uppercase()),
                // A basic-string tab, which Engine::parse's trim reads past.
                Some(format!("  {spelling}\\t")),
            ]);
        }
        for engine in engines {
            let text = supported_stub(engine.as_deref(), "");
            let now = decode_profiles(&text, &[]);
            assert_eq!(now, decoded_as_before(&text), "{text}");
            assert_eq!(
                now.expect("a supported profile loads").profiles.len(),
                1,
                "{text}"
            );
        }
    }

    #[test]
    fn an_unreadable_system_colors_choice_costs_only_that_field() {
        for value in ["'yes'", "1", "[true]"] {
            let text = format!(
                "{}\n[settings]\ntheme = 'Dracula'\nmatch_system_colors = {value}\n",
                supported_stub(Some("postgres"), "")
            );
            let list = decode_profiles(&text, &[]).expect(value);
            let settings = list.settings.expect(value);
            assert_eq!(settings.theme.as_deref(), Some("Dracula"));
            assert_eq!(settings.match_system_colors, None);
            assert_eq!(list.profiles.len(), 1);
        }
    }

    #[test]
    fn an_unreadable_password_command_or_expiry_costs_only_that_field() {
        for (extra, command, expires) in [
            (
                "password_command = 'aws'\npassword_expires = -1",
                Some("aws"),
                None,
            ),
            (
                "password_command = 'aws'\npassword_expires = 4294967296",
                Some("aws"),
                None,
            ),
            (
                "password_command = 'aws'\npassword_expires = '900'",
                Some("aws"),
                None,
            ),
            (
                "password_command = 123\npassword_expires = 900",
                None,
                Some(900),
            ),
        ] {
            let text = format!(
                "{}{}",
                supported_stub(Some("postgres"), extra),
                supported_stub(Some("mysql"), "").replace("'a'", "'b'")
            );
            let list = decode_profiles(&text, &[]).expect(extra);
            let ids: Vec<&str> = list
                .profiles
                .iter()
                .map(|profile| profile.id.as_str())
                .collect();
            assert_eq!(ids, ["a", "b"], "{extra}");
            let profile = &list.profiles[0];
            assert_eq!(profile.password_command.as_deref(), command, "{extra}");
            assert_eq!(profile.password_expires, expires, "{extra}");
            assert_eq!(profile.host, "h", "{extra}");
        }
    }

    #[test]
    fn a_profile_on_generic_sql_is_held_back_whole() {
        let list = decode_profiles(&supported_stub(Some("generic"), ""), &[]).expect("loads");
        assert!(list.profiles.is_empty());
        assert_eq!(list.unavailable.len(), 1);
    }

    #[test]
    fn numeric_edges_decode_as_they_do_today() {
        for extra in [
            "port = 0",
            "port = 65535",
            "port = 65536",
            "port = -1",
            "statement_timeout = 0",
            "statement_timeout = 4294967295",
            "statement_timeout = 4294967296",
            "next_query_id = 0",
            "next_query_id = 9223372036854775807",
            "next_query_id = 18446744073709551615",
            "next_query_id = 18446744073709551616",
            "next_query_id = -1",
            "editor_font_size = 14",
            "editor_font_size = 15.5",
            "srv = 1",
        ] {
            let text = supported_stub(Some("postgres"), extra);
            assert_eq!(
                decode_profiles(&text, &[]),
                decoded_as_before(&text),
                "{text}"
            );
        }
        // Today reads a u64 above i64::MAX, which a detour through toml::Value
        // would refuse ("u64 value was too large"): the new reader must not take one.
        assert_eq!(
            decoded_as_before(&supported_stub(
                None,
                "next_query_id = 18446744073709551615"
            ))
            .unwrap()
            .profiles[0]
                .next_query_id,
            Some(u64::MAX)
        );
    }

    #[test]
    fn the_every_engine_file_decodes_as_it_does_today() {
        // Nested ssh, open_queries, open_objects and bars, the legacy entry, the alias.
        for text in [
            include_str!("testdata/every-engine.toml"),
            include_str!("testdata/every-engine.resaved.toml"),
        ] {
            assert_eq!(decode_profiles(text, &[]), decoded_as_before(text));
        }
        // Ids were never checked for uniqueness, and a repeated one still loads.
        let twice = supported_stub(Some("postgres"), "") + &supported_stub(Some("sqlite"), "");
        assert_eq!(decode_profiles(&twice, &[]), decoded_as_before(&twice));
        assert_eq!(decode_profiles(&twice, &[]).unwrap().profiles.len(), 2);
        // And what fails today fails with today's words.
        for broken in [
            "host = ",
            "[[profiles]]\nid = 'a'\n",
            "profiles = 3",
            "[[profiles]]\nport = 'x'\n",
        ] {
            assert_eq!(
                decode_profiles(broken, &[]),
                decoded_as_before(broken),
                "{broken}"
            );
            assert!(decode_profiles(broken, &[]).is_err(), "{broken}");
        }
    }

    /// A plugin profile as a later build would write it: no host, user or
    /// database, nested tabs, a datetime, keys this build has never heard of.
    const PLUGIN: &str = r#"
[[profiles]]
id = "ch"
name = "Oracle prod"
engine = "plugin:oracle"
speaks = "oracle"
created = 2026-10-01T09:00:00Z
statement_timeout = 30

[profiles.fields]
host = "ch.internal"
port = "9440"

[[profiles.open_queries]]
id = 0
active = true

[[profiles.open_objects]]
schema = "default"
name = "events"

[[profiles.open_objects.bars]]
column = "ts"
value = "1"
operator = "greater"
later = "kept"
"#;

    #[test]
    fn a_profile_on_an_engine_this_build_lacks_comes_back_whole() {
        let list =
            decode_profiles(PLUGIN, &[]).expect("one unreadable engine must not fail the file");
        assert!(
            list.profiles.is_empty(),
            "never decoded as a profile, so never restored"
        );
        let gone = &list.unavailable[0];
        assert_eq!(
            (gone.id.as_str(), gone.name.as_str(), gone.engine.as_str()),
            ("ch", "Oracle prod", "plugin:oracle")
        );
        // Table equality, so the datetime must come back a Datetime, not its string.
        let before: toml::Table = toml::from_str(PLUGIN).unwrap();
        let after: toml::Table = toml::from_str(&encode_profiles(&list).unwrap()).unwrap();
        assert_eq!(after["profiles"], before["profiles"]);
        // And as text, so the check does not lean on the reader under test:
        // every nested key, its value and the bare datetime, keys sorted.
        assert_eq!(
            encode_profiles(&list).unwrap(),
            r#"projects = []

[[profiles]]
created = 2026-10-01T09:00:00Z
engine = "plugin:oracle"
id = "ch"
name = "Oracle prod"
speaks = "oracle"
statement_timeout = 30

[profiles.fields]
host = "ch.internal"
port = "9440"

[[profiles.open_objects]]
name = "events"
schema = "default"

[[profiles.open_objects.bars]]
column = "ts"
later = "kept"
operator = "greater"
value = "1"

[[profiles.open_queries]]
active = true
id = 0
"#
        );
    }

    #[test]
    fn a_file_spelling_tomls_datetime_marker_decodes_as_it_does_today() {
        // Read into a Table, `keep` would be dropped beside the marker.
        let marked = stub("a", "postgres")
            + &PLUGIN.replace(
                "[profiles.fields]\n",
                "[profiles.fields]\nodd = { \"$__toml_private_datetime\" = \"2026-10-01T09:00:00Z\", keep = \"lost\" }\n",
            );
        assert!(marked.contains("keep = \"lost\""));
        assert_eq!(decode_profiles(&marked, &[]), decoded_as_before(&marked));
        // Spelled with escapes, with either string kind for the key, in any
        // place, nested in an array of tables, or after another key.
        for key in [
            "\"$\\u005F_toml_private_datetime\"",
            "\"$_\\U0000005Ftoml_private_datetime\"",
            "\"$__toml_private_datetime\"",
            "'$__toml_private_datetime'",
            "\"$__toml_private_Datetime\"",
        ] {
            let table = format!("{{ {key} = \"2026-10-01T09:00:00Z\", keep = \"lost\" }}");
            for place in [
                format!("odd = {table}\n"),
                format!("odd = [{table}]\n"),
                format!("odd = {{ first = 1, inner = {table} }}\n"),
            ] {
                let text = stub("a", "postgres")
                    + &stub("x", "y").replace("engine = 'y'\n", &format!("engine = true\n{place}"));
                assert!(decoded_as_before(&text).is_err(), "{text}");
                assert_eq!(
                    decode_profiles(&text, &[]),
                    decoded_as_before(&text),
                    "{text}"
                );
            }
        }
        // In a value it is only text: the profile is held back, and kept.
        let quoted =
            stub("a", "postgres") + &stub("x", "plugin:t") + "note = '$__toml_private_datetime'\n";
        let list = decode_profiles(&quoted, &[]).unwrap();
        assert_eq!(list.unavailable.len(), 1);
        assert!(
            encode_profiles(&list)
                .unwrap()
                .contains("note = \"$__toml_private_datetime\"")
        );
    }

    #[test]
    fn every_kind_of_datetime_comes_back_in_an_unavailable_profile() {
        let kinds = "offset = 1979-05-27T07:32:00-08:00\n\
                     fraction = 1979-05-27T00:32:00.999999Z\n\
                     local = 1979-05-27T07:32:00\n\
                     day = 1979-05-27\n\
                     time = 07:32:00\n\
                     [profiles.nested]\nat = [1979-05-27, 07:32:00]\n";
        let text = stub("a", "postgres") + &stub("x", "plugin:t") + kinds;
        let list = decode_profiles(&text, &[]).unwrap();
        assert_eq!(list.unavailable.len(), 1);
        let saved = encode_profiles(&list).unwrap();
        for line in [
            "offset = 1979-05-27T07:32:00-08:00\n",
            "fraction = 1979-05-27T00:32:00.999999Z\n",
            "local = 1979-05-27T07:32:00\n",
            "day = 1979-05-27\n",
            "time = 07:32:00\n",
            "at = [\n    1979-05-27,\n    07:32:00,\n]\n",
        ] {
            assert!(saved.contains(line), "{line} in {saved}");
        }
        assert_eq!(decode_profiles(&saved, &[]).unwrap(), list);
    }

    #[test]
    fn engine_tags_that_are_not_strings_hold_the_profile_back_whole() {
        for (tag, written) in [
            ("[1, 'a']", "[1, \"a\"]"),
            ("{ name = 'odbc' }", "{ name = \"odbc\" }"),
            ("3", "3"),
            ("true", "true"),
        ] {
            let text = stub("a", "postgres")
                + &stub("x", "y").replace("engine = 'y'", &format!("engine = {tag}"));
            // Before, the file would not load at all and was moved aside.
            assert!(decoded_as_before(&text).is_err(), "{tag}");
            let list = decode_profiles(&text, &[]).expect("held back, not failed");
            assert_eq!(
                (list.profiles.len(), list.unavailable.len()),
                (1, 1),
                "{tag}"
            );
            assert_eq!(list.unavailable[0].engine, written, "{tag}");
            let again = decode_profiles(&encode_profiles(&list).unwrap(), &[]).unwrap();
            assert_eq!(again, list, "{tag}");
        }
    }

    #[test]
    fn odd_top_level_shapes_decode_as_they_do_today() {
        let plugin = "{ id = 'x', name = 'X', engine = 'plugin:t' }";
        for text in [
            String::new(),
            "profiles = 3".to_string(),
            "profiles = 'plugin:t'".to_string(),
            format!("profiles = [1, {plugin}]"),
            format!("profiles = [{plugin}, 'a']"),
            "profiles = [[1]]".to_string(),
            "[profiles]\nid = 'x'\nname = 'X'\nengine = 'plugin:t'\n".to_string(),
            format!("profiles = {plugin}"),
            "unknown = 1\n".to_string() + &supported_stub(Some("postgres"), ""),
            "[elsewhere]\nengine = 'plugin:t'\n".to_string() + &supported_stub(None, ""),
        ] {
            assert_eq!(
                decode_profiles(&text, &[]),
                decoded_as_before(&text),
                "{text}"
            );
        }
        // An unknown top-level key beside an unavailable profile is skipped,
        // as it is beside supported ones, and not written back.
        let extra = "unknown = 1\n".to_string() + &stub("a", "postgres") + &stub("x", "plugin:t");
        let list = decode_profiles(&extra, &[]).unwrap();
        assert_eq!(list.unavailable.len(), 1);
        assert!(!encode_profiles(&list).unwrap().contains("unknown"));
    }

    #[test]
    fn an_unavailable_profile_keeps_its_place_and_the_file_is_not_moved_aside() {
        with_home(|| {
            let text = format!(
                "[[profiles]]\nid = 'a'\nname = 'A'\nhost = 'h'\ndatabase = 'd'\nuser = 'u'\nengine = 'postgres'\n\
                 {}\n[[profiles]]\nid = 'b'\nname = 'B'\nhost = ''\ndatabase = ''\nuser = ''\nengine = 'sqlite'\npath = '/b.db'\n",
                PLUGIN.replace("[[profiles]]\nid = \"ch\"", "[[profiles]]\nid = \"x\"")
            );
            let path = dbdelve_directory().unwrap().join(PROFILES_FILE);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(&path, &text).unwrap();

            let list = load_profiles(&[]).expect("a mixed file loads");
            assert!(
                !path
                    .with_file_name(format!("{PROFILES_FILE}.broken"))
                    .exists()
            );
            save_profiles(&list).unwrap();

            let saved: toml::Table = toml::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
            let ids: Vec<_> = saved["profiles"]
                .as_array()
                .unwrap()
                .iter()
                .map(|entry| entry["id"].as_str().unwrap())
                .collect();
            assert_eq!(ids, ["a", "x", "b"]);
        });
    }

    fn stub(id: &str, engine: &str) -> String {
        format!(
            "[[profiles]]\nid = '{id}'\nname = '{id}'\nhost = ''\ndatabase = ''\nuser = ''\nengine = '{engine}'\n"
        )
    }

    /// The ids `interleaved` writes, an unavailable one marked `*`.
    fn written(profiles: &[StoredProfile], unavailable: &[UnavailableProfile]) -> Vec<String> {
        interleaved(profiles, unavailable)
            .iter()
            .map(|entry| match entry {
                ProfileEntry::Supported(profile) => profile.id.clone(),
                ProfileEntry::Unavailable(gone) => format!("{}*", gone.id),
            })
            .collect()
    }

    #[test]
    fn unavailable_profiles_go_back_beside_the_profiles_they_followed() {
        // z above everything, x after a, y after a and b.
        let file = [
            ("z", "plugin:t"),
            ("a", "postgres"),
            ("x", "plugin:t"),
            ("b", "postgres"),
            ("y", "plugin:t"),
        ]
        .map(|(id, engine)| stub(id, engine))
        .concat();
        let list = decode_profiles(&file, &[]).unwrap();
        let c = decode_profiles(&stub("c", "postgres"), &[])
            .unwrap()
            .profiles;
        let order = |keep: &[&str]| {
            let profiles: Vec<_> = list
                .profiles
                .iter()
                .chain(&c)
                .filter(|profile| keep.contains(&profile.id.as_str()))
                .cloned()
                .collect();
            written(&profiles, &list.unavailable)
        };
        assert_eq!(order(&["a", "b"]), ["z*", "a", "x*", "b", "y*"]);
        // a removed: x had nothing else above it.
        assert_eq!(order(&["b"]), ["z*", "x*", "b", "y*"]);
        // b removed: y falls back to a, after x.
        assert_eq!(order(&["a"]), ["z*", "a", "x*", "y*"]);
        // A new profile goes last.
        assert_eq!(order(&["a", "b", "c"]), ["z*", "a", "x*", "b", "y*", "c"]);
    }

    #[test]
    fn an_unavailable_profile_is_written_once_when_ids_repeat() {
        // A hand-edited file: a twice, and an unavailable profile that is also a.
        let file = [
            ("a", "postgres"),
            ("x", "plugin:t"),
            ("a", "sqlite"),
            ("a", "plugin:t"),
        ]
        .map(|(id, engine)| stub(id, engine))
        .concat();
        let list = decode_profiles(&file, &[]).expect("repeated ids load, as they do today");
        assert_eq!((list.profiles.len(), list.unavailable.len()), (2, 2));
        // Each goes after the same occurrence of its nearest id, and only once.
        assert_eq!(
            written(&list.profiles, &list.unavailable),
            ["a", "x*", "a", "a*"]
        );
        // With the first a gone, occurrences count from the a that is left:
        // x is after it, and a*, whose second a is gone, falls back to it too.
        assert_eq!(
            written(&list.profiles[1..], &list.unavailable),
            ["a", "x*", "a*"]
        );
    }

    #[test]
    fn a_save_that_changes_nothing_keeps_every_place_when_ids_repeat() {
        let file = [
            ("a", "postgres"),
            ("b", "postgres"),
            ("x", "plugin:t"),
            ("a", "sqlite"),
            ("y", "plugin:t"),
        ]
        .map(|(id, engine)| stub(id, engine))
        .concat();
        let ids = |text: &str| -> Vec<String> {
            toml::from_str::<toml::Table>(text).unwrap()["profiles"]
                .as_array()
                .unwrap()
                .iter()
                .map(|entry| entry["id"].as_str().unwrap().to_string())
                .collect()
        };
        let list = decode_profiles(&file, &[]).unwrap();
        let saved = encode_profiles(&list).unwrap();
        assert_eq!(ids(&saved), ["a", "b", "x", "a", "y"]);
        let again = decode_profiles(&saved, &[]).unwrap();
        assert_eq!(again, list);
        assert_eq!(encode_profiles(&again).unwrap(), saved);
    }

    #[test]
    fn an_alias_or_no_engine_is_still_a_supported_profile() {
        let file = stub("a", "postgresql")
            + &stub("b", " MySQL ")
            + &stub("c", "x").replace("engine = 'x'\n", "");
        let list = decode_profiles(&file, &[]).unwrap();
        assert_eq!((list.profiles.len(), list.unavailable.len()), (3, 0));
    }

    #[test]
    fn an_engine_tag_that_is_not_a_string_is_an_unavailable_profile() {
        let list =
            decode_profiles(&stub("a", "x").replace("engine = 'x'", "engine = 3"), &[]).unwrap();
        assert_eq!(list.unavailable[0].engine, "3");
    }

    #[test]
    fn a_supported_profile_that_will_not_decode_still_fails_the_file() {
        let text = stub("a", "postgres") + "port = 'x'\n" + &stub("x", "plugin:t");
        assert!(decode_profiles(&text, &[]).is_err());
        assert_eq!(
            decode_profiles(&text, &[]),
            decoded_as_before(&text),
            "today's words"
        );
    }

    #[test]
    fn an_unavailable_profile_needs_an_id_and_a_name() {
        assert!(decode_profiles(&PLUGIN.replace("id = \"ch\"\n", ""), &[]).is_err());
        assert!(decode_profiles(&PLUGIN.replace("name = \"Oracle prod\"\n", ""), &[]).is_err());
    }

    #[test]
    fn a_mixed_files_supported_profiles_decode_as_they_would_alone() {
        let alone = include_str!("testdata/every-engine.toml")
            .replace("next_query_id = 3", "next_query_id = 18446744073709551615");
        let mixed = format!("{alone}\n{PLUGIN}");
        let (now, before) = (
            decode_profiles(&mixed, &[]).unwrap(),
            decoded_as_before(&alone).unwrap(),
        );
        assert_eq!(now.profiles, before.profiles);
        assert_eq!(
            (now.active, now.fonts, now.settings, now.projects),
            (
                before.active,
                before.fonts,
                before.settings,
                before.projects
            )
        );
        assert_eq!(now.unavailable.len(), 1);
    }

    #[test]
    fn a_mixed_file_saves_its_supported_profiles_as_a_plain_file_would() {
        let mixed = format!("{}\n{PLUGIN}", include_str!("testdata/every-engine.toml"));
        let mut saved: toml::Table =
            toml::from_str(&encode_profiles(&decode_profiles(&mixed, &[]).unwrap()).unwrap())
                .unwrap();
        saved["profiles"]
            .as_array_mut()
            .unwrap()
            .retain(|entry| entry["id"].as_str() != Some("ch"));
        assert_eq!(
            saved,
            toml::from_str::<toml::Table>(include_str!("testdata/every-engine.resaved.toml"))
                .unwrap()
        );
    }

    #[test]
    fn a_file_the_mixed_reader_cannot_hold_reads_as_it_does_today() {
        // A toml::Table cannot hold a u64 above i64::MAX, so the mixed pass fails
        // and the file falls back to today's decode: an unknown engine is a profile again
        // (restore reads it as Postgres with its notice, as today).
        let text = stub("a", "postgres")
            + &stub("c", "zz-unknown")
            + "next_query_id = 18446744073709551615\n";
        assert_eq!(decode_profiles(&text, &[]), decoded_as_before(&text));
        assert!(decode_profiles(&text, &[]).unwrap().unavailable.is_empty());
    }

    #[test]
    fn an_unavailable_profiles_identity_file_is_read_from_its_tunnel() {
        let tunnel = format!("{PLUGIN}\n[profiles.ssh]\nhost = 'j'\nidentity_file = '/k/key'\n");
        assert_eq!(
            decode_profiles(&tunnel, &[]).unwrap().unavailable[0].identity_file(),
            Some("/k/key")
        );
        assert_eq!(
            decode_profiles(PLUGIN, &[]).unwrap().unavailable[0].identity_file(),
            None
        );
    }

    pub(crate) fn odbc_plugin() -> &'static Plugin {
        Box::leak(Box::new(Plugin {
            id: "odbc".into(),
            name: "ODBC".into(),
            version: "0.0.0".into(),
            executable: PathBuf::from("/nonexistent/dbdelve-odbc"),
        }))
    }

    /// One profile on the ODBC plugin, as `Profile::stored` writes it.
    const ODBC: &str = r#"[[profiles]]
id = "db2"
name = "Db2"
host = ""
database = ""
user = "a@b.example"
engine = "plugin:odbc"
speaks = "generic"
connection = "DRIVER={IBM DB2 ODBC DRIVER};HOSTNAME=db.example;PORT=50000;DATABASE=x"
statement_timeout = 30
next_query_id = 1
mode = "read-only"
confirmed = []
open_queries = []
open_objects = []

[profiles.ssh]
host = "bastion.example"
user = ""
"#;

    #[test]
    fn a_plugin_profile_round_trips_while_its_plugin_is_installed() {
        let list = decode_profiles(ODBC, &[odbc_plugin()]).expect("loads");
        assert!(list.unavailable.is_empty());
        let stored = &list.profiles[0];
        assert_eq!(stored.engine.as_deref(), Some("plugin:odbc"));
        assert_eq!(stored.speaks.as_deref(), Some("generic"));
        assert_eq!(
            stored.connection.as_deref(),
            Some("DRIVER={IBM DB2 ODBC DRIVER};HOSTNAME=db.example;PORT=50000;DATABASE=x")
        );
        let written = encode_profiles(&list).unwrap();
        assert!(written.ends_with(ODBC), "{written}");
        assert_eq!(decode_profiles(&written, &[odbc_plugin()]).unwrap(), list);
    }

    #[test]
    fn a_plugin_profile_without_its_plugin_is_held_back_and_written_back_unchanged() {
        let list = decode_profiles(ODBC, &[]).expect("held back, not failed");
        assert!(list.profiles.is_empty());
        assert_eq!(list.unavailable[0].engine, "plugin:odbc");
        let before: toml::Table = toml::from_str(ODBC).unwrap();
        let after: toml::Table = toml::from_str(&encode_profiles(&list).unwrap()).unwrap();
        assert_eq!(after["profiles"], before["profiles"]);
    }

    #[test]
    fn a_plugin_profile_it_cannot_carry_is_held_back_whole() {
        for (from, to) in [
            ("speaks = \"generic\"", "speaks = \"clickhouse\""),
            ("speaks = \"generic\"", "speaks = \"mongodb\""),
            ("speaks = \"generic\"", "speaks = \"nope\""),
            ("speaks = \"generic\"\n", ""),
            ("speaks = \"generic\"", "speaks = 3"),
            ("DATABASE=x", "DATABASE=x;PWD=hunter2"),
            (
                "connection = \"DRIVER={IBM DB2 ODBC DRIVER};HOSTNAME=db.example;PORT=50000;DATABASE=x\"\n",
                "",
            ),
            ("engine = \"plugin:odbc\"", "engine = \"generic\""),
            ("engine = \"plugin:odbc\"", "engine = \"plugin:\""),
        ] {
            let text = ODBC.replace(from, to);
            let list = decode_profiles(&text, &[odbc_plugin()]).expect("held back, not failed");
            assert!(list.profiles.is_empty(), "{to}");
            let before: toml::Table = toml::from_str(&text).unwrap();
            let after: toml::Table = toml::from_str(&encode_profiles(&list).unwrap()).unwrap();
            assert_eq!(after["profiles"], before["profiles"], "{to}");
        }
    }

    #[test]
    fn a_connection_string_holding_a_password_is_never_written() {
        for key in [
            "PWD",
            "pwd",
            "Password",
            "Pass",
            "pass",
            "PSWD",
            "PASSWD",
            "Passphrase",
        ] {
            let mut list = decode_profiles(ODBC, &[odbc_plugin()]).unwrap();
            list.profiles[0].connection = Some(format!("DSN=x;{key}=hunter2"));
            let refused = encode_profiles(&list).unwrap_err();
            assert!(!refused.contains("hunter2"), "{key}: {refused}");
            assert!(refused.contains("Password field"), "{key}: {refused}");
            let text = ODBC.replace("DATABASE=x", &format!("DATABASE=x;{key}=hunter2"));
            let held = decode_profiles(&text, &[odbc_plugin()]).unwrap();
            assert!(held.profiles.is_empty(), "{key}");
        }
    }

    #[test]
    fn a_leading_tilde_is_the_home_directory() {
        let home = Path::new("/home/ada");
        assert_eq!(
            expanded_against("~/data/app.db", Some(home)),
            Path::new("/home/ada/data/app.db")
        );
        for path in ["/srv/app.db", "data/~/app.db", "~ada/app.db", "~"] {
            assert_eq!(expanded_against(path, Some(home)), Path::new(path));
        }
        // With no home directory to put in its place, the path is left as
        // typed and fails as missing, rather than resolving somewhere else.
        assert_eq!(expanded_against("~/app.db", None), Path::new("~/app.db"));
    }

    #[cfg(unix)]
    #[test]
    fn agent_audit_is_created_private_and_one_line_per_append() {
        use std::os::unix::fs::PermissionsExt;

        with_home(|| {
            let path = dbdelve_directory()
                .expect("the test home has a data directory")
                .join(AGENT_AUDIT_FILE);
            let mode = |path: &Path| {
                fs::metadata(path)
                    .expect("the file exists")
                    .permissions()
                    .mode()
                    & 0o777
            };

            let mut log = AuditLog::default();
            log.append(r#"{"a":1}"#).expect("the first line is written");
            log.append(r#"{"b":"x\ny"}"#)
                .expect("the second line is written");
            let text = fs::read_to_string(&path).expect("the file is readable");
            assert_eq!(text.lines().count(), 2, "{text:?}");
            for line in text.lines() {
                serde_json::from_str::<serde_json::Value>(line).expect("a line is JSON");
            }
            assert_eq!(mode(&path), 0o600);

            fs::set_permissions(&path, fs::Permissions::from_mode(0o644))
                .expect("the mode is settable");
            log.append(r#"{"c":3}"#).expect("the third line is written");
            assert_eq!(mode(&path), 0o600);
            assert_eq!(
                fs::read_to_string(&path)
                    .expect("the file is readable")
                    .lines()
                    .count(),
                3
            );
        });
    }

    #[test]
    fn agent_audit_counts_again_a_file_another_window_wrote() {
        with_home(|| {
            let (mut mine, mut other) = (AuditLog::default(), AuditLog::default());
            mine.append(r#"{"a":1}"#).expect("a line is written");
            for n in 0..3 {
                other
                    .append(&format!(r#"{{"b":{n}}}"#))
                    .expect("a line is written");
            }
            mine.append(r#"{"a":2}"#).expect("a line is written");
            assert_eq!(mine.lines.map(|(lines, _, _)| lines), Some(5));
            assert_eq!(audit_text().lines().count(), 5);
        });
    }

    fn audit_path() -> PathBuf {
        dbdelve_directory()
            .expect("the test home has a data directory")
            .join(AGENT_AUDIT_FILE)
    }

    fn audit_text() -> String {
        fs::read_to_string(audit_path()).expect("the audit is readable")
    }

    #[test]
    fn agent_audit_keeps_its_newest_lines_once_past_its_slack() {
        #[cfg(unix)]
        use std::os::unix::fs::PermissionsExt;

        with_home(|| {
            let mut log = AuditLog::default();
            for n in 0..=AUDIT_SLACK {
                log.append(&format!(r#"{{"n":{n}}}"#))
                    .expect("a line is written");
            }
            let kept: Vec<String> = (AUDIT_SLACK + 1 - AUDIT_KEEP..=AUDIT_SLACK)
                .map(|n| format!(r#"{{"n":{n}}}"#))
                .collect();
            let text = audit_text();
            let lines: Vec<_> = text.lines().collect();
            assert_eq!(lines.len(), AUDIT_KEEP);
            // Not `assert_eq!`: its failure would print two thousand lines.
            assert!(lines == kept, "the newest lines, in order and verbatim");
            #[cfg(unix)]
            assert_eq!(
                fs::metadata(audit_path())
                    .expect("the file exists")
                    .permissions()
                    .mode()
                    & 0o777,
                0o600
            );
            let beside = fs::read_dir(audit_path().parent().expect("the file has a directory"))
                .expect("the directory is readable")
                .filter_map(Result::ok)
                .map(|entry| entry.file_name().to_string_lossy().into_owned())
                .filter(|name| name.starts_with("agent-audit"))
                .collect::<Vec<_>>();
            assert_eq!(beside, [AGENT_AUDIT_FILE]);
        });
    }

    #[test]
    fn agent_audit_counts_an_existing_file_once() {
        with_home(|| {
            let full: String = (0..AUDIT_SLACK)
                .map(|n| format!("{{\"n\":{n}}}\n"))
                .collect();
            fs::create_dir_all(audit_path().parent().expect("the file has a directory"))
                .expect("the directory is creatable");
            fs::write(audit_path(), full).expect("the file is writable");

            let mut log = AuditLog::default();
            log.append(r#"{"last":1}"#).expect("a line is written");
            let text = audit_text();
            assert_eq!(text.lines().count(), AUDIT_KEEP, "compacted on that append");
            assert_eq!(text.lines().last(), Some(r#"{"last":1}"#));

            log.append(r#"{"last":2}"#).expect("a line is written");
            assert_eq!(
                audit_text().lines().count(),
                AUDIT_KEEP + 1,
                "the count was kept and the file not read again"
            );
        });
    }

    #[test]
    fn agent_audit_ends_a_cut_line_before_the_next() {
        with_home(|| {
            fs::create_dir_all(audit_path().parent().expect("the file has a directory"))
                .expect("the directory is creatable");
            fs::write(audit_path(), "{\"v\":1,\"id\":").expect("the file is writable");

            AuditLog::default()
                .append(r#"{"v":1,"id":2}"#)
                .expect("a line is written");
            assert_eq!(audit_text(), "{\"v\":1,\"id\":\n{\"v\":1,\"id\":2}\n");
        });
    }

    #[test]
    fn agent_audit_starts_a_missing_file() {
        with_home(|| {
            assert!(!audit_path().exists());
            AuditLog::default()
                .append(r#"{"v":1}"#)
                .expect("a line is written");
            assert_eq!(audit_text(), "{\"v\":1}\n");
        });
    }

    #[cfg(target_os = "windows")]
    #[test]
    fn a_tilde_and_backslash_is_the_home_directory_on_windows() {
        assert_eq!(
            expanded_against(r"~\data\app.db", Some(Path::new(r"C:\Users\ada"))),
            Path::new(r"C:\Users\ada\data\app.db")
        );
    }

    /// `HOME` is process-wide and the tests run in threads, so the ones that
    /// touch the disk take turns and each gets its own directory to be the
    /// whole of dbdelve's storage for the length of the test. The directory
    /// names the process too: nextest runs every test in a process of its own,
    /// where the counter always starts at one. Windows reads
    /// `APPDATA` instead, so that is pointed at the same temporary root.
    pub(crate) fn with_home<T>(body: impl FnOnce() -> T) -> T {
        static LOCK: std::sync::Mutex<u32> = std::sync::Mutex::new(0);

        let mut counter = LOCK.lock().unwrap_or_else(|error| error.into_inner());
        *counter += 1;
        // On Unix the home is short on purpose: the agent socket lives under
        // it, and under macOS's `temp_dir()` that path is about 117 bytes
        // against the 104 `sun_path` holds. Tests of the socket then bind the
        // path the app derives, not a stand-in for it.
        #[cfg(unix)]
        let root = PathBuf::from("/tmp");
        #[cfg(not(unix))]
        let root = std::env::temp_dir();
        let home = root.join(format!(
            "dbdelve-store-test-{}-{}",
            std::process::id(),
            *counter
        ));
        let _ = fs::remove_dir_all(&home);
        fs::create_dir_all(&home).expect("the test home must be creatable");

        let previous = std::env::var_os("HOME");
        // `XDG_DATA_HOME` goes with it: left set, it would point the storage
        // outside the test home on every platform that honours it.
        let previous_data_home = std::env::var_os("XDG_DATA_HOME");
        #[cfg(target_os = "windows")]
        let previous_appdata = std::env::var_os("APPDATA");
        #[cfg(target_os = "windows")]
        let previous_local_appdata = std::env::var_os("LOCALAPPDATA");
        #[cfg(target_os = "windows")]
        let previous_profile = std::env::var_os("USERPROFILE");
        // SAFETY: the lock above is what makes this the only thread reading or
        // writing the environment for as long as `body` runs.
        unsafe {
            std::env::set_var("HOME", &home);
            std::env::remove_var("XDG_DATA_HOME");
            #[cfg(target_os = "windows")]
            {
                std::env::set_var("USERPROFILE", &home);
                std::env::set_var("APPDATA", home.join("AppData").join("Roaming"));
                // Native drivers live outside the roaming profile.
                std::env::set_var("LOCALAPPDATA", home.join("AppData").join("Local"));
            }
        }
        let outcome = body();
        unsafe {
            match previous {
                Some(value) => std::env::set_var("HOME", value),
                None => std::env::remove_var("HOME"),
            }
            if let Some(value) = previous_data_home {
                std::env::set_var("XDG_DATA_HOME", value);
            }
            #[cfg(target_os = "windows")]
            {
                match previous_appdata {
                    Some(value) => std::env::set_var("APPDATA", value),
                    None => std::env::remove_var("APPDATA"),
                }
                match previous_local_appdata {
                    Some(value) => std::env::set_var("LOCALAPPDATA", value),
                    None => std::env::remove_var("LOCALAPPDATA"),
                }
                match previous_profile {
                    Some(value) => std::env::set_var("USERPROFILE", value),
                    None => std::env::remove_var("USERPROFILE"),
                }
            }
        }
        let _ = fs::remove_dir_all(&home);
        outcome
    }

    /// What `dbdelve_directory` appends to the home the test set, which is
    /// the platform's data directory and not one fixed path.
    fn data_path(variant: &str) -> PathBuf {
        #[cfg(target_os = "macos")]
        let relative = PathBuf::from("Library/Application Support");
        #[cfg(target_os = "windows")]
        let relative = PathBuf::from("AppData").join("Roaming");
        #[cfg(not(any(target_os = "macos", target_os = "windows")))]
        let relative = PathBuf::from(".local/share");
        relative.join(variant)
    }

    fn ids(names: &[&str]) -> Vec<String> {
        names.iter().map(|name| (*name).to_string()).collect()
    }

    /// The whole backward-compatibility story: a file written before modes
    /// existed has neither key, which is what `restore_profile` reads as
    /// Read-write with nothing silenced.
    #[test]
    fn a_profile_without_a_mode_loads_as_read_write() {
        with_home(|| {
            let toml = r#"
active = "local"

[[profiles]]
id = "local"
name = "local"
host = "localhost"
database = "postgres"
user = "shayan"
"#;
            let path = dbdelve_directory().unwrap().join(PROFILES_FILE);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(&path, toml).unwrap();

            let ProfileList { profiles, .. } = load_profiles(&[]).unwrap();
            let profile = &profiles[0];
            assert_eq!(profile.mode, None);
            assert!(profile.confirmed.is_empty());
        });
    }

    /// A value from a build this one is older than costs that one field, not
    /// every connection in the file. Both fields were typed enums until this
    /// test existed, so an unknown mode failed `load_profiles` outright and the
    /// user lost the lot.
    #[test]
    fn a_stored_mode_this_build_cannot_read_does_not_take_the_file_with_it() {
        with_home(|| {
            let toml = r#"
active = "local"

[[profiles]]
id = "local"
name = "local"
host = "localhost"
database = "postgres"
user = "shayan"
mode = "read-append"
confirmed = ["drop", "shred"]

[[profiles]]
id = "other"
name = "other"
host = "localhost"
database = "postgres"
user = "shayan"
"#;
            let path = dbdelve_directory().unwrap().join(PROFILES_FILE);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(&path, toml).unwrap();

            let ProfileList { profiles, .. } = load_profiles(&[]).unwrap();
            assert_eq!(profiles.len(), 2);
            // Kept raw here; `restore_profile` is where an unreadable slug
            // becomes a mode, and where it decides which way to fail.
            assert_eq!(profiles[0].mode.as_deref(), Some("read-append"));
            assert_eq!(profiles[0].confirmed, vec!["drop", "shred"]);
        });
    }

    #[test]
    fn a_mode_and_its_silenced_kinds_survive_a_round_trip() {
        with_home(|| {
            let stored = StoredProfile {
                id: "dev".into(),
                name: "Dev".into(),
                host: "127.0.0.1".into(),
                port: Some(5432),
                database: "dbdelve_dev".into(),
                user: "dbdelve".into(),
                sslmode: Some("verify-full".into()),
                root_certificate: None,
                client_certificate: None,
                client_key: None,
                engine: Some("postgres".into()),
                speaks: None,
                connection: None,
                path: None,
                account: None,
                private_key: None,
                warehouse: None,
                role: None,
                srv: None,
                options: None,
                login_database: None,
                aws_profile: None,
                aws_region: None,
                schema: None,
                service: None,
                editor_font_size: None,
                statement_timeout: Some(30),
                password_command: None,
                password_expires: None,
                next_query_id: Some(1),
                color: None,
                mode: Some("full".into()),
                chat_files: false,
                file_grants: Vec::new(),
                agent_visible: false,
                confirmed: vec!["drop".into(), "truncate".into()],
                open_query: None,
                ssm: None,
                proxy: None,
                kubernetes: None,
                cloud_sql: None,
                open_rows: Vec::new(),
                recent_files: Vec::new(),
                recent_added: Vec::new(),
                selected_rows: Vec::new(),
                include_databases: Vec::new(),
                include_schemas: Vec::new(),
                include_tables: Vec::new(),
                introspection_depth: None,
                startup_script: None,
                keep_alive_seconds: None,
                auto_reconnect: false,
                idle_timeout_minutes: None,
                time_zone: None,
                driver_properties: Vec::new(),
                ssh: None,
                open_queries: Vec::new(),
                open_boards: Vec::new(),
                open_objects: Vec::new(),
                folders: Vec::new(),
                pins: Vec::new(),
                folds: BTreeMap::new(),
            };

            save_profiles(&ProfileList {
                profiles: vec![stored.clone()],
                active: Some(stored.id.clone()),
                fonts: Some(StoredFonts::default()),
                settings: Some(StoredSettings::default()),
                projects: Vec::new(),
                unavailable: Vec::new(),
            })
            .unwrap();

            let ProfileList { profiles, .. } = load_profiles(&[]).unwrap();
            assert_eq!(profiles[0], stored);
        });
    }

    #[test]
    fn a_profile_survives_the_round_trip_through_toml() {
        // TOML refuses a scalar written after a table, so the open-object list
        // has to stay the last field -- and that is invisible until it fails.
        let profile = StoredProfile {
            id: "dev".into(),
            name: "Dev".into(),
            host: "127.0.0.1".into(),
            port: Some(5432),
            database: "dbdelve_dev".into(),
            user: "dbdelve".into(),
            sslmode: Some("verify-full".into()),
            root_certificate: Some("/etc/ssl/rds.pem".into()),
            client_certificate: None,
            client_key: None,
            engine: Some("postgres".into()),
            speaks: None,
            connection: None,
            path: None,
            account: None,
            private_key: None,
            warehouse: None,
            role: None,
            srv: None,
            options: None,
            login_database: None,
            aws_profile: None,
            aws_region: None,
            schema: None,
            service: None,
            editor_font_size: Some(16.0),
            statement_timeout: Some(30),
            password_command: None,
            password_expires: None,
            next_query_id: Some(7),
            color: None,
            mode: None,
            chat_files: false,
            file_grants: Vec::new(),
            agent_visible: false,
            confirmed: Vec::new(),
            open_query: Some("daily".into()),
            ssm: None,
            proxy: None,
            kubernetes: None,
            cloud_sql: None,
            open_rows: Vec::new(),
            recent_files: Vec::new(),
            recent_added: Vec::new(),
            selected_rows: Vec::new(),
            include_databases: Vec::new(),
            include_schemas: Vec::new(),
            include_tables: Vec::new(),
            introspection_depth: None,
            startup_script: None,
            keep_alive_seconds: None,
            auto_reconnect: false,
            idle_timeout_minutes: None,
            time_zone: None,
            driver_properties: Vec::new(),
            ssh: None,
            open_queries: Vec::new(),
            open_boards: Vec::new(),
            open_objects: vec![
                StoredObject {
                    database: None,
                    schema: "public".into(),
                    name: "accounts".into(),
                    routine: false,
                    structure: false,
                    diagram: false,
                    diagram_view: None,
                    kind: RelationKind::MaterializedView,
                    filter: String::new(),
                    filter_engine: None,
                    origin: None,
                    filters: Vec::new(),
                    active: true,
                    bars: Vec::new(),
                },
                StoredObject {
                    database: None,
                    schema: "public".into(),
                    name: "total(integer)".into(),
                    routine: true,
                    structure: false,
                    diagram: false,
                    diagram_view: None,
                    kind: RelationKind::default(),
                    filter: String::new(),
                    filter_engine: None,
                    origin: None,
                    filters: Vec::new(),
                    active: false,
                    bars: Vec::new(),
                },
            ],
            folders: Vec::new(),
            pins: Vec::new(),
            folds: BTreeMap::new(),
        };
        let file = ProfileFile {
            fonts: None,
            active: Some("dev".into()),
            settings: None,
            projects: Vec::new(),
            profiles: vec![profile.clone()],
        };

        let text = toml::to_string_pretty(&file).expect("profiles must encode");
        let decoded: ProfileFile = toml::from_str(&text).expect("profiles must decode");

        assert_eq!(decoded.profiles, vec![profile]);
        assert_eq!(decoded.active.as_deref(), Some("dev"));
    }

    #[test]
    fn a_row_limit_reads_back_from_a_plain_number_with_zero_for_none() {
        let limit = |settings: &str| {
            toml::from_str::<ProfileFile>(&format!("[settings]\n{settings}"))
                .expect("settings must decode")
                .settings
                .expect("settings were written")
                .row_limit()
        };
        // What every build before "No limit" wrote.
        assert_eq!(limit("preview_rows = 500"), Some(500));
        assert_eq!(limit(""), Some(crate::explorer::PREVIEW_ROW_LIMIT));
        assert_eq!(limit("preview_rows = 0"), None);
    }

    #[test]
    fn settings_without_csv_options_read_as_none() {
        let settings = toml::from_str::<ProfileFile>("[settings]\ntheme = \"Dark\"\n")
            .expect("settings must decode")
            .settings
            .expect("settings were written");
        assert_eq!(settings.csv_export, None);
    }

    #[test]
    fn csv_options_read_back_field_by_field() {
        let settings = toml::from_str::<ProfileFile>(
            "[settings]\n[settings.csv_export]\ndelimiter = \";\"\nline_end = \"crlf\"\n",
        )
        .expect("settings must decode")
        .settings
        .expect("settings were written");
        assert_eq!(
            settings.csv_export,
            Some(StoredCsvExport {
                delimiter: Some(";".into()),
                line_end: Some("crlf".into()),
                ..StoredCsvExport::default()
            })
        );
    }

    #[test]
    fn csv_options_of_the_wrong_type_cost_only_themselves() {
        let read = |table: &str| {
            decode_profiles(&format!("[settings]\ntheme = \"Dark\"\n{table}"), &[])
                .expect("a bad csv_export must not fail the file")
                .settings
                .expect("settings were written")
        };
        let settings = read(
            "[settings.csv_export]\ndelimiter = 1\nheader = \"yes\"\nnull = [1]\n\
             quote = \"all\"\nline_end = false\n",
        );
        assert_eq!(settings.theme.as_deref(), Some("Dark"));
        assert_eq!(
            settings.csv_export,
            Some(StoredCsvExport {
                quote: Some("all".into()),
                unread: true,
                ..StoredCsvExport::default()
            })
        );
        let settings = read("[settings.csv_export]\nheader = false\nquote = 3\n");
        assert_eq!(
            settings.csv_export,
            Some(StoredCsvExport {
                header: Some(false),
                unread: true,
                ..StoredCsvExport::default()
            })
        );
        // Not a table at all, and an array is not read by position.
        for value in ["5", "[\";\", false]"] {
            let settings = read(&format!("csv_export = {value}\n"));
            assert_eq!(settings.theme.as_deref(), Some("Dark"), "{value}");
            assert_eq!(settings.csv_export, None, "{value}");
        }
    }

    #[test]
    fn a_settings_table_this_build_does_not_know_still_decodes() {
        // What v0.8.2 meets in a file a later build wrote: `[settings]` has no
        // `deny_unknown_fields`, so `csv_export` is skipped like this one.
        let list = decode_profiles(
            "[settings]\ntheme = \"Dark\"\n[settings.future]\nanything = 1\n",
            &[],
        )
        .expect("an unknown settings table must not fail the file");
        let settings = list.settings.expect("settings were written");
        assert_eq!(settings.theme.as_deref(), Some("Dark"));
        assert_eq!(settings.csv_export, None);
    }

    #[test]
    fn default_settings_write_no_csv_options_table() {
        let text = encode_profiles(&ProfileList {
            profiles: Vec::new(),
            active: None,
            fonts: None,
            settings: Some(StoredSettings::default()),
            projects: Vec::new(),
            unavailable: Vec::new(),
        })
        .expect("settings must encode");
        assert!(!text.contains("csv_export"), "{text}");
    }

    #[test]
    fn a_profile_written_before_a_field_existed_still_loads() {
        // Every field added after the first release is `serde(default)`, and this
        // is the file already on disk for anyone who has run dbdelve before. A
        // decode error here reads as "no profiles", which is what the next save
        // would then write back.
        let ProfileList {
            profiles, active, ..
        } = decode_profiles(
            "\
[[profiles]]
id = \"dbdelve-dev\"
name = \"dbdelve_dev\"
host = \"127.0.0.1\"
port = 55432
database = \"dbdelve_dev\"
user = \"dbdelve\"
sslmode = \"prefer\"
open_objects = []
",
            &[],
        )
        .expect("a profile predating the optional fields must load");

        assert_eq!(active, None);
        let [profile] = &profiles[..] else {
            panic!("expected exactly one profile, got {}", profiles.len());
        };
        assert_eq!(profile.editor_font_size, None);
        assert_eq!(profile.root_certificate, None);
        assert_eq!(profile.open_query, None);
        assert_eq!(profile.color, None);
        // No limit, which is what it was running with.
        assert_eq!(profile.statement_timeout, None);
        // Signed in with the keychain's password, and still does.
        assert_eq!(profile.password_command, None);
        assert_eq!(profile.password_expires, None);
        // A profile predating tunnels connected directly, and still does.
        assert_eq!(profile.ssh, None);
        // And on the server's own search_path.
        assert_eq!(profile.schema, None);
    }

    /// A minimal profile the SSH tunnel tests vary just the `ssh` field of.
    fn a_stored_profile() -> StoredProfile {
        StoredProfile {
            id: "dev".into(),
            name: "Dev".into(),
            host: "127.0.0.1".into(),
            port: Some(5432),
            database: "dbdelve_dev".into(),
            user: "dbdelve".into(),
            sslmode: None,
            root_certificate: None,
            client_certificate: None,
            client_key: None,
            engine: Some("postgres".into()),
            speaks: None,
            connection: None,
            path: None,
            account: None,
            private_key: None,
            warehouse: None,
            role: None,
            srv: None,
            options: None,
            login_database: None,
            aws_profile: None,
            aws_region: None,
            schema: None,
            service: None,
            editor_font_size: None,
            statement_timeout: None,
            password_command: None,
            password_expires: None,
            next_query_id: Some(0),
            color: None,
            mode: None,
            chat_files: false,
            file_grants: Vec::new(),
            agent_visible: false,
            confirmed: Vec::new(),
            open_query: None,
            ssm: None,
            proxy: None,
            kubernetes: None,
            cloud_sql: None,
            open_rows: Vec::new(),
            recent_files: Vec::new(),
            recent_added: Vec::new(),
            selected_rows: Vec::new(),
            include_databases: Vec::new(),
            include_schemas: Vec::new(),
            include_tables: Vec::new(),
            introspection_depth: None,
            startup_script: None,
            keep_alive_seconds: None,
            auto_reconnect: false,
            idle_timeout_minutes: None,
            time_zone: None,
            driver_properties: Vec::new(),
            ssh: None,
            open_queries: Vec::new(),
            open_boards: Vec::new(),
            open_objects: Vec::new(),
            folders: Vec::new(),
            pins: Vec::new(),
            folds: BTreeMap::new(),
        }
    }

    fn written_alone(profile: StoredProfile) -> String {
        encode_profiles(&ProfileList {
            profiles: vec![profile],
            active: None,
            fonts: None,
            settings: None,
            projects: Vec::new(),
            unavailable: Vec::new(),
        })
        .unwrap()
    }

    #[test]
    fn open_rows_round_trip_capped_and_an_old_file_reads_none() {
        let mut profile = a_stored_profile();
        profile.open_rows = vec![
            "connection:3:dev".into(),
            "connection:3:dev/schema-public".into(),
        ];
        profile.selected_rows = vec![
            "connection:3:dev/table:public.a".into(),
            "connection:3:dev/table:public.b".into(),
        ];
        profile.ssh = Some(SshTunnel {
            host: "bastion".into(),
            ..Default::default()
        });
        let text = written_alone(profile.clone());
        let open = text.find("open_rows").expect("the open rows are written");
        let selected = text.find("selected_rows").expect("so is the selection");
        let tunnel = text.find("[profiles.ssh]").expect("and the tunnel");
        assert!(
            open < selected && selected < tunnel,
            "TOML cannot emit a scalar after a table, so both come before `ssh`:\n{text}"
        );
        let decoded = decode_profiles(&text, &[]).expect("the file loads");
        assert_eq!(decoded.profiles[0].open_rows, profile.open_rows);
        assert_eq!(decoded.profiles[0].selected_rows, profile.selected_rows);
        assert_eq!(
            written_alone(decoded.profiles[0].clone()),
            text,
            "saving what was saved changes nothing"
        );

        let bare = written_alone(a_stored_profile());
        assert!(
            !bare.contains("open_rows") && !bare.contains("selected_rows"),
            "a profile with none is written as it always was:\n{bare}"
        );
        let old = decode_profiles(&bare, &[]).expect("an older file loads");
        assert!(old.profiles[0].open_rows.is_empty());
        assert!(old.profiles[0].selected_rows.is_empty());
        let golden = include_str!("testdata/every-engine.resaved.toml");
        assert_eq!(resaved(include_str!("testdata/every-engine.toml")), golden);
        assert!(
            !golden.contains("open_rows"),
            "the fixtures hold neither key"
        );
    }

    #[test]
    fn recent_files_round_trip_before_the_tables_and_an_old_file_reads_none() {
        let mut profile = a_stored_profile();
        profile.recent_files = vec!["/work/orders.sql".into(), "/work/daily.sql".into()];
        profile.recent_added = vec!["/work/daily.sql".into(), "/work/orders.sql".into()];
        profile.ssh = Some(SshTunnel {
            host: "bastion".into(),
            ..Default::default()
        });
        let text = written_alone(profile.clone());
        let recent = text
            .find("recent_files")
            .expect("the recent files are written");
        let tunnel = text.find("[profiles.ssh]").expect("and the tunnel");
        assert!(
            recent < tunnel,
            "an array of strings before any table:\n{text}"
        );
        let decoded = decode_profiles(&text, &[]).expect("the file loads");
        assert_eq!(decoded.profiles[0].recent_files, profile.recent_files);
        assert_eq!(decoded.profiles[0].recent_added, profile.recent_added);
        assert!(
            text.find("recent_added")
                .is_some_and(|added| added < tunnel)
        );

        let bare = written_alone(a_stored_profile());
        assert!(!bare.contains("recent_files"), "{bare}");
        assert!(!bare.contains("recent_added"), "{bare}");
        let old = decode_profiles(&bare, &[]).expect("an older file loads");
        assert!(old.profiles[0].recent_files.is_empty());
        assert!(old.profiles[0].recent_added.is_empty());
    }

    #[test]
    fn a_connection_name_becomes_one_folder_and_colliding_names_get_their_own() {
        assert_eq!(path_component("Prod / EU: West"), "Prod - EU- West");
        assert_eq!(path_component(".hidden."), "hidden");
        assert_eq!(path_component("  "), "Connection");
        assert_eq!(path_component("con"), "_con");
        assert_eq!(path_component("COM1"), "_COM1");
        assert_eq!(path_component("CON.reports"), "_CON.reports");
        assert_eq!(path_component("com1.backup"), "_com1.backup");
        assert_eq!(path_component("LPT\u{b2}"), "_LPT\u{b2}");
        assert_eq!(path_component("Company"), "Company");
        assert_eq!(path_component("console.logs"), "console.logs");
        assert_eq!(
            connection_folders(&["Prod", "prod", "Prod/", "Dev", "Prod 2"]),
            ["Prod", "prod 2", "Prod-", "Dev", "Prod 2 2"]
        );
    }

    #[test]
    fn the_include_lists_round_trip_before_ssh_and_an_old_file_reads_unfiltered() {
        let mut profile = a_stored_profile();
        profile.include_databases = vec!["app*".into(), "Billing".into()];
        profile.include_schemas = vec!["public".into(), "tenant_?".into()];
        profile.ssh = Some(SshTunnel {
            host: "bastion".into(),
            ..Default::default()
        });
        let text = written_alone(profile.clone());
        let databases = text
            .find("include_databases")
            .expect("the database list is written");
        let schemas = text.find("include_schemas").expect("so is the schema list");
        let tunnel = text.find("[profiles.ssh]").expect("and the tunnel");
        assert!(
            databases < tunnel && schemas < tunnel,
            "TOML cannot emit a scalar after a table, so both come before `ssh`:\n{text}"
        );
        let decoded = decode_profiles(&text, &[]).expect("the file loads");
        assert_eq!(
            decoded.profiles[0].include_databases,
            profile.include_databases
        );
        assert_eq!(decoded.profiles[0].include_schemas, profile.include_schemas);
        assert_eq!(
            written_alone(decoded.profiles[0].clone()),
            text,
            "saving what was saved changes nothing"
        );

        let bare = written_alone(a_stored_profile());
        assert!(
            !bare.contains("include_databases") && !bare.contains("include_schemas"),
            "a profile with none is written as it always was:\n{bare}"
        );
        let old = decode_profiles(&bare, &[]).expect("an older file loads");
        assert!(old.profiles[0].include_databases.is_empty());
        assert!(old.profiles[0].include_schemas.is_empty());
        let golden = include_str!("testdata/every-engine.resaved.toml");
        assert_eq!(resaved(include_str!("testdata/every-engine.toml")), golden);
        assert!(
            !golden.contains("include_databases") && !golden.contains("include_schemas"),
            "the fixtures hold neither key"
        );
    }

    #[test]
    fn the_table_lists_round_trip_with_the_include_lists_and_an_old_file_has_none() {
        let mut profile = a_stored_profile();
        profile.include_schemas = vec!["public".into()];
        profile.include_tables = vec![
            StoredTableFilter {
                database: Some("app".into()),
                schema: "public".into(),
                tables: vec!["users".into(), "audit_*".into()],
            },
            StoredTableFilter {
                database: None,
                schema: "main".into(),
                tables: vec!["t?".into()],
            },
        ];
        profile.ssh = Some(SshTunnel {
            host: "bastion".into(),
            ..Default::default()
        });
        let text = written_alone(profile.clone());
        assert!(
            text.contains("[[profiles.include_tables]]"),
            "one table of its own per schema:\n{text}"
        );
        let second = text.rfind("[[profiles.include_tables]]").unwrap();
        assert!(
            !text[second..]
                .lines()
                .take(3)
                .any(|line| line.starts_with("database")),
            "a list with no database leaves the key out:\n{text}"
        );
        let decoded = decode_profiles(&text, &[]).expect("the file loads");
        assert_eq!(decoded.profiles[0].include_tables, profile.include_tables);
        assert_eq!(
            written_alone(decoded.profiles[0].clone()),
            text,
            "saving what was saved changes nothing"
        );

        let bare = written_alone(a_stored_profile());
        assert!(
            !bare.contains("include_tables"),
            "a profile with none is written as it always was:\n{bare}"
        );
        let old = decode_profiles(&bare, &[]).expect("an older file loads");
        assert!(old.profiles[0].include_tables.is_empty());
        let golden = include_str!("testdata/every-engine.resaved.toml");
        assert!(!golden.contains("include_tables"));
    }

    #[test]
    fn the_introspection_depth_round_trips_before_ssh_and_an_unknown_slug_reads_as_sizes() {
        use crate::session::Depth;
        let mut profile = a_stored_profile();
        profile.introspection_depth = Some("relations".into());
        profile.ssh = Some(SshTunnel {
            host: "bastion".into(),
            ..Default::default()
        });
        let text = written_alone(profile.clone());
        let depth = text
            .find("introspection_depth = \"relations\"")
            .expect("the depth is written");
        let tunnel = text.find("[profiles.ssh]").expect("and the tunnel");
        assert!(
            depth < tunnel,
            "TOML cannot emit a scalar after a table, so it comes before `ssh`:\n{text}"
        );
        let decoded = decode_profiles(&text, &[]).expect("the file loads");
        assert_eq!(
            decoded.profiles[0].introspection_depth,
            profile.introspection_depth
        );
        assert_eq!(
            written_alone(decoded.profiles[0].clone()),
            text,
            "saving what was saved changes nothing"
        );

        let bare = written_alone(a_stored_profile());
        assert!(
            !bare.contains("introspection_depth"),
            "a profile at the default is written as it always was:\n{bare}"
        );
        let old = decode_profiles(&bare, &[]).expect("an older file loads");
        assert_eq!(old.profiles[0].introspection_depth, None);

        // A slug a newer build wrote costs this one field and nothing else.
        let newer = text.replace("\"relations\"", "\"everything\"");
        let decoded = decode_profiles(&newer, &[]).expect("the profile still loads");
        assert_eq!(decoded.profiles[0].name, "Dev");
        let read = decoded.profiles[0]
            .introspection_depth
            .as_deref()
            .and_then(Depth::from_slug);
        assert_eq!(read.unwrap_or_default(), Depth::Sizes);

        let golden = include_str!("testdata/every-engine.resaved.toml");
        assert_eq!(resaved(include_str!("testdata/every-engine.toml")), golden);
        assert!(
            !golden.contains("introspection_depth"),
            "the fixtures hold no such key"
        );
    }

    #[test]
    fn the_startup_script_round_trips_before_ssh() {
        let mut profile = a_stored_profile();
        profile.startup_script =
            Some("SET search_path TO app, public;\nSET TIME ZONE 'UTC';".into());
        profile.ssh = Some(SshTunnel {
            host: "bastion".into(),
            ..Default::default()
        });
        let text = written_alone(profile.clone());
        let script = text.find("startup_script").expect("the script is written");
        let tunnel = text.find("[profiles.ssh]").expect("and the tunnel");
        assert!(
            script < tunnel,
            "TOML cannot emit a scalar after a table, so it comes before `ssh`:\n{text}"
        );
        let decoded = decode_profiles(&text, &[]).expect("the file loads");
        assert_eq!(
            decoded.profiles[0].startup_script, profile.startup_script,
            "a script comes back byte for byte"
        );
        assert_eq!(
            written_alone(decoded.profiles[0].clone()),
            text,
            "saving what was saved changes nothing"
        );

        let bare = written_alone(a_stored_profile());
        assert!(
            !bare.contains("startup_script"),
            "a profile with none is written as it always was:\n{bare}"
        );
        let golden = include_str!("testdata/every-engine.resaved.toml");
        assert_eq!(resaved(include_str!("testdata/every-engine.toml")), golden);
        assert!(!golden.contains("startup_script"));
    }

    #[test]
    fn the_keep_alive_round_trips_before_ssh() {
        let mut profile = a_stored_profile();
        profile.keep_alive_seconds = Some(120);
        profile.auto_reconnect = true;
        profile.ssh = Some(SshTunnel {
            host: "bastion".into(),
            ..Default::default()
        });
        let text = written_alone(profile.clone());
        let at = text
            .find("keep_alive_seconds = 120")
            .expect("it is written");
        let tunnel = text.find("[profiles.ssh]").expect("and the tunnel");
        assert!(
            at < tunnel,
            "TOML cannot emit a scalar after a table, so it comes before `ssh`:\n{text}"
        );
        let decoded = decode_profiles(&text, &[]).expect("the file loads");
        assert_eq!(decoded.profiles[0].keep_alive_seconds, Some(120));
        assert!(decoded.profiles[0].auto_reconnect);
        assert_eq!(
            written_alone(decoded.profiles[0].clone()),
            text,
            "saving what was saved changes nothing"
        );

        let bare = written_alone(a_stored_profile());
        assert!(
            !bare.contains("keep_alive") && !bare.contains("auto_reconnect"),
            "a profile with none is written as it always was:\n{bare}"
        );
        let golden = include_str!("testdata/every-engine.resaved.toml");
        assert_eq!(resaved(include_str!("testdata/every-engine.toml")), golden);
        assert!(!golden.contains("keep_alive"));
    }

    #[test]
    fn the_idle_timeout_round_trips_before_ssh() {
        let mut profile = a_stored_profile();
        profile.idle_timeout_minutes = Some(30);
        profile.ssh = Some(SshTunnel {
            host: "bastion".into(),
            ..Default::default()
        });
        let text = written_alone(profile.clone());
        let at = text
            .find("idle_timeout_minutes = 30")
            .expect("it is written");
        let tunnel = text.find("[profiles.ssh]").expect("and the tunnel");
        assert!(
            at < tunnel,
            "TOML cannot emit a scalar after a table, so it comes before `ssh`:\n{text}"
        );
        let decoded = decode_profiles(&text, &[]).expect("the file loads");
        assert_eq!(decoded.profiles[0].idle_timeout_minutes, Some(30));
        assert_eq!(
            written_alone(decoded.profiles[0].clone()),
            text,
            "saving what was saved changes nothing"
        );

        let bare = written_alone(a_stored_profile());
        assert!(
            !bare.contains("idle_timeout"),
            "a profile with none is written as it always was:\n{bare}"
        );
        let golden = include_str!("testdata/every-engine.resaved.toml");
        assert_eq!(resaved(include_str!("testdata/every-engine.toml")), golden);
        assert!(!golden.contains("idle_timeout"));
    }

    #[test]
    fn the_time_zone_and_driver_properties_round_trip_before_ssh() {
        let mut profile = a_stored_profile();
        profile.time_zone = Some("Europe/Paris".into());
        profile.driver_properties = vec![
            ("application_name".into(), "billing".into()),
            ("connect_timeout".into(), "5".into()),
        ];
        profile.ssh = Some(SshTunnel {
            host: "bastion".into(),
            ..Default::default()
        });
        let text = written_alone(profile.clone());
        let tunnel = text.find("[profiles.ssh]").expect("the tunnel is written");
        for key in ["time_zone = ", "driver_properties = "] {
            let at = text.find(key).expect("the key is written");
            assert!(
                at < tunnel,
                "TOML cannot emit a scalar after a table, so {key} comes before `ssh`:\n{text}"
            );
        }
        assert!(
            text.contains("driver_properties = [") && !text.contains("[profiles.driver_properties"),
            "an inline array of pairs, never a table:\n{text}"
        );
        let decoded = decode_profiles(&text, &[]).expect("the file loads");
        assert_eq!(decoded.profiles[0].time_zone, profile.time_zone);
        assert_eq!(
            decoded.profiles[0].driver_properties,
            profile.driver_properties
        );
        assert_eq!(
            written_alone(decoded.profiles[0].clone()),
            text,
            "saving what was saved changes nothing"
        );

        let bare = written_alone(a_stored_profile());
        assert!(
            !bare.contains("time_zone") && !bare.contains("driver_properties"),
            "a profile with neither is written as it always was:\n{bare}"
        );
        let golden = include_str!("testdata/every-engine.resaved.toml");
        assert_eq!(resaved(include_str!("testdata/every-engine.toml")), golden);
        assert!(!golden.contains("time_zone") && !golden.contains("driver_properties"));
    }

    #[test]
    fn a_profile_without_folders_or_pins_is_written_as_it_always_was() {
        let text = written_alone(a_stored_profile());
        assert!(
            !text.contains("folders") && !text.contains("pins"),
            "{text}"
        );
        // And a file from before they existed reads back and writes the same.
        assert_eq!(
            written_alone(decode_profiles(&text, &[]).unwrap().profiles.remove(0)),
            text
        );
    }

    #[test]
    fn folders_and_pins_survive_the_round_trip_after_the_open_objects() {
        let object = |schema: &str, name: &str, kind: &str| StoredShortcut {
            database: Some("dbdelve_dev".into()),
            schema: Some(schema.into()),
            name: Some(name.into()),
            kind: Some(kind.into()),
            ..StoredShortcut::default()
        };
        let query = StoredShortcut {
            query: Some("daily".into()),
            ..StoredShortcut::default()
        };
        let profile = StoredProfile {
            open_boards: Vec::new(),
            open_objects: vec![StoredObject {
                database: None,
                schema: "public".into(),
                name: "accounts".into(),
                routine: false,
                structure: false,
                diagram: false,
                diagram_view: None,
                kind: RelationKind::Table,
                filter: String::new(),
                filters: Vec::new(),
                active: true,
                filter_engine: None,
                origin: None,
                bars: Vec::new(),
            }],
            folders: vec![
                StoredFolder {
                    name: "a/b".into(),
                    members: vec![
                        object("public", "accounts", "table"),
                        object("public", "total(integer)", "function"),
                        query.clone(),
                    ],
                },
                StoredFolder {
                    name: "Empty".into(),
                    members: Vec::new(),
                },
            ],
            pins: vec![
                StoredShortcut {
                    folder: Some("a/b".into()),
                    ..StoredShortcut::default()
                },
                query,
            ],
            ..a_stored_profile()
        };
        let text = written_alone(profile.clone());
        assert!(
            text.find("[[profiles.open_objects]]") < text.find("[[profiles.folders]]"),
            "{text}"
        );
        assert_eq!(decode_profiles(&text, &[]).unwrap().profiles, [profile]);
    }

    #[test]
    fn explorer_folds_are_left_out_until_there_are_some_and_survive_the_round_trip() {
        let text = written_alone(a_stored_profile());
        assert!(!text.contains("folds"), "{text}");
        let old = decode_profiles(&text, &[]).unwrap().profiles.remove(0);
        assert!(old.folds.is_empty());

        let profile = StoredProfile {
            folders: vec![StoredFolder {
                name: "a/b".into(),
                members: Vec::new(),
            }],
            folds: BTreeMap::from([
                ("schema-public".into(), false),
                ("folder:3:a/b".into(), true),
            ]),
            ..a_stored_profile()
        };
        let text = written_alone(profile.clone());
        assert!(
            text.contains("[profiles.folds]\n\"folder:3:a/b\" = true\nschema-public = false\n"),
            "{text}"
        );
        assert_eq!(decode_profiles(&text, &[]).unwrap().profiles, [profile]);
    }

    #[test]
    fn a_folder_or_pin_this_build_cannot_read_costs_that_entry_alone() {
        let text = r#"
[[profiles]]
id = "local"
name = "local"
host = "localhost"
database = "postgres"
user = "shayan"

[[profiles.folders]]
members = []

[[profiles.folders]]
name = "Hot"

[[profiles.folders.members]]
query = 123

[[profiles.folders.members]]
query = "daily"

[[profiles.pins]]
query = 123

[[profiles.pins]]
folder = "Hot"
"#;
        let profile = decode_profiles(text, &[]).unwrap().profiles.remove(0);
        let daily = StoredShortcut {
            query: Some("daily".into()),
            ..StoredShortcut::default()
        };
        assert_eq!(
            profile.folders,
            [StoredFolder {
                name: "Hot".into(),
                members: vec![daily],
            }]
        );
        assert_eq!(
            profile.pins,
            [StoredShortcut {
                folder: Some("Hot".into()),
                ..StoredShortcut::default()
            }]
        );
    }

    #[test]
    fn an_unavailable_profiles_folders_and_pins_go_back_as_they_came() {
        let text = format!(
            "{}\n[[profiles.folders]]\nname = \"Hot\"\n\n[[profiles.folders.members]]\n\
             schema = \"default\"\nname = \"events\"\nkind = \"sequence\"\n\n\
             [[profiles.pins]]\nfolder = \"Hot\"\n",
            PLUGIN.trim_end()
        );
        let list = decode_profiles(&text, &[]).unwrap();
        assert_eq!(list.unavailable.len(), 1);
        let written = encode_profiles(&list).unwrap();
        for line in ["name = \"Hot\"", "kind = \"sequence\"", "folder = \"Hot\""] {
            assert!(written.contains(line), "{line} in:\n{written}");
        }
        assert_eq!(decode_profiles(&written, &[]).unwrap(), list);
    }

    #[test]
    fn ssm_profiles_are_unreadable_as_direct_connections_by_legacy_readers() {
        // v0.1.0 and v0.7.2 both decode engine as Option<String>. Keep this
        // independent of StoredProfile so changing its decoder cannot make
        // the downgrade check start testing the new reader instead.
        #[derive(Debug, Deserialize)]
        struct LegacyProfile {
            #[serde(default)]
            engine: Option<String>,
        }
        let direct = a_stored_profile();
        let legacy: LegacyProfile = toml::from_str(&toml::to_string(&direct).unwrap()).unwrap();
        assert_eq!(legacy.engine.as_deref(), Some("postgres"));
        for engine in [None, Some("postgres"), Some("mysql"), Some("plugin:odbc")] {
            let mut profile = direct.clone();
            profile.engine = engine.map(Into::into);
            profile.ssm = Some(crate::db::SsmTunnel {
                target: "i-0123456789abcdef0".into(),
                ..Default::default()
            });
            let text = toml::to_string(&profile).unwrap();
            assert!(toml::from_str::<LegacyProfile>(&text).is_err(), "{text}");
            assert_eq!(toml::from_str::<StoredProfile>(&text).unwrap(), profile);
        }
    }

    #[test]
    fn ssm_guard_survives_an_old_readers_unavailable_profile_round_trip() {
        let mut profile = a_stored_profile();
        profile.ssm = Some(crate::db::SsmTunnel {
            target: "i-0123456789abcdef0".into(),
            ..Default::default()
        });
        profile.open_query = Some("daily".into());
        profile.schema = Some("reporting".into());
        profile.mode = Some("read-only".into());
        let mut list = decode_profiles(&written_alone(a_stored_profile()), &[]).unwrap();
        list.profiles[0].id = "direct".into();
        list.profiles.push(profile.clone());
        list.active = Some(profile.id.clone());
        let text = encode_profiles(&list).unwrap();
        let tags: Tags = toml::from_str(&text).unwrap();
        // The pre-SSM reader's non-string engine branch holds it back. Its
        // table-preserving path must not lose the guard on a later save.
        assert!(matches!(
            tags.profiles[1].engine,
            Some(toml::Value::Table(_))
        ));
        let old = decode_mixed(&text, &[false, true]).unwrap();
        assert_eq!(old.profiles, [list.profiles[0].clone()]);
        assert_eq!(old.unavailable.len(), 1);
        let saved = encode_profiles(&old).unwrap();
        let upgraded = decode_profiles(&saved, &[]).unwrap();
        assert!(upgraded.unavailable.is_empty());
        assert_eq!(upgraded, list);
    }

    #[test]
    fn ssm_guard_requires_its_tunnel_even_on_the_plain_reader_fallback() {
        let profile = stub("ssm", "postgres").replace(
            "engine = 'postgres'",
            "engine = { ssm = { engine = 'postgres' } }",
        );
        for payload in ["", "ssm = {}\n", "ssm = false\n"] {
            for extra in ["", "odd = { '$__toml_private_datetime' = 'not a date' }\n"] {
                let text = format!("{profile}{payload}{extra}");
                assert!(decode_profiles(&text, &[]).is_err(), "{text}");
            }
        }
    }

    #[test]
    fn ssm_unknown_guard_constraints_are_preserved_as_unavailable() {
        for engine in [
            "{}",
            "{ other_transport = 'postgres' }",
            "{ ssm = { engine = 'postgres', future_constraint = true } }",
            "{ ssm = { engine = 'postgres' }, future_constraint = true }",
        ] {
            let text = stub("ssm", "postgres")
                .replace("engine = 'postgres'", &format!("engine = {engine}"))
                + "ssm = { target = 'i-0123456789abcdef0' }\n";
            let list = decode_profiles(&text, &[]).unwrap();
            assert!(list.profiles.is_empty(), "{text}");
            assert_eq!(list.unavailable.len(), 1);
            let original: toml::Table = toml::from_str(&text).unwrap();
            let saved: toml::Table = toml::from_str(&encode_profiles(&list).unwrap()).unwrap();
            assert_eq!(saved["profiles"], original["profiles"]);
        }
    }

    #[test]
    fn ssm_development_profiles_acquire_the_guard_on_save() {
        let text = stub("ssm", "postgres") + "ssm = { target = 'i-0123456789abcdef0' }\n";
        let list = decode_profiles(&text, &[]).unwrap();
        assert!(list.profiles[0].ssm.is_some());
        let saved = encode_profiles(&list).unwrap();
        let tags: Tags = toml::from_str(&saved).unwrap();
        assert!(matches!(
            tags.profiles[0].engine,
            Some(toml::Value::Table(_))
        ));
        assert_eq!(decode_profiles(&saved, &[]).unwrap(), list);
        let held = UnavailableProfile::held_back(&list.profiles[0], std::iter::empty()).unwrap();
        assert!(held.table["engine"].is_table());
    }

    #[test]
    fn ssm_unavailable_development_profiles_acquire_the_guard_without_losing_fields() {
        let text = ODBC.split("[profiles.ssh]").next().unwrap().to_owned()
            + "future = { nested = [1, 2], at = 2026-10-01T09:00:00Z }\n"
            + "ssm = { target = 'i-0123456789abcdef0' }\n";
        let unavailable = decode_profiles(&text, &[]).unwrap();
        assert!(unavailable.profiles.is_empty());
        let saved = encode_profiles(&unavailable).unwrap();
        let guarded = decode_profiles(&saved, &[]).unwrap();
        assert!(unavailable.unavailable[0].same_entry(&guarded.unavailable[0]));
        let original: toml::Table = toml::from_str(&text).unwrap();
        let written: toml::Table = toml::from_str(&saved).unwrap();
        let mut guarded = written["profiles"][0].as_table().unwrap().clone();
        assert!(guarded.remove("engine").unwrap().is_table());
        let mut original = original["profiles"][0].as_table().unwrap().clone();
        original.remove("engine");
        assert_eq!(guarded, original);
        let plugins = [odbc_plugin()];
        let upgraded = decode_profiles(&saved, &plugins).unwrap();
        assert_eq!(upgraded, decode_profiles(&text, &plugins).unwrap());
        assert!(upgraded.profiles[0].ssm.is_some());
        let mixed = saved + PLUGIN;
        let mixed = decode_profiles(&mixed, &plugins).unwrap();
        assert_eq!(mixed.profiles, upgraded.profiles);
        assert_eq!(mixed.unavailable.len(), 1);
        let saved = encode_profiles(&mixed).unwrap();
        assert_eq!(decode_profiles(&saved, &plugins).unwrap(), mixed);
    }

    #[test]
    fn ssm_profile_round_trip_preserves_the_route() {
        let mut profile = a_stored_profile();
        profile.ssm = Some(crate::db::SsmTunnel {
            target: "i-0123456789abcdef0".into(),
            profile: Some("production".into()),
            region: Some("ap-northeast-1".into()),
            aws_cli: Some("/opt/tools/aws".into()),
            session_manager_plugin: Some("/opt/tools/session-manager-plugin".into()),
            ..Default::default()
        });
        let text = toml::to_string(&profile).unwrap();
        let decoded: StoredProfile = toml::from_str(&text).unwrap();
        assert_eq!(decoded, profile);
        assert!(!text.contains("attempt"));
        let legacy = toml::to_string(&a_stored_profile()).unwrap();
        assert!(
            toml::from_str::<StoredProfile>(&legacy)
                .unwrap()
                .ssm
                .is_none()
        );
    }

    fn a_proxy() -> crate::db::proxy::Proxy {
        crate::db::proxy::Proxy {
            kind: crate::db::proxy::ProxyKind::HttpConnect,
            host: "proxy.example.test".into(),
            port: 3128,
            user: "relay".into(),
            password: None,
        }
    }

    #[test]
    fn proxied_profiles_are_unreadable_by_readers_without_the_proxy() {
        // v0.1.0 and v0.7.2 decode engine as Option<String>, and the builds
        // since SSM as a string or an `ssm` guard. Spelled out here, like the
        // SSM check above, so a change to StoredProfile cannot move them.
        #[derive(Debug, Deserialize)]
        struct LegacyProfile {
            #[serde(default)]
            engine: Option<String>,
        }
        #[derive(Debug, Deserialize)]
        #[serde(untagged, deny_unknown_fields)]
        #[allow(dead_code)]
        enum SsmAwareEngine {
            Plain(String),
            Ssm { ssm: SsmAwareGuard },
        }
        #[derive(Debug, Deserialize)]
        #[serde(deny_unknown_fields)]
        #[allow(dead_code)]
        struct SsmAwareGuard {
            engine: Option<String>,
        }
        #[derive(Debug, Deserialize)]
        struct SsmAwareProfile {
            #[serde(default)]
            engine: Option<SsmAwareEngine>,
        }
        let direct = toml::to_string(&a_stored_profile()).unwrap();
        let legacy: LegacyProfile = toml::from_str(&direct).unwrap();
        assert_eq!(legacy.engine.as_deref(), Some("postgres"));
        let aware: SsmAwareProfile = toml::from_str(&direct).unwrap();
        assert!(matches!(aware.engine, Some(SsmAwareEngine::Plain(_))));
        let ssm = crate::db::SsmTunnel {
            target: "i-0123456789abcdef0".into(),
            ..Default::default()
        };
        for engine in [None, Some("postgres"), Some("mysql"), Some("plugin:odbc")] {
            for ssm in [None, Some(ssm.clone())] {
                let mut profile = a_stored_profile();
                profile.engine = engine.map(Into::into);
                profile.ssm = ssm;
                profile.proxy = Some(a_proxy());
                let text = toml::to_string(&profile).unwrap();
                assert!(toml::from_str::<LegacyProfile>(&text).is_err(), "{text}");
                assert!(toml::from_str::<SsmAwareProfile>(&text).is_err(), "{text}");
                assert_eq!(toml::from_str::<StoredProfile>(&text).unwrap(), profile);
            }
        }
    }

    #[test]
    fn a_proxy_guard_requires_its_proxy_even_on_the_plain_reader_fallback() {
        let profile = stub("proxied", "postgres").replace(
            "engine = 'postgres'",
            "engine = { proxy = { engine = 'postgres' } }",
        );
        for payload in [
            "",
            "proxy = {}\n",
            "proxy = false\n",
            "ssm = { target = 'i-0123456789abcdef0' }\n",
        ] {
            for extra in ["", "odd = { '$__toml_private_datetime' = 'not a date' }\n"] {
                let text = format!("{profile}{payload}{extra}");
                assert!(decode_profiles(&text, &[]).is_err(), "{text}");
            }
        }
    }

    #[test]
    fn a_proxy_guard_survives_an_old_readers_unavailable_profile_round_trip() {
        let mut profile = a_stored_profile();
        profile.proxy = Some(a_proxy());
        let mut list = decode_profiles(&written_alone(a_stored_profile()), &[]).unwrap();
        list.profiles[0].id = "direct".into();
        list.profiles.push(profile.clone());
        let text = encode_profiles(&list).unwrap();
        let tags: Tags = toml::from_str(&text).unwrap();
        assert!(matches!(
            tags.profiles[1].engine,
            Some(toml::Value::Table(_))
        ));
        let old = decode_mixed(&text, &[false, true]).unwrap();
        assert_eq!(old.profiles, [list.profiles[0].clone()]);
        assert_eq!(old.unavailable.len(), 1);
        let upgraded = decode_profiles(&encode_profiles(&old).unwrap(), &[]).unwrap();
        assert!(upgraded.unavailable.is_empty());
        assert_eq!(upgraded, list);
        let held = UnavailableProfile::held_back(&profile, std::iter::empty()).unwrap();
        assert!(held.table["engine"]["proxy"].is_table());
    }

    #[test]
    fn an_unavailable_proxied_profile_acquires_the_guard_on_save() {
        let text = ODBC.split("[profiles.ssh]").next().unwrap().to_owned()
            + "proxy = { kind = 'socks5', host = 'proxy.example.test', port = 1080 }\n";
        let unavailable = decode_profiles(&text, &[]).unwrap();
        assert!(unavailable.profiles.is_empty());
        let saved = encode_profiles(&unavailable).unwrap();
        let guarded = decode_profiles(&saved, &[]).unwrap();
        assert!(unavailable.unavailable[0].same_entry(&guarded.unavailable[0]));
        let written: toml::Table = toml::from_str(&saved).unwrap();
        assert!(written["profiles"][0]["engine"]["proxy"].is_table());
        let plugins = [odbc_plugin()];
        let upgraded = decode_profiles(&saved, &plugins).unwrap();
        assert_eq!(upgraded, decode_profiles(&text, &plugins).unwrap());
        assert!(upgraded.profiles[0].proxy.is_some());
    }

    #[test]
    fn a_proxy_password_is_never_written() {
        let mut profile = a_stored_profile();
        profile.proxy = Some(crate::db::proxy::Proxy {
            password: Some("correct horse".into()),
            ..a_proxy()
        });
        let text = toml::to_string(&profile).unwrap();
        assert!(!text.contains("correct horse"), "{text}");
        assert!(!text.contains("password"), "{text}");
        let decoded: StoredProfile = toml::from_str(&text).unwrap();
        assert_eq!(decoded.proxy, Some(a_proxy()));
    }

    #[test]
    fn a_profile_written_before_the_flag_loads_hidden_and_saves_without_it() {
        let file = |extra: &str| {
            format!(
                "[[profiles]]\nid = \"a\"\nname = \"A\"\nhost = \"\"\ndatabase = \"\"\nuser = \"\"\n{extra}"
            )
        };
        for text in [file(""), file("agent_visible = false\n")] {
            let profiles = decode_profiles(&text, &[]).unwrap().profiles;
            assert!(!profiles[0].agent_visible, "{text}");
            let written = written_alone(profiles[0].clone());
            assert!(!written.contains("agent_visible"), "{written}");
        }
        assert!(decode_profiles("", &[]).unwrap().profiles.is_empty());
    }

    #[test]
    fn a_visible_profile_round_trips_ahead_of_its_tables() {
        let profile = StoredProfile {
            agent_visible: true,
            ssh: Some(SshTunnel {
                host: "dbdelve-bastion".into(),
                port: None,
                user: "tunnel".into(),
                identity_file: None,
                run_as: None,
                passphrase: String::new(),
                password: String::new(),
            }),
            open_boards: Vec::new(),
            open_objects: vec![StoredObject {
                schema: "public".into(),
                name: "accounts".into(),
                routine: false,
                structure: false,
                kind: RelationKind::default(),
                filter: String::new(),
                filter_engine: None,
                origin: None,
                filters: Vec::new(),
                active: true,
                bars: Vec::new(),
                diagram: false,
                diagram_view: None,
                database: None,
            }],
            ..a_stored_profile()
        };
        let text = written_alone(profile.clone());
        let flag = text.find("agent_visible = true").expect(&text);
        let first_table = text.find("\n[profiles.").expect(&text);
        assert!(flag < first_table, "{text}");
        assert_eq!(decode_profiles(&text, &[]).unwrap().profiles, vec![profile]);
    }

    #[test]
    fn cloud_sql_profiles_are_unreadable_by_readers_without_cloud_sql() {
        #[derive(Debug, Deserialize)]
        #[serde(untagged, deny_unknown_fields)]
        #[allow(dead_code)]
        enum KubernetesAwareEngine {
            Plain(String),
            Ssm { ssm: KubernetesAwareGuard },
            Proxy { proxy: KubernetesAwareGuard },
            Kubernetes { kubernetes: KubernetesAwareGuard },
        }
        #[derive(Debug, Deserialize)]
        #[serde(deny_unknown_fields)]
        #[allow(dead_code)]
        struct KubernetesAwareGuard {
            engine: Option<String>,
        }
        #[derive(Debug, Deserialize)]
        #[allow(dead_code)]
        struct KubernetesAwareProfile {
            #[serde(default)]
            engine: Option<KubernetesAwareEngine>,
        }

        let cloud_sql = crate::db::CloudSqlTunnel {
            ip: "private".into(),
            credentials_file: Some("/keys/sa.json".into()),
            ..crate::db::cloudsql::test_tunnel()
        };
        for engine in [None, Some("postgres"), Some("mysql"), Some("sqlserver")] {
            let mut profile = a_stored_profile();
            profile.engine = engine.map(Into::into);
            profile.cloud_sql = Some(cloud_sql.clone());
            let text = toml::to_string(&profile).unwrap();
            assert!(
                toml::from_str::<KubernetesAwareProfile>(&text).is_err(),
                "{text}"
            );
            assert_eq!(toml::from_str::<StoredProfile>(&text).unwrap(), profile);
        }

        let missing_table = stub("csql", "postgres").replace(
            "engine = 'postgres'",
            "engine = { cloud_sql = { engine = 'postgres' } }",
        );
        assert!(decode_profiles(&missing_table, &[]).is_err());
    }

    #[test]
    fn a_cloud_sql_ip_type_from_a_newer_build_still_loads_the_file() {
        let text = stub("csql", "postgres").replace(
            "engine = 'postgres'",
            "engine = { cloud_sql = { engine = 'postgres' } }\n\n[profiles.cloud_sql]\ninstance = 'p:r:i'\nip = 'auto'",
        );
        let decoded = decode_profiles(&text, &[]).unwrap();
        let profile = &decoded.profiles[0];
        assert_eq!(profile.cloud_sql.as_ref().unwrap().ip, "auto");
        assert!(profile.cloud_sql.as_ref().unwrap().validate().is_err());
    }

    #[test]
    fn kubernetes_profiles_are_unreadable_by_readers_without_kubernetes() {
        #[derive(Debug, Deserialize)]
        #[serde(untagged, deny_unknown_fields)]
        #[allow(dead_code)]
        enum ProxyAwareEngine {
            Plain(String),
            Ssm { ssm: ProxyAwareGuard },
            Proxy { proxy: ProxyAwareGuard },
        }
        #[derive(Debug, Deserialize)]
        #[serde(deny_unknown_fields)]
        #[allow(dead_code)]
        struct ProxyAwareGuard {
            engine: Option<String>,
        }
        #[derive(Debug, Deserialize)]
        #[allow(dead_code)]
        struct ProxyAwareProfile {
            #[serde(default)]
            engine: Option<ProxyAwareEngine>,
        }

        let k8s = crate::db::K8sTunnel {
            resource_kind: crate::db::K8sResourceKind::StatefulSet,
            kubeconfig: Some("/tmp/kubeconfig".into()),
            kubectl: Some("/opt/homebrew/bin/kubectl".into()),
            ..crate::db::k8s::test_tunnel()
        };
        for engine in [None, Some("postgres"), Some("mysql"), Some("plugin:odbc")] {
            let mut profile = a_stored_profile();
            profile.engine = engine.map(Into::into);
            profile.kubernetes = Some(k8s.clone());
            let text = toml::to_string(&profile).unwrap();
            assert!(
                toml::from_str::<ProxyAwareProfile>(&text).is_err(),
                "{text}"
            );
            assert_eq!(toml::from_str::<StoredProfile>(&text).unwrap(), profile);
        }

        let missing_table = stub("k8s", "postgres").replace(
            "engine = 'postgres'",
            "engine = { kubernetes = { engine = 'postgres' } }",
        );
        assert!(decode_profiles(&missing_table, &[]).is_err());
    }

    #[test]
    fn an_ssh_tunnel_with_every_field_survives_the_round_trip_through_toml() {
        let profile = StoredProfile {
            ssm: None,
            open_rows: Vec::new(),
            recent_files: Vec::new(),
            recent_added: Vec::new(),
            selected_rows: Vec::new(),
            ssh: Some(SshTunnel {
                host: "dbdelve-bastion".into(),
                port: Some(2222),
                user: "tunnel".into(),
                identity_file: Some("/home/dbdelve/.ssh/id_ed25519".into()),
                run_as: Some("postgres".into()),
                passphrase: String::new(),
                password: String::new(),
            }),
            ..a_stored_profile()
        };
        let file = ProfileFile {
            fonts: None,
            active: None,
            settings: None,
            projects: Vec::new(),
            profiles: vec![profile.clone()],
        };

        let text = toml::to_string_pretty(&file).expect("profiles must encode");
        let decoded: ProfileFile = toml::from_str(&text).expect("profiles must decode");

        assert_eq!(decoded.profiles, vec![profile]);
    }

    #[test]
    fn an_ssh_tunnel_with_only_a_host_survives_the_round_trip_through_toml() {
        let profile = StoredProfile {
            ssm: None,
            open_rows: Vec::new(),
            recent_files: Vec::new(),
            recent_added: Vec::new(),
            selected_rows: Vec::new(),
            ssh: Some(SshTunnel {
                host: "dbdelve-bastion".into(),
                port: None,
                user: String::new(),
                identity_file: None,
                run_as: None,
                passphrase: String::new(),
                password: String::new(),
            }),
            ..a_stored_profile()
        };
        let file = ProfileFile {
            fonts: None,
            active: None,
            settings: None,
            projects: Vec::new(),
            profiles: vec![profile.clone()],
        };

        let text = toml::to_string_pretty(&file).expect("profiles must encode");
        let decoded: ProfileFile = toml::from_str(&text).expect("profiles must decode");

        assert_eq!(decoded.profiles, vec![profile]);
        // So a tunnel without Run as saves as it did before the field existed.
        assert!(!text.contains("run_as"), "{text}");
    }

    #[test]
    fn a_persisted_databricks_token_is_usable_only_on_its_saved_workspace() {
        let item = token_item(
            &crate::db::databricks_host("https://ABC.example.com/"),
            "secret",
        );
        assert_eq!(
            bound_token(&item, "abc.example.com").as_deref(),
            Some("secret")
        );
        assert_eq!(bound_token(&item, "abc.example.com.other"), None);
        assert_eq!(bound_token("secret", "abc.example.com"), None);
    }

    #[test]
    fn libsql_tokens_are_bound_to_the_endpoint_including_the_port() {
        let scope = TokenScope::Libsql("libsql://db.example:8443".into());
        let (kind, endpoint) = token_slot(&scope);
        assert_eq!(kind, Secret::LibsqlToken);
        let item = token_item(endpoint, "token");
        assert_eq!(bound_token(&item, endpoint).as_deref(), Some("token"));
        assert_eq!(bound_token(&item, "libsql://db.example"), None);
        assert_eq!(bound_token(&item, "libsql://other.example:8443"), None);
    }

    #[test]
    fn a_saved_ssh_password_is_handed_only_to_the_login_it_was_typed_for() {
        let saved_for = SshTunnel {
            host: "bastion-a".into(),
            port: Some(2222),
            user: "dev@corp".into(),
            password: "hunter2\nwith a newline".into(),
            ..SshTunnel::default()
        };
        let item = ssh_password_item(&saved_for);
        assert_eq!(
            bound_password(&item, &saved_for).as_deref(),
            Some("hunter2\nwith a newline")
        );
        // The password the form carries does not decide it, only the login.
        let reopened = SshTunnel {
            password: String::new(),
            identity_file: Some("~/.ssh/k".into()),
            ..saved_for.clone()
        };
        assert!(bound_password(&item, &reopened).is_some());
        for moved in [
            SshTunnel {
                host: "bastion-b".into(),
                ..saved_for.clone()
            },
            SshTunnel {
                port: None,
                ..saved_for.clone()
            },
            SshTunnel {
                user: "root".into(),
                ..saved_for.clone()
            },
        ] {
            assert_eq!(bound_password(&item, &moved), None, "{moved:?}");
        }
        assert_eq!(
            bound_password("hunter2", &saved_for),
            None,
            "not an item of ours"
        );
    }

    #[test]
    fn a_key_passphrase_and_an_ssh_password_are_never_written() {
        let tunnel = SshTunnel {
            host: "dbdelve-bastion".into(),
            identity_file: Some("/home/dbdelve/.ssh/id_ed25519".into()),
            passphrase: "correct horse".into(),
            password: "hunter2".into(),
            ..SshTunnel::default()
        };
        let file = ProfileFile {
            fonts: None,
            active: None,
            settings: None,
            projects: Vec::new(),
            profiles: vec![StoredProfile {
                ssm: None,
                ssh: Some(tunnel.clone()),
                ..a_stored_profile()
            }],
        };

        let text = toml::to_string_pretty(&file).expect("profiles must encode");
        assert!(!text.contains("correct horse"), "{text}");
        assert!(!text.contains("passphrase"), "{text}");
        assert!(!text.contains("hunter2"), "{text}");
        assert!(!text.contains("password"), "{text}");

        let decoded: ProfileFile = toml::from_str(&text).expect("profiles must decode");
        assert_eq!(
            decoded.profiles[0].ssh,
            Some(SshTunnel {
                passphrase: String::new(),
                password: String::new(),
                ..tunnel
            })
        );
    }

    #[test]
    fn an_active_schema_survives_the_round_trip_through_toml_beside_a_tunnel() {
        let profile = StoredProfile {
            schema: Some(r#"Sales "EU""#.into()),
            ssm: None,
            open_rows: Vec::new(),
            recent_files: Vec::new(),
            recent_added: Vec::new(),
            selected_rows: Vec::new(),
            ssh: Some(SshTunnel {
                host: "dbdelve-bastion".into(),
                ..SshTunnel::default()
            }),
            ..a_stored_profile()
        };
        let file = ProfileFile {
            fonts: None,
            active: None,
            settings: None,
            projects: Vec::new(),
            profiles: vec![profile.clone()],
        };

        let text = toml::to_string_pretty(&file).expect("profiles must encode");
        let decoded: ProfileFile = toml::from_str(&text).expect("profiles must decode");

        assert_eq!(decoded.profiles, vec![profile]);
    }

    #[test]
    fn a_service_survives_the_round_trip_through_toml_with_no_host() {
        let profile = StoredProfile {
            host: String::new(),
            user: String::new(),
            service: Some("harness".into()),
            ..a_stored_profile()
        };
        let file = ProfileFile {
            fonts: None,
            active: None,
            settings: None,
            projects: Vec::new(),
            profiles: vec![profile.clone()],
        };

        let text = toml::to_string_pretty(&file).expect("profiles must encode");
        let decoded: ProfileFile = toml::from_str(&text).expect("profiles must decode");

        assert_eq!(decoded.profiles, vec![profile]);
    }

    #[test]
    fn a_password_command_survives_the_round_trip_through_toml_beside_a_tunnel() {
        // Scalars, so declared after `ssh` they would encode and then fail to
        // decode.
        let profile = StoredProfile {
            password_command: Some("printf %s \"$TOKEN\" # %USERNAME%".into()),
            password_expires: Some(900),
            ssm: None,
            ssh: Some(SshTunnel {
                host: "bastion".into(),
                port: None,
                user: "tunnel".into(),
                identity_file: None,
                run_as: None,
                passphrase: String::new(),
                password: String::new(),
            }),
            ..a_stored_profile()
        };
        let file = ProfileFile {
            fonts: None,
            active: None,
            settings: None,
            projects: Vec::new(),
            profiles: vec![profile.clone()],
        };

        let text = toml::to_string_pretty(&file).expect("profiles must encode");
        let decoded: ProfileFile = toml::from_str(&text).expect("profiles must decode");

        assert_eq!(decoded.profiles, vec![profile]);
    }

    #[test]
    fn no_tunnel_is_not_written_as_an_empty_section() {
        let file = ProfileFile {
            fonts: None,
            active: None,
            settings: None,
            projects: Vec::new(),
            profiles: vec![a_stored_profile()],
        };

        let text = toml::to_string_pretty(&file).expect("profiles must encode");

        assert!(!text.contains("ssh"), "{text}");
    }

    #[test]
    fn a_colour_survives_the_round_trip_through_toml() {
        // The colour is a scalar and the object list is a table, so a colour
        // declared after the lists encodes fine and then fails to decode.
        let profile = StoredProfile {
            id: "dev".into(),
            name: "Dev".into(),
            host: "127.0.0.1".into(),
            port: Some(5432),
            database: "dbdelve_dev".into(),
            user: "dbdelve".into(),
            sslmode: None,
            root_certificate: None,
            client_certificate: None,
            client_key: None,
            engine: Some("postgres".into()),
            speaks: None,
            connection: None,
            path: None,
            account: None,
            private_key: None,
            warehouse: None,
            role: None,
            srv: None,
            options: None,
            login_database: None,
            aws_profile: None,
            aws_region: None,
            schema: None,
            service: None,
            editor_font_size: None,
            statement_timeout: None,
            password_command: None,
            password_expires: None,
            next_query_id: Some(0),
            color: Some(ConnectionColor::Purple.slug().to_string()),
            mode: None,
            chat_files: false,
            file_grants: Vec::new(),
            agent_visible: false,
            confirmed: Vec::new(),
            open_query: None,
            ssm: None,
            proxy: None,
            kubernetes: None,
            cloud_sql: None,
            open_rows: Vec::new(),
            recent_files: Vec::new(),
            recent_added: Vec::new(),
            selected_rows: Vec::new(),
            include_databases: Vec::new(),
            include_schemas: Vec::new(),
            include_tables: Vec::new(),
            introspection_depth: None,
            startup_script: None,
            keep_alive_seconds: None,
            auto_reconnect: false,
            idle_timeout_minutes: None,
            time_zone: None,
            driver_properties: Vec::new(),
            ssh: None,
            open_queries: Vec::new(),
            open_boards: Vec::new(),
            open_objects: vec![StoredObject {
                database: None,
                schema: "public".into(),
                name: "accounts".into(),
                routine: false,
                structure: false,
                diagram: false,
                diagram_view: None,
                kind: RelationKind::Table,
                filter: String::new(),
                filter_engine: None,
                origin: None,
                filters: Vec::new(),
                active: true,
                bars: Vec::new(),
            }],
            folders: Vec::new(),
            pins: Vec::new(),
            folds: BTreeMap::new(),
        };
        let file = ProfileFile {
            fonts: None,
            active: None,
            settings: None,
            projects: Vec::new(),
            profiles: vec![profile.clone()],
        };

        let text = toml::to_string_pretty(&file).expect("profiles must encode");
        let decoded: ProfileFile = toml::from_str(&text).expect("profiles must decode");

        assert_eq!(decoded.profiles, vec![profile]);
    }

    #[test]
    fn every_colour_survives_its_slug() {
        for colour in ConnectionColor::ALL {
            assert_eq!(ConnectionColor::from_slug(colour.slug()), Some(colour));
        }
    }

    #[test]
    fn a_slug_dbdelve_cannot_read_is_no_colour() {
        assert_eq!(ConnectionColor::from_slug("chartreuse"), None);
        assert_eq!(ConnectionColor::from_slug(""), None);
    }

    #[test]
    fn a_sqlite_profile_survives_the_round_trip_through_toml() {
        // SQLite has no host, port, user or TLS -- a profile for it writes
        // those fields blank rather than omitting them, since `StoredProfile`
        // stays one shape for every engine.
        let profile = StoredProfile {
            id: "local".into(),
            name: "Local".into(),
            host: String::new(),
            port: None,
            database: String::new(),
            user: String::new(),
            sslmode: None,
            root_certificate: None,
            client_certificate: None,
            client_key: None,
            engine: Some("sqlite".into()),
            speaks: None,
            connection: None,
            path: Some("/Users/dev/dbdelve_dev.db".into()),
            account: None,
            private_key: None,
            warehouse: None,
            role: None,
            srv: None,
            options: None,
            login_database: None,
            aws_profile: None,
            aws_region: None,
            schema: None,
            service: None,
            editor_font_size: Some(14.0),
            statement_timeout: None,
            password_command: None,
            password_expires: None,
            next_query_id: Some(7),
            color: None,
            mode: None,
            chat_files: false,
            file_grants: Vec::new(),
            agent_visible: false,
            confirmed: Vec::new(),
            open_query: None,
            ssm: None,
            proxy: None,
            kubernetes: None,
            cloud_sql: None,
            open_rows: Vec::new(),
            recent_files: Vec::new(),
            recent_added: Vec::new(),
            selected_rows: Vec::new(),
            include_databases: Vec::new(),
            include_schemas: Vec::new(),
            include_tables: Vec::new(),
            introspection_depth: None,
            startup_script: None,
            keep_alive_seconds: None,
            auto_reconnect: false,
            idle_timeout_minutes: None,
            time_zone: None,
            driver_properties: Vec::new(),
            ssh: None,
            open_queries: Vec::new(),
            open_boards: Vec::new(),
            open_objects: vec![StoredObject {
                database: None,
                schema: "main".into(),
                name: "accounts".into(),
                routine: false,
                structure: false,
                diagram: false,
                diagram_view: None,
                kind: RelationKind::Table,
                filter: String::new(),
                filter_engine: None,
                origin: None,
                filters: Vec::new(),
                active: true,
                bars: Vec::new(),
            }],
            folders: Vec::new(),
            pins: Vec::new(),
            folds: BTreeMap::new(),
        };
        let file = ProfileFile {
            active: None,
            fonts: None,
            settings: None,
            projects: Vec::new(),
            profiles: vec![profile.clone()],
        };

        let text = toml::to_string_pretty(&file).expect("profiles must encode");
        let decoded: ProfileFile = toml::from_str(&text).expect("profiles must decode");

        assert_eq!(decoded.profiles, vec![profile]);
    }

    #[test]
    fn a_snowflake_profile_survives_the_round_trip_through_toml() {
        // The key is a path, so it is a profile field like any other and the
        // round trip is the whole of what persists for this engine.
        let profile = StoredProfile {
            id: "warehouse".into(),
            name: "Warehouse".into(),
            host: String::new(),
            port: None,
            database: "ANALYTICS".into(),
            user: "TIM".into(),
            sslmode: None,
            root_certificate: None,
            client_certificate: None,
            client_key: None,
            engine: Some("snowflake".into()),
            speaks: None,
            connection: None,
            path: None,
            account: Some("myorg-myaccount".into()),
            private_key: Some("/Users/dev/.ssh/snowflake.p8".into()),
            warehouse: Some("COMPUTE_WH".into()),
            role: None,
            srv: None,
            options: None,
            login_database: None,
            aws_profile: None,
            aws_region: None,
            schema: None,
            service: None,
            editor_font_size: None,
            statement_timeout: Some(60),
            password_command: None,
            password_expires: None,
            next_query_id: Some(1),
            color: None,
            mode: None,
            chat_files: false,
            file_grants: Vec::new(),
            agent_visible: false,
            confirmed: Vec::new(),
            open_query: None,
            ssm: None,
            proxy: None,
            kubernetes: None,
            cloud_sql: None,
            open_rows: Vec::new(),
            recent_files: Vec::new(),
            recent_added: Vec::new(),
            selected_rows: Vec::new(),
            include_databases: Vec::new(),
            include_schemas: Vec::new(),
            include_tables: Vec::new(),
            introspection_depth: None,
            startup_script: None,
            keep_alive_seconds: None,
            auto_reconnect: false,
            idle_timeout_minutes: None,
            time_zone: None,
            driver_properties: Vec::new(),
            ssh: None,
            open_queries: Vec::new(),
            open_boards: Vec::new(),
            open_objects: Vec::new(),
            folders: Vec::new(),
            pins: Vec::new(),
            folds: BTreeMap::new(),
        };
        let file = ProfileFile {
            active: None,
            fonts: None,
            settings: None,
            projects: Vec::new(),
            profiles: vec![profile.clone()],
        };

        let text = toml::to_string_pretty(&file).expect("profiles must encode");
        let decoded: ProfileFile = toml::from_str(&text).expect("profiles must decode");

        assert_eq!(decoded.profiles, vec![profile]);
    }

    #[test]
    fn an_object_written_before_the_kind_existed_loads_as_a_table() {
        // A relation's tab is opened from what is on disk now, so a profile
        // written before the kind was stored has to name a kind anyway.
        let ProfileList { profiles, .. } = decode_profiles(
            "\
[[profiles]]
id = \"dbdelve-dev\"
name = \"dbdelve_dev\"
host = \"127.0.0.1\"
database = \"dbdelve_dev\"
user = \"dbdelve\"

[[profiles.open_objects]]
schema = \"public\"
name = \"accounts\"
active = true
",
            &[],
        )
        .expect("a profile predating the object kind must load");

        let [profile] = &profiles[..] else {
            panic!("expected exactly one profile, got {}", profiles.len());
        };
        let [object] = &profile.open_objects[..] else {
            panic!("expected exactly one open object");
        };
        assert_eq!(object.kind, RelationKind::Table);
        assert!(!object.routine);
    }

    #[test]
    fn a_profile_written_before_engine_existed_still_loads() {
        // Every profile on disk before a second engine existed has no `engine`
        // key at all, and must load as Postgres -- which is what it was
        // connecting as -- rather than fail to decode.
        let ProfileList { profiles, .. } = decode_profiles(
            "\
[[profiles]]
id = \"dbdelve-dev\"
name = \"dbdelve_dev\"
host = \"127.0.0.1\"
port = 55432
database = \"dbdelve_dev\"
user = \"dbdelve\"
sslmode = \"prefer\"
open_objects = []
",
            &[],
        )
        .expect("a profile predating engine must load");

        let [profile] = &profiles[..] else {
            panic!("expected exactly one profile, got {}", profiles.len());
        };
        assert_eq!(profile.engine, None);
        assert_eq!(profile.path, None);
    }

    #[test]
    fn engine_and_path_precede_the_open_objects_table() {
        // TOML cannot emit a scalar after a table, so `engine` and `path` have
        // to sit before `open_objects` in the struct. This is the check that
        // would actually fail if someone reordered it.
        let profile = StoredProfile {
            id: "local".into(),
            name: "Local".into(),
            host: String::new(),
            port: None,
            database: String::new(),
            user: String::new(),
            sslmode: None,
            root_certificate: None,
            client_certificate: None,
            client_key: None,
            engine: Some("sqlite".into()),
            speaks: None,
            connection: None,
            path: Some("/tmp/dev.sqlite".into()),
            account: None,
            private_key: None,
            warehouse: None,
            role: None,
            srv: None,
            options: None,
            login_database: None,
            aws_profile: None,
            aws_region: None,
            schema: None,
            service: None,
            editor_font_size: None,
            statement_timeout: Some(30),
            password_command: None,
            password_expires: None,
            next_query_id: Some(7),
            color: None,
            mode: None,
            chat_files: false,
            file_grants: Vec::new(),
            agent_visible: false,
            confirmed: Vec::new(),
            open_query: None,
            ssm: None,
            proxy: None,
            kubernetes: None,
            cloud_sql: None,
            open_rows: Vec::new(),
            recent_files: Vec::new(),
            recent_added: Vec::new(),
            selected_rows: Vec::new(),
            include_databases: Vec::new(),
            include_schemas: Vec::new(),
            include_tables: Vec::new(),
            introspection_depth: None,
            startup_script: None,
            keep_alive_seconds: None,
            auto_reconnect: false,
            idle_timeout_minutes: None,
            time_zone: None,
            driver_properties: Vec::new(),
            ssh: None,
            open_queries: Vec::new(),
            open_boards: Vec::new(),
            open_objects: vec![StoredObject {
                database: None,
                schema: "main".into(),
                name: "accounts".into(),
                routine: false,
                structure: false,
                diagram: false,
                diagram_view: None,
                kind: RelationKind::Table,
                filter: String::new(),
                filter_engine: None,
                origin: None,
                filters: Vec::new(),
                active: true,
                bars: Vec::new(),
            }],
            folders: Vec::new(),
            pins: Vec::new(),
            folds: BTreeMap::new(),
        };
        let text = toml::to_string_pretty(&ProfileFile {
            active: None,
            fonts: None,
            settings: None,
            projects: Vec::new(),
            profiles: vec![profile],
        })
        .expect("profile must encode");

        let engine_at = text.find("engine = ").expect("engine must be written");
        let timeout_at = text
            .find("statement_timeout = ")
            .expect("statement_timeout must be written");
        let path_at = text.find("path = ").expect("path must be written");
        let open_objects_at = text
            .find("[[profiles.open_objects]]")
            .expect("open_objects must be written as a table");

        assert!(
            engine_at < open_objects_at,
            "engine after open_objects:\n{text}"
        );
        assert!(
            path_at < open_objects_at,
            "path after open_objects:\n{text}"
        );
        assert!(
            timeout_at < open_objects_at,
            "statement_timeout after open_objects:\n{text}"
        );
    }

    #[test]
    fn the_profile_file_round_trips_and_a_file_without_settings_reads_as_none() {
        // An empty `profiles` list is not a real test of table order: toml 0.9
        // hoists it to a scalar `profiles = []` above `[settings]` regardless
        // of field order, so a decode-only check against it proves nothing.
        // This encodes two real profiles alongside `fonts` and `settings` and
        // asserts the round trip, which is what would actually fail if a field
        // were moved to where TOML cannot place it.
        let file = ProfileFile {
            active: Some("dev".into()),
            fonts: Some(StoredFonts {
                chrome: Some("Inter".into()),
                editor: Some("Berkeley Mono".into()),
                grid: Some("Inter".into()),
            }),
            settings: Some(StoredSettings {
                theme: Some("Dark".into()),
                match_system_colors: Some(true),
                match_system_appearance: Some(true),
                light_theme: Some("GitHub Light".into()),
                dark_theme: Some("Dark".into()),
                chrome_font_size: Some(14.0),
                editor_font_size: Some(18.0),
                grid_font_size: Some(12.0),
                preview_rows: Some(500),
                opacity: Some(0.8),
                check_for_updates: Some(false),
                driver_setup_dismissed: Some(true),
                color_titlebar: Some(false),
                client_sort: Some(true),
                qualify_completions: Some(true),
                alias_completions: Some(true),
                run_unreadable: Some(true),
                verbose_logging: Some(true),
                welcomed: Some(true),
                view_mode: Some("complex".into()),
                listing_scope: Some("current".into()),
                sidebar_density: Some("compact".into()),
                sidebar_show_host: Some(false),
                sidebar_show_sizes: Some(false),
                sidebar_show_counts: Some(false),
                auto_load_data: Some(false),
                use_animations: Some(false),
                grid_show_types: Some(false),
                queries_move_dismissed: Some(true),
                edit_mode: Some("row".into()),
                map_tiles: Some("allowed".into()),
                files_order: Some("added".into()),
                ai_features: Some(true),
                agent_access: Some(true),
                language: Some("zh-CN".into()),
                custom_keybindings: Some(HashMap::from([(
                    "apply_edits".to_string(),
                    "cmd-shift-s".to_string(),
                )])),
                theme_opacity: Some(HashMap::from([("Dark".to_string(), 0.6)])),
                csv_export: Some(StoredCsvExport {
                    delimiter: Some(";".into()),
                    header: Some(false),
                    null: Some("\\N".into()),
                    quote: Some("all".into()),
                    line_end: Some("crlf".into()),
                    unread: false,
                }),
                agent_policy: Some(BTreeMap::from([(
                    "list_tables".to_string(),
                    "deny".to_string(),
                )])),
            }),
            projects: vec![
                StoredProject {
                    name: "Billing".into(),
                    connections: vec!["dev".into(), "local".into()],
                    view_mode: None,
                    listing_scope: None,
                },
                StoredProject {
                    name: "Empty".into(),
                    connections: Vec::new(),
                    view_mode: None,
                    listing_scope: None,
                },
            ],
            profiles: vec![
                StoredProfile {
                    id: "dev".into(),
                    name: "Dev".into(),
                    host: "localhost".into(),
                    port: Some(5432),
                    database: "dev".into(),
                    user: "dbdelve".into(),
                    sslmode: Some("prefer".into()),
                    root_certificate: None,
                    client_certificate: None,
                    client_key: None,
                    engine: Some("postgres".into()),
                    speaks: None,
                    connection: None,
                    path: None,
                    account: None,
                    private_key: None,
                    warehouse: None,
                    role: None,
                    srv: None,
                    options: None,
                    login_database: None,
                    aws_profile: None,
                    aws_region: None,
                    schema: None,
                    service: None,
                    editor_font_size: None,
                    statement_timeout: Some(30),
                    password_command: None,
                    password_expires: None,
                    next_query_id: Some(2),
                    color: None,
                    mode: None,
                    chat_files: false,
                    file_grants: Vec::new(),
                    agent_visible: false,
                    confirmed: Vec::new(),
                    open_query: None,
                    ssm: None,
                    proxy: None,
                    kubernetes: None,
                    cloud_sql: None,
                    open_rows: Vec::new(),
                    recent_files: Vec::new(),
                    recent_added: Vec::new(),
                    selected_rows: Vec::new(),
                    include_databases: Vec::new(),
                    include_schemas: Vec::new(),
                    include_tables: Vec::new(),
                    introspection_depth: None,
                    startup_script: None,
                    keep_alive_seconds: None,
                    auto_reconnect: false,
                    idle_timeout_minutes: None,
                    time_zone: None,
                    driver_properties: Vec::new(),
                    ssh: None,
                    open_queries: Vec::new(),
                    open_boards: Vec::new(),
                    open_objects: Vec::new(),
                    folders: Vec::new(),
                    pins: Vec::new(),
                    folds: BTreeMap::new(),
                },
                StoredProfile {
                    id: "local".into(),
                    name: "Local".into(),
                    host: String::new(),
                    port: None,
                    database: String::new(),
                    user: String::new(),
                    sslmode: None,
                    root_certificate: None,
                    client_certificate: None,
                    client_key: None,
                    engine: Some("sqlite".into()),
                    speaks: None,
                    connection: None,
                    path: Some("/tmp/dev.sqlite".into()),
                    account: None,
                    private_key: None,
                    warehouse: None,
                    role: None,
                    srv: None,
                    options: None,
                    login_database: None,
                    aws_profile: None,
                    aws_region: None,
                    schema: None,
                    service: None,
                    editor_font_size: None,
                    statement_timeout: None,
                    password_command: None,
                    password_expires: None,
                    next_query_id: None,
                    color: None,
                    mode: None,
                    chat_files: false,
                    file_grants: Vec::new(),
                    agent_visible: false,
                    confirmed: Vec::new(),
                    open_query: None,
                    ssm: None,
                    proxy: None,
                    kubernetes: None,
                    cloud_sql: None,
                    open_rows: Vec::new(),
                    recent_files: Vec::new(),
                    recent_added: Vec::new(),
                    selected_rows: Vec::new(),
                    include_databases: Vec::new(),
                    include_schemas: Vec::new(),
                    include_tables: Vec::new(),
                    introspection_depth: None,
                    startup_script: None,
                    keep_alive_seconds: None,
                    auto_reconnect: false,
                    idle_timeout_minutes: None,
                    time_zone: None,
                    driver_properties: Vec::new(),
                    ssh: None,
                    open_queries: Vec::new(),
                    open_boards: Vec::new(),
                    open_objects: Vec::new(),
                    folders: Vec::new(),
                    pins: Vec::new(),
                    folds: BTreeMap::new(),
                },
            ],
        };

        let text = toml::to_string_pretty(&file).expect("profile file must encode");
        let decoded: ProfileFile = toml::from_str(&text).expect("profile file must decode");
        assert_eq!(
            decoded, file,
            "round trip did not preserve the file:\n{text}"
        );

        // A file written before `settings` existed has no `[settings]` table
        // at all, and that is what is on disk for everyone running dbdelve
        // today -- it has to keep reading as `None`, not as the defaults.
        let missing = decode_profiles("active = \"dev\"\n", &[])
            .expect("a file predating settings must load")
            .settings;
        assert_eq!(missing, None);
    }

    #[test]
    fn the_view_mode_round_trips_and_an_old_file_reads_as_simple() {
        let complex =
            decode_profiles("[settings]\nview_mode = \"complex\"\n", &[]).expect("the file loads");
        assert_eq!(
            complex
                .settings
                .as_ref()
                .and_then(|s| s.view_mode.as_deref()),
            Some("complex")
        );
        let text = encode_profiles(&complex).expect("the file encodes");
        assert!(text.contains("view_mode = \"complex\""), "{text}");

        let old = decode_profiles("[settings]\ncheck_for_updates = false\n", &[])
            .expect("the file loads");
        assert_eq!(old.settings.expect("settings").view_mode, None);
    }

    #[test]
    fn a_projects_view_mode_round_trips_and_an_old_file_reads_with_none() {
        let file = "[[projects]]\nname = \"Zoo\"\nconnections = [\"b\"]\nview_mode = \"complex\"\n\n\
                    [[projects]]\nname = \"Plain\"\nconnections = []\n";
        let list = decode_profiles(file, &[]).expect("the file loads");
        assert_eq!(list.projects[0].view_mode.as_deref(), Some("complex"));
        assert_eq!(list.projects[1].view_mode, None);

        let text = encode_profiles(&list).expect("the file encodes");
        assert_eq!(text.matches("view_mode").count(), 1, "{text}");
        let again = decode_profiles(&text, &[]).expect("the file loads again");
        assert_eq!(again.projects, list.projects);

        // A file written before the key resaves without it.
        let old = decode_profiles("[[projects]]\nname = \"Old\"\nconnections = []\n", &[])
            .expect("the file loads");
        assert_eq!(old.projects[0].view_mode, None);
        assert!(
            !encode_profiles(&old)
                .expect("it encodes")
                .contains("view_mode")
        );
    }

    #[test]
    fn the_listing_scope_round_trips_and_an_old_file_reads_with_none() {
        let file = "[settings]\nlisting_scope = \"current\"\n\n\
                    [[projects]]\nname = \"Zoo\"\nconnections = []\nlisting_scope = \"all\"\n\n\
                    [[projects]]\nname = \"Plain\"\nconnections = []\n";
        let list = decode_profiles(file, &[]).expect("the file loads");
        let settings = list.settings.as_ref().expect("settings");
        assert_eq!(settings.listing_scope.as_deref(), Some("current"));
        assert_eq!(list.projects[0].listing_scope.as_deref(), Some("all"));
        assert_eq!(list.projects[1].listing_scope, None);

        let text = encode_profiles(&list).expect("the file encodes");
        assert_eq!(text.matches("listing_scope").count(), 2, "{text}");
        let again = decode_profiles(&text, &[]).expect("the file loads again");
        assert_eq!(again, list);

        let old = decode_profiles(
            "[settings]\ncheck_for_updates = false\n\n[[projects]]\nname = \"Old\"\nconnections = []\n",
            &[],
        )
        .expect("the file loads");
        assert_eq!(old.settings.as_ref().expect("settings").listing_scope, None);
        assert_eq!(old.projects[0].listing_scope, None);
        assert!(
            !encode_profiles(&old)
                .expect("it encodes")
                .contains("listing_scope")
        );
    }

    #[test]
    fn the_grid_type_labels_setting_round_trips_and_an_old_file_reads_none() {
        let list =
            decode_profiles("[settings]\ngrid_show_types = false\n", &[]).expect("the file loads");
        let settings = list.settings.as_ref().expect("settings");
        assert_eq!(settings.grid_show_types, Some(false));
        let text = encode_profiles(&list).expect("the file encodes");
        assert_eq!(decode_profiles(&text, &[]).expect("it loads again"), list);

        let old = decode_profiles("[settings]\ncheck_for_updates = false\n", &[])
            .expect("the file loads");
        assert_eq!(
            old.settings.as_ref().expect("settings").grid_show_types,
            None
        );
        assert!(
            !encode_profiles(&old)
                .expect("it encodes")
                .contains("grid_show_types")
        );
    }

    #[test]
    fn the_sidebar_display_settings_round_trip_and_an_old_file_reads_the_defaults() {
        let file = "[settings]\nsidebar_density = \"compact\"\nsidebar_show_host = false\n\
                    sidebar_show_sizes = false\nsidebar_show_counts = false\nsidebar_animation = false\n";
        let list = decode_profiles(file, &[]).expect("the file loads");
        let settings = list.settings.as_ref().expect("settings");
        assert_eq!(settings.sidebar_density.as_deref(), Some("compact"));
        assert_eq!(settings.sidebar_show_host, Some(false));
        assert_eq!(settings.sidebar_show_sizes, Some(false));
        assert_eq!(settings.sidebar_show_counts, Some(false));
        assert_eq!(settings.use_animations, Some(false));
        let text = encode_profiles(&list).expect("the file encodes");
        assert!(text.contains("use_animations = false"));
        assert_eq!(text.matches("sidebar_").count(), 4, "{text}");
        assert_eq!(decode_profiles(&text, &[]).expect("it loads again"), list);

        let old = decode_profiles("[settings]\ncheck_for_updates = false\n", &[])
            .expect("the file loads");
        let settings = old.settings.as_ref().expect("settings");
        assert_eq!(
            (
                &settings.sidebar_density,
                settings.sidebar_show_host,
                settings.sidebar_show_sizes,
                settings.sidebar_show_counts,
                settings.use_animations
            ),
            (&None, None, None, None, None)
        );
        assert!(
            !encode_profiles(&old)
                .expect("it encodes")
                .contains("sidebar_")
        );
    }

    #[test]
    fn agent_access_is_off_unless_saved_on() {
        let read = |text: &str| {
            decode_profiles(text, &[])
                .expect("the file decodes")
                .settings
                .and_then(|settings| settings.agent_access)
        };
        assert_eq!(read(""), None);
        assert_eq!(read("[settings]\ncheck_for_updates = false\n"), None);
        assert_eq!(read("[settings]\nagent_access = true\n"), Some(true));
        assert_eq!(read("[settings]\nagent_access = false\n"), Some(false));

        // Written ahead of the tables whichever way it is set, or TOML would
        // refuse the file.
        for choice in [Some(true), Some(false)] {
            let file = ProfileFile {
                settings: Some(StoredSettings {
                    agent_access: choice,
                    custom_keybindings: Some(HashMap::from([(
                        "apply_edits".to_string(),
                        "cmd-shift-s".to_string(),
                    )])),
                    ..StoredSettings::default()
                }),
                ..ProfileFile::default()
            };
            let text = toml::to_string_pretty(&file).expect("the file encodes");
            let decoded: ProfileFile = toml::from_str(&text).expect("the file decodes");
            assert_eq!(decoded, file, "{text}");
        }
    }

    #[test]
    fn ai_features_and_agent_policy_round_trip_and_default_off() {
        let decode = |text: &str| {
            decode_profiles(text, &[])
                .expect("the file decodes")
                .settings
                .unwrap_or_default()
        };
        // Absent and `agent_access = true` alone both leave `ai_features` off.
        assert_eq!(decode("").ai_features, None);
        assert_eq!(
            decode("[settings]\nagent_access = true\n").ai_features,
            None
        );
        assert_eq!(
            decode("[settings]\nai_features = true\n").ai_features,
            Some(true)
        );

        let file = ProfileFile {
            settings: Some(StoredSettings {
                ai_features: Some(true),
                agent_access: Some(true),
                custom_keybindings: Some(HashMap::from([(
                    "apply_edits".to_string(),
                    "cmd-shift-s".to_string(),
                )])),
                agent_policy: Some(BTreeMap::from([
                    ("list_tables".to_string(), "deny".to_string()),
                    ("execute_sql_writes".to_string(), "auto".to_string()),
                ])),
                ..StoredSettings::default()
            }),
            ..ProfileFile::default()
        };
        let text = toml::to_string_pretty(&file).expect("the file encodes");
        let decoded: ProfileFile = toml::from_str(&text).expect("the file decodes");
        assert_eq!(decoded, file, "{text}");
    }

    #[test]
    fn an_unparsable_profile_file_is_an_error_rather_than_an_empty_list() {
        // The empty list is what the next save writes back, so a parse error
        // that reads as "no profiles" is a parse error that deletes them.
        assert!(decode_profiles("host = ", &[]).is_err());
        assert_eq!(
            decode_profiles("", &[]),
            Ok(ProfileList {
                profiles: Vec::new(),
                active: None,
                fonts: None,
                settings: None,
                projects: Vec::new(),
                unavailable: Vec::new(),
            })
        );
    }

    #[test]
    fn profile_ids_are_safe_and_stable() {
        assert_eq!(profile_id("Prod (EU West)", &[]), "prod-eu-west");
        assert_eq!(profile_id("///", &[]), "profile");
        assert_eq!(profile_id("Prod", &ids(&["prod", "prod-2"])), "prod-3");
    }

    #[test]
    fn unsafe_query_names_are_rejected() {
        for name in [
            "",
            "   ",
            ".",
            "..",
            ".scratch",
            "../secrets",
            "a/b",
            "a\\b",
            "a\0b",
        ] {
            assert!(validate_query_name(name).is_err(), "{name:?}");
        }
    }

    /// Inside `with_home` for its lock rather than for its directory:
    /// `DBDELVE_VARIANT` is process-wide too, and every other test here reads
    /// it through `dbdelve_directory`.
    #[test]
    fn no_variant_is_named_like_another_variants_secret_service() {
        for variant in [
            "dbdelve",
            "dbdelve-dev",
            "dbdelve-x.ssh-passphrase",
            "dbdelve-x.ssh-password",
            "dbdelve-x.proxy-password",
        ] {
            for service in [
                passphrase_service(variant),
                ssh_password_service(variant),
                proxy_password_service(variant),
            ] {
                assert_ne!(service, variant);
                let suffix = service.strip_prefix("dbdelve-").unwrap_or(&service);
                assert!(unsafe_component(suffix).is_some(), "{service}");
            }
        }
        let services = [
            passphrase_service("dbdelve"),
            ssh_password_service("dbdelve"),
            proxy_password_service("dbdelve"),
        ];
        for (at, service) in services.iter().enumerate() {
            assert!(!services[at + 1..].contains(service), "{service}");
        }
    }

    #[test]
    fn the_variant_moves_the_directory_and_the_keychain_together() {
        with_home(|| {
            // SAFETY: as in `with_home` -- the lock it holds for the length of
            // this body is what makes the writes single-threaded.
            let variant = |value: Option<&str>| unsafe {
                match value {
                    Some(value) => std::env::set_var("DBDELVE_VARIANT", value),
                    None => std::env::remove_var("DBDELVE_VARIANT"),
                }
            };

            let slug = Channel::current().slug();
            for unset in [None, Some("")] {
                variant(unset);
                assert_eq!(variant_name().unwrap(), slug);
                let directory = dbdelve_directory().unwrap();
                assert!(directory.ends_with(data_path(slug)));
            }

            let dev = format!("{slug}-dev");
            variant(Some("dev"));
            assert_eq!(variant_name().unwrap(), dev);
            let directory = dbdelve_directory().unwrap();
            assert!(directory.ends_with(data_path(&dev)));

            // No NUL case: `set_var` panics on one before the code under test
            // ever sees it.
            for rejected in ["../release", "a/b", "a\\b", ".dev", "   "] {
                variant(Some(rejected));
                assert!(variant_name().is_err(), "{rejected:?}");
                assert!(dbdelve_directory().is_err(), "{rejected:?}");
            }

            variant(None);
        });
    }

    #[test]
    fn each_channel_has_its_own_variants() {
        assert_eq!(variant_of(Channel::Stable, None).unwrap(), "dbdelve");
        assert_eq!(
            variant_of(Channel::Stable, Some("dev")).unwrap(),
            "dbdelve-dev"
        );
        for unset in [None, Some("")] {
            assert_eq!(
                variant_of(Channel::Nightly, unset).unwrap(),
                "dbdelve-nightly"
            );
        }
        assert_eq!(
            variant_of(Channel::Nightly, Some("dev")).unwrap(),
            "dbdelve-nightly-dev"
        );
        for rejected in ["../release", "a/b", ".dev", "   "] {
            assert!(
                variant_of(Channel::Nightly, Some(rejected)).is_err(),
                "{rejected:?}"
            );
        }
    }

    #[test]
    fn stable_cannot_take_a_variant_that_is_nightlys_own() {
        for reserved in ["nightly", "nightly-dev", "Nightly", "NIGHTLY-x"] {
            assert!(
                variant_of(Channel::Stable, Some(reserved)).is_err(),
                "{reserved:?}"
            );
        }
        for kept in ["nightlyish", "dev-nightly", "night"] {
            assert_eq!(
                variant_of(Channel::Stable, Some(kept)).unwrap(),
                format!("dbdelve-{kept}")
            );
        }
        assert_eq!(
            variant_of(Channel::Nightly, Some("nightly")).unwrap(),
            "dbdelve-nightly-nightly"
        );
    }

    #[test]
    fn only_the_unsuffixed_variant_is_the_shipped_build() {
        with_home(|| {
            // SAFETY: as in `the_variant_moves_the_directory_and_the_keychain_together`.
            let variant = |value: Option<&str>| unsafe {
                match value {
                    Some(value) => std::env::set_var("DBDELVE_VARIANT", value),
                    None => std::env::remove_var("DBDELVE_VARIANT"),
                }
            };
            for (value, shipped) in [
                (None, true),
                (Some(""), true),
                (Some("dev"), false),
                (Some("../release"), false),
            ] {
                variant(value);
                assert_eq!(is_shipped_build(), shipped, "{value:?}");
            }
            variant(None);
        });
    }

    #[test]
    fn a_history_file_reads_back_newest_first_and_each_statement_once() {
        // The multi-line statement is the point of the encoding: a raw-SQL file
        // has no separator between two statements that is not also SQL.
        let text = format!(
            "{}\n{}\n{}\n",
            serde_json::to_string("SELECT 1").unwrap(),
            serde_json::to_string("SELECT\n  *\nFROM accounts; -- all").unwrap(),
            serde_json::to_string("SELECT 1").unwrap(),
        );

        assert_eq!(
            statements(&decode_history(&text)),
            ["SELECT 1", "SELECT\n  *\nFROM accounts; -- all"]
        );
    }

    fn statements(entries: &[HistoryEntry]) -> Vec<&str> {
        entries.iter().map(|entry| entry.sql.as_str()).collect()
    }

    fn ran(sql: &str, at: u64) -> HistoryEntry {
        HistoryEntry {
            sql: sql.into(),
            at: Some(at),
            ..HistoryEntry::default()
        }
    }

    #[test]
    fn a_history_written_before_runs_were_timed_reads_beside_one_written_after() {
        let finished = HistoryEntry {
            ms: Some(18),
            rows: Some(42),
            ..ran("SELECT 2", 1_000)
        };
        let text = format!(
            "{}\n{}\n",
            serde_json::to_string("SELECT 1").unwrap(),
            serde_json::to_string(&finished).unwrap(),
        );

        let entries = decode_history(&text);
        assert_eq!(entries[0], finished);
        assert_eq!(
            entries[1],
            HistoryEntry {
                sql: "SELECT 1".into(),
                ..HistoryEntry::default()
            }
        );
    }

    #[test]
    fn a_runs_outcome_supersedes_its_start_and_an_unanswered_run_keeps_its_start() {
        let failed = HistoryEntry {
            ms: Some(5),
            error: Some("no such table: t".into()),
            ..ran("SELECT * FROM t", 2_000)
        };
        let text = [
            ran("SELECT * FROM t", 2_000),
            ran("SELECT 1", 3_000),
            failed.clone(),
        ]
        .iter()
        .map(|entry| serde_json::to_string(entry).unwrap() + "\n")
        .collect::<String>();

        assert_eq!(decode_history(&text), [failed, ran("SELECT 1", 3_000)]);
    }

    #[test]
    fn an_earlier_run_that_lands_last_never_stands_in_for_the_later_one() {
        let done = |at| HistoryEntry {
            ms: Some(at),
            ..ran("SELECT 1", at)
        };
        let text = [
            ran("SELECT 1", 1_000),
            ran("SELECT 1", 2_000),
            done(2_000),
            ran("SELECT 2", 3_000),
            done(1_000),
            HistoryEntry {
                sql: "SELECT 1".into(),
                ..HistoryEntry::default()
            },
        ]
        .iter()
        .map(|entry| serde_json::to_string(entry).unwrap() + "\n")
        .collect::<String>();

        assert_eq!(decode_history(&text), [ran("SELECT 2", 3_000), done(2_000)]);
    }

    #[test]
    fn a_cancelled_run_keeps_no_error_and_a_long_one_is_cut() {
        let error = DbError {
            message: "x".repeat(HISTORY_ERROR_CHARS * 2),
            position: None,
        };
        let start = ran("SELECT 1", 0);
        let failed = start.failed(&error, std::time::Duration::from_millis(7), false);
        assert_eq!(failed.error.unwrap().len(), HISTORY_ERROR_CHARS);
        assert_eq!(failed.ms, Some(7));

        let cancelled = start.failed(&error, std::time::Duration::ZERO, true);
        assert!(cancelled.cancelled && cancelled.error.is_none());
    }

    #[test]
    fn a_half_written_line_does_not_take_the_history_with_it() {
        let text = format!("{}\n\"SELECT 2", serde_json::to_string("SELECT 1").unwrap());

        assert_eq!(statements(&decode_history(&text)), ["SELECT 1"]);
    }

    #[test]
    fn a_long_lived_history_stops_growing_at_the_slack() {
        with_home(|| {
            // One past the slack, so the last append is the one that has to
            // trip the compaction.
            let runs = HISTORY_SLACK + 1;
            // Every run timed, so the rewrite has something to keep.
            for n in 0..runs {
                let entry = HistoryEntry {
                    ms: Some(n as u64),
                    ..ran(&format!("SELECT {n}"), n as u64)
                };
                append_history("dev", &entry).unwrap();
            }

            let path = query_directory("dev").unwrap().join(HISTORY_FILE);
            let text = fs::read_to_string(&path).unwrap();
            assert_eq!(text.lines().count(), HISTORY_DEPTH);

            // Trimmed off the front, so what the user can still reach is the
            // newest HISTORY_DEPTH runs and not some older window of them.
            let read_back = history("dev");
            assert_eq!(read_back.len(), HISTORY_DEPTH);
            let newest = (runs - 1) as u64;
            assert_eq!(
                read_back[0],
                HistoryEntry {
                    ms: Some(newest),
                    ..ran(&format!("SELECT {newest}"), newest)
                }
            );
            assert_eq!(
                read_back[HISTORY_DEPTH - 1].sql,
                format!("SELECT {}", runs - HISTORY_DEPTH)
            );

            // The rewrite goes through `write_file`, so the mode the appends
            // set has to survive it. Windows has no mode bits to check.
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let mode = fs::metadata(&path).unwrap().permissions().mode();
                assert_eq!(mode & 0o777, 0o600);
            }
        });
    }

    #[cfg(unix)]
    #[test]
    fn a_written_config_file_is_readable_only_by_its_owner() {
        use std::os::unix::fs::PermissionsExt;

        // Profiles, saved queries and the scratch buffer all hold connection
        // settings and go through this one function, so this is the one place
        // that has to prove the permission rather than every caller.
        let path = std::env::temp_dir().join("dbdelve-store-permissions-test.toml");
        let _ = fs::remove_file(&path);

        write_file(&path, "host = \"example\"").expect("file must write");

        let mode = fs::metadata(&path)
            .expect("file must exist")
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o600);
    }

    #[test]
    fn a_private_key_is_rewritten_in_place_with_a_final_newline() {
        let directory = std::env::temp_dir().join(format!(
            "dbdelve-store-key-test-{}/ssh-keys",
            std::process::id()
        ));
        let path = directory.join("tableplus-a");
        let first = write_private_key(&path, b"first");
        let second = write_private_key(&path, b"second\n");
        let written = fs::read(&path);
        let entries = fs::read_dir(&directory).map(|entries| entries.count());
        #[cfg(unix)]
        let modes = {
            use std::os::unix::fs::PermissionsExt;
            let mode =
                |path: &Path| fs::metadata(path).map(|meta| meta.permissions().mode() & 0o777);
            (mode(&directory), mode(&path))
        };
        let _ = fs::remove_dir_all(directory.parent().unwrap());

        assert!(first.is_ok() && second.is_ok());
        assert!(
            written.is_ok_and(|bytes| bytes == b"second\n"),
            "not rewritten"
        );
        assert_eq!(entries.ok(), Some(1));
        #[cfg(unix)]
        assert_eq!((modes.0.ok(), modes.1.ok()), (Some(0o700), Some(0o600)));

        let path = std::env::temp_dir().join(format!(
            "dbdelve-store-newline-test-{}/key",
            std::process::id()
        ));
        let written = write_private_key(&path, b"key").and_then(|()| fs::read(&path));
        let _ = fs::remove_dir_all(path.parent().unwrap());
        assert!(
            written.is_ok_and(|bytes| bytes == b"key\n"),
            "no newline added"
        );
    }

    #[test]
    fn each_tab_keeps_its_own_scratch_buffer() {
        with_home(|| {
            write_scratch("dev", 0, "SELECT 1").expect("tab 0 must write");
            write_scratch("dev", 7, "SELECT 7").expect("tab 7 must write");

            assert_eq!(read_scratch("dev", 0), Ok(Some("SELECT 1".to_string())));
            assert_eq!(read_scratch("dev", 7), Ok(Some("SELECT 7".to_string())));
            assert_eq!(read_scratch("dev", 3), Ok(None));
        });
    }

    #[test]
    fn tab_zero_reads_the_buffer_an_older_build_left_behind() {
        // The single `.scratch.sql` is every profile on disk today. Read as tab
        // 0's buffer until a write moves it, and preferred against only when
        // the new name exists -- otherwise a person's unsaved work is an empty
        // editor after an upgrade.
        with_home(|| {
            let legacy = query_directory("dev")
                .expect("the id must be safe")
                .join(LEGACY_SCRATCH_FILE);
            write_file(&legacy, "SELECT legacy").expect("the legacy file must write");

            assert_eq!(
                read_scratch("dev", 0),
                Ok(Some("SELECT legacy".to_string()))
            );
            // Only tab 0 inherits it.
            assert_eq!(read_scratch("dev", 1), Ok(None));

            write_scratch("dev", 0, "SELECT new").expect("tab 0 must write");

            assert_eq!(read_scratch("dev", 0), Ok(Some("SELECT new".to_string())));
            assert!(legacy.exists(), "the legacy file must be left alone");
        });
    }

    #[test]
    fn the_saved_queries_are_every_query_file_and_no_scratch_buffer() {
        // The sidebar lists this whether or not a tab is open, so a scratch
        // file beside the queries must never read as one of them.
        with_home(|| {
            write_query("dev", "signups", "SELECT 2").expect("a query must write");
            write_query("dev", "daily", "SELECT 1").expect("a query must write");
            write_scratch("dev", 3, "SELECT 3").expect("tab 3 must write");

            assert_eq!(saved_queries("dev"), ["daily", "signups"]);

            delete_query("dev", "daily").expect("a query must delete");
            assert_eq!(saved_queries("dev"), ["signups"]);
            assert_eq!(read_scratch("dev", 3), Ok(Some("SELECT 3".to_string())));
        });
    }

    /// Make `name`'s file unwritable and undeletable as a file, by putting
    /// a directory where it would go.
    fn block(profile_id: &str, file: &str) {
        let path = query_directory(profile_id)
            .expect("the id must be safe")
            .join(file);
        fs::create_dir_all(path.join("held")).expect("the blocker must be creatable");
    }

    #[test]
    fn deleting_a_query_already_removed_outside_the_app_succeeds() {
        with_home(|| {
            write_query("dev", "daily", "SELECT 1").expect("a query must write");
            fs::remove_file(query_path("dev", "daily").unwrap()).unwrap();
            assert_eq!(delete_query("dev", "daily"), Ok(()));
            assert_eq!(saved_queries("dev"), Vec::<String>::new());
        });
    }

    #[test]
    fn deleting_an_undeletable_query_reports_the_failure() {
        with_home(|| {
            block("dev", "daily.sql");
            assert!(delete_query("dev", "daily").is_err());
            assert_eq!(saved_queries("dev"), ["daily"]);
        });
    }

    #[cfg(unix)]
    #[test]
    fn renaming_a_query_moves_its_file_as_it_is() {
        use std::os::unix::fs::PermissionsExt;

        with_home(|| {
            let directory = query_directory("dev").unwrap();
            fs::create_dir_all(&directory).unwrap();
            let daily = directory.join("daily.sql");
            fs::write(&daily, "SELECT 1 -- edited elsewhere").unwrap();
            fs::set_permissions(&daily, fs::Permissions::from_mode(0o644)).unwrap();

            assert_eq!(rename_saved_query("dev", "daily", "nightly"), Ok(()));
            let nightly = directory.join("nightly.sql");
            assert_eq!(
                fs::read_to_string(&nightly).unwrap(),
                "SELECT 1 -- edited elsewhere"
            );
            assert_eq!(
                fs::metadata(&nightly).unwrap().permissions().mode() & 0o777,
                0o644
            );

            write_query("dev", "weekly", "SELECT 2").unwrap();
            assert!(rename_saved_query("dev", "nightly", "weekly").is_err());
            assert_eq!(
                read_query("dev", "weekly"),
                Ok(Some("SELECT 2".to_string()))
            );
            assert_eq!(
                rename_saved_query("dev", "gone", "other"),
                Err("gone no longer exists.".to_string())
            );
        });
    }

    #[test]
    fn a_rename_that_only_changes_case_keeps_the_text() {
        // On a case-insensitive filesystem the two names are one file: a
        // write under the new name and a delete of the old one deletes both.
        with_home(|| {
            write_query("dev", "daily", "SELECT 1").expect("a query must write");

            assert_eq!(rename_saved_query("dev", "daily", "Daily"), Ok(()));

            assert_eq!(saved_queries("dev"), ["Daily"]);
            assert_eq!(read_query("dev", "Daily"), Ok(Some("SELECT 1".to_string())));
        });
    }

    #[cfg(unix)]
    #[test]
    fn renaming_never_overwrites_a_query_hidden_by_directory_permissions() {
        use std::os::unix::fs::PermissionsExt;

        with_home(|| {
            write_query("dev", "daily", "SELECT 1").unwrap();
            write_query("dev", "other", "SELECT 2").unwrap();
            let directory = query_directory("dev").unwrap();
            fs::set_permissions(&directory, fs::Permissions::from_mode(0o300)).unwrap();
            let hidden = fs::read_dir(&directory).is_err();
            let renamed = rename_saved_query("dev", "other", "daily");
            fs::set_permissions(&directory, fs::Permissions::from_mode(0o700)).unwrap();

            assert!(renamed.is_err());
            assert_eq!(read_query("dev", "daily"), Ok(Some("SELECT 1".into())));
            if hidden {
                assert_eq!(read_query("dev", "other"), Ok(Some("SELECT 2".into())));
            }
        });
    }

    #[test]
    fn a_failed_stream_keeps_the_previous_file() {
        with_home(|| {
            let path = query_path("dev", "daily").unwrap();
            write_file(&path, "SELECT 1").unwrap();
            let result = write_file_with(
                &path,
                |file| {
                    file.write_all(b"partial")?;
                    Err(io::Error::other("out of space"))
                },
                |from, to| fs::rename(from, to),
            );
            assert!(result.is_err());
            assert_eq!(fs::read_to_string(&path).unwrap(), "SELECT 1");
            assert_eq!(fs::read_dir(path.parent().unwrap()).unwrap().count(), 1);
        });
    }

    #[test]
    fn racing_new_query_writes_install_only_one_complete_buffer() {
        with_home(|| {
            let path = query_path("dev", "daily").unwrap();
            let ready = std::sync::Barrier::new(2);
            let results = std::thread::scope(|scope| {
                let writers: Vec<_> = ["SELECT 1", "SELECT 2"]
                    .into_iter()
                    .map(|sql| {
                        let path = &path;
                        let ready = &ready;
                        scope.spawn(move || {
                            let result = write_file_with(
                                path,
                                |file| file.write_all(sql.as_bytes()),
                                |from, to| {
                                    ready.wait();
                                    rename_no_replace(from, to)
                                },
                            );
                            (sql, result)
                        })
                    })
                    .collect();
                writers
                    .into_iter()
                    .map(|writer| writer.join().unwrap())
                    .collect::<Vec<_>>()
            });
            let winners: Vec<_> = results
                .iter()
                .filter(|(_, result)| result.is_ok())
                .collect();
            assert_eq!(winners.len(), 1);
            assert_eq!(fs::read_to_string(&path).unwrap(), winners[0].0);
            assert_eq!(fs::read_dir(path.parent().unwrap()).unwrap().count(), 1);
        });
    }

    #[test]
    fn a_name_another_query_has_in_another_case_is_refused() {
        with_home(|| {
            write_query("dev", "daily", "SELECT 1").expect("a query must write");
            write_query("dev", "weekly", "SELECT 7").expect("a query must write");

            assert!(rename_saved_query("dev", "daily", "WEEKLY").is_err());

            assert_eq!(
                read_query("dev", "weekly"),
                Ok(Some("SELECT 7".to_string()))
            );
            assert_eq!(read_query("dev", "daily"), Ok(Some("SELECT 1".to_string())));
        });
    }

    #[test]
    fn deleting_one_tabs_scratch_leaves_the_others() {
        with_home(|| {
            write_scratch("dev", 0, "SELECT 0").expect("tab 0 must write");
            write_scratch("dev", 1, "SELECT 1").expect("tab 1 must write");

            assert_eq!(delete_scratch("dev", 1), Ok(()));

            assert_eq!(read_scratch("dev", 0), Ok(Some("SELECT 0".to_string())));
            assert_eq!(read_scratch("dev", 1), Ok(None));
        });
    }

    #[test]
    fn deleting_a_scratch_that_was_never_written_is_not_a_failure() {
        // Closing a buffer nobody typed into deletes nothing, and that is the
        // ordinary case rather than an error.
        with_home(|| {
            assert_eq!(delete_scratch("dev", 4), Ok(()));
        });
    }

    #[test]
    fn removing_a_profile_takes_every_tabs_scratch_with_it() {
        // A profile id derives from its name, so a recreated profile can be
        // handed a dead one's id -- and a leftover buffer would open as
        // somebody else's SQL.
        with_home(|| {
            write_scratch("dev", 0, "SELECT 0").expect("tab 0 must write");
            write_scratch("dev", 2, "SELECT 2").expect("tab 2 must write");
            let legacy = query_directory("dev")
                .expect("the id must be safe")
                .join(LEGACY_SCRATCH_FILE);
            write_file(&legacy, "SELECT legacy").expect("the legacy file must write");

            delete_queries("dev").expect("the profile's queries must be removable");

            assert_eq!(read_scratch("dev", 0), Ok(None));
            assert_eq!(read_scratch("dev", 2), Ok(None));
            assert!(!legacy.exists(), "the legacy file must go too");
        });
    }

    #[test]
    fn a_profile_written_before_open_queries_existed_keeps_its_open_query() {
        // The file on disk for anyone running dbdelve today: one buffer, named in
        // `open_query`. Dropping either the field or the decode loses it.
        let ProfileList { profiles, .. } = decode_profiles(
            "\
[[profiles]]
id = \"dbdelve-dev\"
name = \"dbdelve_dev\"
host = \"127.0.0.1\"
port = 55432
database = \"dbdelve_dev\"
user = \"dbdelve\"
sslmode = \"prefer\"
open_query = \"daily\"
open_objects = []
",
            &[],
        )
        .expect("a profile predating open_queries must load");

        let [profile] = &profiles[..] else {
            panic!("expected exactly one profile, got {}", profiles.len());
        };
        assert_eq!(profile.open_query.as_deref(), Some("daily"));
        assert_eq!(profile.open_queries, vec![]);
    }

    #[test]
    fn a_query_tab_written_before_file_tabs_keeps_its_name_and_has_no_path() {
        let ProfileList { profiles, .. } = decode_profiles(
            "\
[[profiles]]
id = \"dev\"
name = \"Dev\"
host = \"127.0.0.1\"
database = \"dbdelve_dev\"
user = \"dbdelve\"

[[profiles.open_queries]]
id = 4
name = \"daily\"
active = true
",
            &[],
        )
        .expect("an older open_queries entry must load");
        let tab = &profiles[0].open_queries[0];
        assert_eq!(
            (tab.name.as_deref(), tab.path.as_deref()),
            (Some("daily"), None)
        );
    }

    #[test]
    fn open_queries_and_open_objects_both_survive_the_round_trip() {
        // Two arrays of tables in one profile: every scalar has to precede
        // both, and this is the encode that fails if one moves after them.
        let profile = StoredProfile {
            id: "dev".into(),
            name: "Dev".into(),
            host: "127.0.0.1".into(),
            port: Some(5432),
            database: "dbdelve_dev".into(),
            user: "dbdelve".into(),
            sslmode: None,
            root_certificate: None,
            client_certificate: None,
            client_key: None,
            engine: Some("postgres".into()),
            speaks: None,
            connection: None,
            path: None,
            account: None,
            private_key: None,
            warehouse: None,
            role: None,
            srv: None,
            options: None,
            login_database: None,
            aws_profile: None,
            aws_region: None,
            schema: None,
            service: None,
            editor_font_size: Some(15.0),
            statement_timeout: Some(30),
            password_command: None,
            password_expires: None,
            next_query_id: Some(7),
            color: None,
            mode: None,
            chat_files: false,
            file_grants: Vec::new(),
            agent_visible: false,
            confirmed: Vec::new(),
            open_query: Some("daily".into()),
            ssm: None,
            proxy: None,
            kubernetes: None,
            cloud_sql: None,
            open_rows: Vec::new(),
            recent_files: Vec::new(),
            recent_added: Vec::new(),
            selected_rows: Vec::new(),
            include_databases: Vec::new(),
            include_schemas: Vec::new(),
            include_tables: Vec::new(),
            introspection_depth: None,
            startup_script: None,
            keep_alive_seconds: None,
            auto_reconnect: false,
            idle_timeout_minutes: None,
            time_zone: None,
            driver_properties: Vec::new(),
            ssh: None,
            open_queries: vec![
                StoredQueryTab {
                    id: 0,
                    name: None,
                    path: None,
                    active: false,
                    queued_results: 0,
                    database: None,
                    schema: None,
                    saved_hash: None,
                    kept_mine: false,
                    data_file_stamp: None,
                    data_file_hint: None,
                    asking: false,
                },
                StoredQueryTab {
                    id: 4,
                    name: None,
                    path: Some(PathBuf::from("/q/daily.sql")),
                    active: true,
                    queued_results: 2,
                    database: None,
                    schema: None,
                    saved_hash: None,
                    kept_mine: false,
                    data_file_stamp: None,
                    data_file_hint: None,
                    asking: false,
                },
            ],
            open_boards: Vec::new(),
            open_objects: vec![StoredObject {
                database: None,
                schema: "public".into(),
                name: "accounts".into(),
                routine: false,
                structure: false,
                diagram: false,
                diagram_view: None,
                kind: RelationKind::Table,
                filter: String::new(),
                filter_engine: None,
                origin: None,
                filters: Vec::new(),
                active: true,
                bars: Vec::new(),
            }],
            folders: Vec::new(),
            pins: Vec::new(),
            folds: BTreeMap::new(),
        };
        let text = toml::to_string_pretty(&ProfileFile {
            active: Some("dev".into()),
            fonts: None,
            settings: None,
            projects: Vec::new(),
            profiles: vec![profile.clone()],
        })
        .expect("profiles must encode");

        let decoded: ProfileFile = toml::from_str(&text).expect("profiles must decode");
        assert_eq!(decoded.profiles, vec![profile]);

        let timeout_at = text
            .find("statement_timeout = ")
            .expect("statement_timeout must be written");
        let open_queries_at = text
            .find("[[profiles.open_queries]]")
            .expect("open_queries must be written as a table");
        assert!(
            timeout_at < open_queries_at,
            "statement_timeout after open_queries:\n{text}"
        );
    }

    #[test]
    fn pruning_takes_the_snapshots_no_tab_claims_and_leaves_the_rest() {
        with_home(|| {
            let grid = StoredGrid {
                empty_document_rows: false,
                ambiguous_json: None,
                columns: vec!["n".into()],
                rows: rows(vec![vec![Some("1".into())]]),
                total_rows: 1,
                stopped: None,
                sort: Vec::new(),
                order_by: Vec::new(),
                client_sort: None,
                widths: Vec::new(),
                dragged: Vec::new(),
                hidden: Vec::new(),
                pinned: Vec::new(),
                parsed: Vec::new(),
                active: None,
                last_query: None,
                queued_slot: None,
                batch_save: None,
                limit: None,
                filter: String::new(),
                captured: 0,
                edit: None,
                data_types: Vec::new(),
                cell_types: Vec::new(),
                plan: None,
                messages: Vec::new(),
            };
            let live_query = query_grid_key(0);
            let live_object = object_grid_key("public", "accounts", "");
            // The one a rename stranded: nothing names it any more, and its
            // key cannot be rebuilt from anything that does.
            let orphan = object_grid_key("public", "accounts_old", "");
            for key in [&live_query, &live_object, &orphan] {
                write_grid("dev", key, &grid).expect("a grid must write");
            }

            let live = HashSet::from([live_query.clone(), live_object.clone()]);
            prune_grids("dev", &live);

            assert!(read_grid("dev", &live_query).is_some());
            assert!(read_grid("dev", &live_object).is_some());
            assert_eq!(read_grid("dev", &orphan), None);

            delete_grids("dev").expect("the profile's grids must be removable");
        });
    }

    #[test]
    fn ordinary_query_names_are_accepted() {
        for name in ["daily report", "v1.2 counts", "accounts", "-x-"] {
            assert!(validate_query_name(name).is_ok(), "{name:?}");
        }
    }

    #[test]
    fn a_grid_round_trips_caps_its_rows_and_keys_do_not_collide() {
        with_home(|| {
            let small = StoredGrid {
                empty_document_rows: false,
                ambiguous_json: None,
                columns: vec!["id".into(), "name".into()],
                rows: rows(vec![vec![Some("1".into()), None]]),
                total_rows: 1,
                stopped: None,
                sort: vec![(0, true)],
                order_by: vec![("created_at".into(), false)],
                client_sort: Some(vec![("\"name\"".into(), false)]),
                widths: vec![80.0, 160.0],
                dragged: Vec::new(),
                hidden: vec![("name".into(), 1)],
                pinned: vec![("id".into(), 0)],
                parsed: Vec::new(),
                active: Some((0, 1)),
                last_query: Some("select * from accounts".into()),
                queued_slot: None,
                batch_save: None,
                limit: Some(1_000),
                filter: String::new(),
                captured: 1_700_000_000,
                edit: Some(EditTarget {
                    schema: "public".into(),
                    table: "accounts".into(),
                    columns: vec![Some("id".into()), None],
                    keys: vec![0],
                    ..Default::default()
                }),
                data_types: vec![Some("int4".into()), None],
                cell_types: Vec::new(),
                plan: None,
                messages: Vec::new(),
            };
            let key = query_grid_key(9);
            write_grid("dev", &key, &small).expect("a small grid must write");
            // Whole-struct equality, so a field added without a `serde(default)`
            // -- or dropped from the encode -- fails here rather than silently
            // reading back as nothing.
            assert_eq!(read_grid("dev", &key), Some(small));

            // A result over the cap still writes and reads back, but only the
            // first `GRID_ROW_CAP` rows are on disk -- `total_rows` is what
            // says the rest existed.
            let oversized = StoredGrid {
                empty_document_rows: false,
                ambiguous_json: Some(true),
                columns: vec!["n".into()],
                rows: rows(
                    (0..GRID_ROW_CAP + 10)
                        .map(|n| vec![Some(n.to_string())])
                        .collect(),
                ),
                total_rows: GRID_ROW_CAP + 10,
                stopped: None,
                sort: Vec::new(),
                order_by: Vec::new(),
                client_sort: Some(Vec::new()),
                widths: Vec::new(),
                dragged: Vec::new(),
                hidden: Vec::new(),
                pinned: Vec::new(),
                parsed: Vec::new(),
                active: None,
                last_query: None,
                queued_slot: None,
                batch_save: None,
                limit: None,
                filter: String::new(),
                captured: 0,
                edit: None,
                data_types: Vec::new(),
                cell_types: Vec::new(),
                plan: None,
                messages: Vec::new(),
            };
            let big_key = query_grid_key(10);
            write_grid("dev", &big_key, &oversized).expect("an oversized grid must write");
            let read_back = read_grid("dev", &big_key).expect("the capped grid must read back");
            assert_eq!(read_back.rows.len(), GRID_ROW_CAP);
            assert_eq!(read_back.total_rows, GRID_ROW_CAP + 10);
            assert_eq!(read_back.ambiguous_json, Some(true));
            assert_eq!(read_back.client_sort, Some(Vec::new()));
            assert_eq!(
                oversized.rows.len(),
                GRID_ROW_CAP + 10,
                "the caller's rows must be untouched"
            );

            // A dot inside a schema or table name must not read as the
            // separator between them.
            assert_ne!(
                object_grid_key("a.b", "c", ""),
                object_grid_key("a", "b.c", "")
            );

            // A profile id derives from its name, so a recreated profile can
            // be handed a dead one's id -- and a leftover snapshot would read
            // as somebody else's rows.
            delete_grids("dev").expect("the profile's grids must be removable");
            assert_eq!(read_grid("dev", &key), None);
            assert_eq!(read_grid("dev", &big_key), None);
        });
    }

    #[test]
    fn a_snapshot_keeps_the_filter_its_rows_were_read_under() {
        with_home(|| {
            let filtered = StoredGrid {
                empty_document_rows: false,
                ambiguous_json: None,
                columns: vec!["id".into()],
                rows: rows(vec![vec![Some("1".into())]]),
                total_rows: 1,
                stopped: None,
                sort: Vec::new(),
                order_by: vec![("\"id\"".into(), true)],
                client_sort: None,
                widths: Vec::new(),
                dragged: Vec::new(),
                hidden: Vec::new(),
                pinned: Vec::new(),
                parsed: Vec::new(),
                active: None,
                last_query: None,
                queued_slot: None,
                batch_save: None,
                limit: Some(1_000),
                filter: r#""state" = 'ok'"#.into(),
                captured: 1_700_000_000,
                edit: None,
                data_types: Vec::new(),
                cell_types: Vec::new(),
                plan: None,
                messages: Vec::new(),
            };
            let key = object_grid_key("public", "accounts", "");
            write_grid("dev", &key, &filtered).expect("a filtered grid must write");

            // Whole-struct equality: the filter is part of what the tab was
            // showing, so a tab that forgot it would come back a different tab.
            assert_eq!(read_grid("dev", &key), Some(filtered));
            delete_grids("dev").expect("the profile's grids must be removable");
        });
    }

    #[test]
    fn a_snapshot_written_before_filters_reads_back_as_unfiltered() {
        // Which is what it was running with. No home needed: this is the decode
        // of a file on someone's disk right now.
        let older = r#"{
            "columns": ["id"],
            "rows": [["1"]],
            "total_rows": 1,
            "captured": 1700000000
        }"#;
        let grid: StoredGrid = serde_json::from_str(older).expect("an older grid must decode");

        assert_eq!(grid.filter, "");
        assert_eq!(grid.limit, None);
    }

    #[test]
    fn a_snapshot_written_by_0_1_6_reads_back_with_no_edit_target() {
        // Byte for byte what `ResultGrid::stored` wrote before snapshots kept
        // an edit target. Without one the restored grid is read-only, which is
        // what it was in the build that wrote it.
        let older = r#"{"columns":["id","name"],"rows":[["1",null]],"total_rows":1,"sort":[[0,true]],"order_by":[["created_at",false]],"widths":[80.0,160.0],"active":[0,1],"last_query":"select * from accounts","limit":null,"filter":"","showing_structure":false,"captured":1700000000}"#;
        let grid: StoredGrid = serde_json::from_str(older).expect("a 0.1.6 grid must decode");

        assert_eq!(grid.edit, None);
        assert!(grid.data_types.is_empty());
        assert_eq!(grid.plan, None);
        assert_eq!(grid.rows, vec![vec![Some("1".to_string()), None]]);
    }

    #[test]
    fn a_stored_object_written_before_filters_reads_back_unfiltered() {
        // The tab this profile had open was showing the whole relation, and
        // absent has to mean that rather than fail the decode.
        let ProfileList { profiles, .. } = decode_profiles(
            "\
[[profiles]]
id = \"dbdelve-dev\"
name = \"dbdelve_dev\"
host = \"127.0.0.1\"
port = 55432
database = \"dbdelve_dev\"
user = \"dbdelve\"

[[profiles.open_objects]]
schema = \"public\"
name = \"accounts\"
",
            &[],
        )
        .expect("a profile predating the filter must load");

        let [profile] = &profiles[..] else {
            panic!("expected exactly one profile, got {}", profiles.len());
        };
        let [object] = &profile.open_objects[..] else {
            panic!("expected exactly one open object");
        };
        assert_eq!(object.filter, "");
        assert!(object.filters.is_empty());
    }

    #[test]
    fn a_structure_tab_keeps_the_data_tab_it_came_from() {
        let object = StoredObject {
            database: None,
            schema: "public".into(),
            name: "customers".into(),
            routine: false,
            structure: true,
            diagram: false,
            diagram_view: None,
            kind: RelationKind::Table,
            filter: String::new(),
            filter_engine: None,
            origin: Some(r#""id" = '42'"#.into()),
            filters: Vec::new(),
            active: false,
            bars: Vec::new(),
        };

        let text = toml::to_string(&object).expect("an object must encode");
        let decoded: StoredObject = toml::from_str(&text).expect("an object must decode");
        assert_eq!(decoded, object);

        let older = text
            .lines()
            .filter(|line| !line.starts_with("origin"))
            .collect::<Vec<_>>()
            .join("\n");
        let decoded: StoredObject = toml::from_str(&older).expect("an older object must decode");
        assert_eq!(decoded.origin, None);
    }

    #[test]
    fn a_diagram_tab_survives_the_round_trip_in_profiles_toml_beside_a_relation() {
        let relation = StoredObject {
            schema: "public".into(),
            name: "customers".into(),
            routine: false,
            structure: false,
            diagram: false,
            diagram_view: None,
            kind: RelationKind::Table,
            filter: String::new(),
            filter_engine: None,
            origin: None,
            database: None,
            filters: Vec::new(),
            active: false,
            bars: vec![StoredFilter {
                column: "id".into(),
                value: "1".into(),
                ..Default::default()
            }],
        };
        let diagram = StoredObject {
            name: String::new(),
            diagram: true,
            diagram_view: Some(StoredDiagram {
                centre: Some("orders".into()),
                keys_only: Some(true),
                zoom: Some(0.75),
                x: -120.5,
                y: 40.0,
            }),
            active: true,
            bars: Vec::new(),
            ..relation.clone()
        };
        let mut profile = a_stored_profile();
        profile.open_objects = vec![relation.clone(), diagram.clone()];

        let text = written_alone(profile.clone());
        let decoded = decode_profiles(&text, &[]).expect("profiles must decode");
        assert_eq!(decoded.profiles, vec![profile]);
        let relation_text = toml::to_string(&relation).expect("an object must encode");
        assert!(
            !relation_text.contains("diagram"),
            "every other tab is written as before:\n{relation_text}"
        );

        let unreadable = text.replace("zoom = 0.75", "zoom = \"close\"");
        assert_ne!(unreadable, text);
        let decoded = decode_profiles(&unreadable, &[]).expect("a bad view costs only itself");
        let restored = &decoded.profiles[0].open_objects[1];
        assert!(restored.diagram && restored.active);
        assert_eq!(restored.diagram_view, None);
    }

    #[test]
    fn a_diagrams_arrangement_round_trips_in_a_file_of_its_own_whatever_the_names() {
        with_home(|| {
            let cards = vec![
                StoredCard {
                    schema: "public".into(),
                    name: "orders".into(),
                    x: Some(12.5),
                    y: Some(-40.0),
                    width: None,
                    height: Some(82.0),
                },
                StoredCard {
                    schema: "a/b.c".into(),
                    name: "line \"items\"\n".into(),
                    x: None,
                    y: None,
                    width: Some(301.25),
                    height: None,
                },
            ];
            // `a.b` + `c` and `a` + `b.c` must not meet on one file.
            let diagrams = [
                (None, "public"),
                (None, ""),
                (None, "../x"),
                (None, ".hidden"),
                (None, "a%2Eb"),
                (Some("a.b"), "c"),
                (Some("a"), "b.c"),
                (Some("other"), "public"),
                (Some("../y"), "public"),
                (None, "Sales"),
                (None, "sales"),
                (Some("Shop"), "x"),
                (Some("shop"), "x"),
            ];
            for (database, schema) in diagrams {
                write_diagram("dev", database, schema, &cards).expect("an arrangement must write");
            }
            for (database, schema) in diagrams {
                assert_eq!(
                    read_diagram("dev", database, schema),
                    cards,
                    "{database:?} {schema:?}"
                );
            }
            let directory = dbdelve_directory().unwrap().join("diagrams").join("dev");
            assert_eq!(
                fs::read_dir(&directory).unwrap().count(),
                diagrams.len(),
                "no two diagrams share a file and none lands outside"
            );
            let folded: HashSet<String> = fs::read_dir(&directory)
                .unwrap()
                .map(|entry| entry.unwrap().file_name().to_string_lossy().to_lowercase())
                .collect();
            assert_eq!(
                folded.len(),
                diagrams.len(),
                "nor would on a file system that folds case: {folded:?}"
            );
            assert_eq!(read_diagram("dev", None, "never"), Vec::new());

            write_diagram("dev", Some("other"), "public", &[]).expect("none left removes the file");
            assert_eq!(read_diagram("dev", Some("other"), "public"), Vec::new());
            assert_eq!(
                read_diagram("dev", None, "public"),
                cards,
                "the same schema in another database keeps its own"
            );
            assert_eq!(
                fs::read_dir(&directory).unwrap().count(),
                diagrams.len() - 1
            );

            delete_diagrams("dev").expect("the profile's arrangements must be removable");
            assert!(!directory.exists(), "they go with the profile");
            assert_eq!(read_diagram("dev", None, "a.b"), Vec::new());
            delete_diagrams("dev").expect("none left is not a failure");
        });
    }

    #[test]
    fn an_arrangement_for_names_too_long_to_escape_into_a_file_name_still_saves() {
        with_home(|| {
            let card = StoredCard {
                schema: "public".into(),
                name: "orders".into(),
                x: Some(1.0),
                y: None,
                width: None,
                height: None,
            };
            let long = "S".repeat(63);
            let other = format!("{}T", "S".repeat(62));
            let diagrams = [
                (Some(long.as_str()), long.as_str()),
                (Some(long.as_str()), other.as_str()),
                (None, long.as_str()),
            ];
            for (database, schema) in diagrams {
                let path = diagram_path("dev", database, schema).unwrap();
                let staging = path.with_extension(format!("tmp-{}-{}", u32::MAX, u64::MAX));
                for name in [&path, &staging] {
                    let length = name.file_name().unwrap().len();
                    assert!(length <= 255, "{length} bytes: {}", name.display());
                }
                write_diagram("dev", database, schema, std::slice::from_ref(&card))
                    .expect("an arrangement must write");
            }
            for (database, schema) in diagrams {
                assert_eq!(read_diagram("dev", database, schema), vec![card.clone()]);
            }
            let directory = dbdelve_directory().unwrap().join("diagrams").join("dev");
            assert_eq!(
                fs::read_dir(&directory).unwrap().count(),
                diagrams.len(),
                "names alike up to the cut still get a file each"
            );
            assert_eq!(
                diagram_path("dev", Some("Shop"), "public").unwrap(),
                directory.join("d-%53hop.public.toml"),
                "a name that fits keeps the name it always had"
            );
            delete_diagrams("dev").unwrap();
        });
    }

    #[test]
    fn an_arrangement_filed_by_schema_alone_is_never_taken_for_one_filed_by_database() {
        with_home(|| {
            let directory = dbdelve_directory().unwrap().join("diagrams").join("dev");
            fs::create_dir_all(&directory).unwrap();
            let text = toml::to_string(&DiagramFileOut {
                cards: &[StoredCard {
                    schema: "public".into(),
                    name: "orders".into(),
                    ..StoredCard::default()
                }],
            })
            .unwrap();
            fs::write(directory.join("d-public.toml"), &text).unwrap();
            for database in [None, Some(""), Some("public")] {
                assert_eq!(read_diagram("dev", database, "public"), Vec::new());
                assert_eq!(read_diagram("dev", database, ""), Vec::new());
            }
            delete_diagrams("dev").unwrap();
        });
    }

    #[test]
    fn a_broken_arrangement_is_no_arrangement_and_a_bad_card_costs_itself() {
        with_home(|| {
            let card = StoredCard {
                schema: "public".into(),
                name: "orders".into(),
                x: Some(1.0),
                y: Some(2.0),
                width: None,
                height: None,
            };
            write_diagram("dev", None, "public", std::slice::from_ref(&card)).unwrap();
            let path = diagram_path("dev", None, "public").unwrap();

            fs::write(&path, "[[cards]\nschema = ").unwrap();
            assert_eq!(read_diagram("dev", None, "public"), Vec::new());

            let text = toml::to_string(&DiagramFileOut {
                cards: std::slice::from_ref(&card),
            })
            .unwrap();
            fs::write(&path, format!("{text}\n[[cards]]\nschema = 7\n")).unwrap();
            assert_eq!(read_diagram("dev", None, "public"), vec![card]);

            // The profiles file never reads it, so it cannot break that.
            delete_diagrams("dev").unwrap();
        });
    }

    #[test]
    fn two_tabs_on_one_relation_survive_the_round_trip_as_two() {
        // The whole point of the filter being stored: a restart that collapsed
        // these two into one would lose whichever tab it dropped.
        let profile = StoredProfile {
            id: "dev".into(),
            name: "Dev".into(),
            host: "127.0.0.1".into(),
            port: Some(5432),
            database: "dbdelve_dev".into(),
            user: "dbdelve".into(),
            sslmode: None,
            root_certificate: None,
            client_certificate: None,
            client_key: None,
            engine: Some("postgres".into()),
            speaks: None,
            connection: None,
            path: None,
            account: None,
            private_key: None,
            warehouse: None,
            role: None,
            srv: None,
            options: None,
            login_database: None,
            aws_profile: None,
            aws_region: None,
            schema: None,
            service: None,
            editor_font_size: None,
            statement_timeout: None,
            password_command: None,
            password_expires: None,
            next_query_id: Some(0),
            color: None,
            mode: None,
            chat_files: false,
            file_grants: Vec::new(),
            agent_visible: false,
            confirmed: Vec::new(),
            open_query: None,
            ssm: None,
            proxy: None,
            kubernetes: None,
            cloud_sql: None,
            open_rows: Vec::new(),
            recent_files: Vec::new(),
            recent_added: Vec::new(),
            selected_rows: Vec::new(),
            include_databases: Vec::new(),
            include_schemas: Vec::new(),
            include_tables: Vec::new(),
            introspection_depth: None,
            startup_script: None,
            keep_alive_seconds: None,
            auto_reconnect: false,
            idle_timeout_minutes: None,
            time_zone: None,
            driver_properties: Vec::new(),
            ssh: None,
            open_queries: Vec::new(),
            open_boards: Vec::new(),
            open_objects: vec![
                StoredObject {
                    database: None,
                    schema: "public".into(),
                    name: "customers".into(),
                    routine: false,
                    structure: false,
                    diagram: false,
                    diagram_view: None,
                    kind: RelationKind::Table,
                    filter: String::new(),
                    filter_engine: None,
                    origin: None,
                    filters: Vec::new(),
                    active: false,
                    bars: Vec::new(),
                },
                StoredObject {
                    database: None,
                    schema: "public".into(),
                    name: "customers".into(),
                    routine: false,
                    structure: false,
                    diagram: false,
                    diagram_view: None,
                    kind: RelationKind::Table,
                    filter: r#""id" = '42'"#.into(),
                    filter_engine: Some("postgres".into()),
                    origin: None,
                    filters: Vec::new(),
                    active: true,
                    bars: vec![StoredFilter {
                        column: "id".into(),
                        value: "42".into(),
                        operator: "equals".into(),
                        conjunction: "AND".into(),
                        raw: false,
                    }],
                },
            ],
            folders: Vec::new(),
            pins: Vec::new(),
            folds: BTreeMap::new(),
        };
        let file = ProfileFile {
            fonts: None,
            active: None,
            settings: None,
            projects: Vec::new(),
            profiles: vec![profile.clone()],
        };

        let text = toml::to_string_pretty(&file).expect("profiles must encode");
        let decoded: ProfileFile = toml::from_str(&text).expect("profiles must decode");

        assert_eq!(decoded.profiles, vec![profile]);
    }

    #[test]
    fn the_filter_bars_come_back_as_bars_rather_than_as_an_expression() {
        // Nothing parses a `WHERE` back into controls, so the bars themselves
        // have to survive the file -- values with a quote and a separator in
        // them included.
        let object = StoredObject {
            database: None,
            schema: "public".into(),
            name: "customers".into(),
            routine: false,
            structure: false,
            diagram: false,
            diagram_view: None,
            kind: RelationKind::Table,
            filter: r#"("state" = 'it''s ok') OR ("tier" LIKE '%2%' ESCAPE '\')"#.into(),
            filter_engine: Some("postgres".into()),
            origin: None,
            filters: Vec::new(),
            active: true,
            bars: vec![
                StoredFilter {
                    column: "state".into(),
                    value: "it's ok".into(),
                    operator: "equals".into(),
                    conjunction: "AND".into(),
                    raw: false,
                },
                StoredFilter {
                    column: "tier".into(),
                    value: "2".into(),
                    operator: "contains".into(),
                    conjunction: "OR".into(),
                    raw: false,
                },
            ],
        };
        let profile = StoredProfile {
            id: "dev".into(),
            name: "Dev".into(),
            host: "127.0.0.1".into(),
            port: Some(5432),
            database: "dbdelve_dev".into(),
            user: "dbdelve".into(),
            sslmode: None,
            root_certificate: None,
            client_certificate: None,
            client_key: None,
            engine: Some("postgres".into()),
            speaks: None,
            connection: None,
            path: None,
            account: None,
            private_key: None,
            warehouse: None,
            role: None,
            srv: None,
            options: None,
            login_database: None,
            aws_profile: None,
            aws_region: None,
            schema: None,
            service: None,
            editor_font_size: None,
            statement_timeout: None,
            password_command: None,
            password_expires: None,
            next_query_id: Some(0),
            color: None,
            mode: None,
            chat_files: false,
            file_grants: Vec::new(),
            agent_visible: false,
            confirmed: Vec::new(),
            open_query: None,
            ssm: None,
            proxy: None,
            kubernetes: None,
            cloud_sql: None,
            open_rows: Vec::new(),
            recent_files: Vec::new(),
            recent_added: Vec::new(),
            selected_rows: Vec::new(),
            include_databases: Vec::new(),
            include_schemas: Vec::new(),
            include_tables: Vec::new(),
            introspection_depth: None,
            startup_script: None,
            keep_alive_seconds: None,
            auto_reconnect: false,
            idle_timeout_minutes: None,
            time_zone: None,
            driver_properties: Vec::new(),
            ssh: None,
            open_queries: Vec::new(),
            open_boards: Vec::new(),
            open_objects: vec![object],
            folders: Vec::new(),
            pins: Vec::new(),
            folds: BTreeMap::new(),
        };
        let text = toml::to_string_pretty(&ProfileFile {
            fonts: None,
            active: None,
            settings: None,
            projects: Vec::new(),
            profiles: vec![profile.clone()],
        })
        .expect("profiles must encode");
        let decoded: ProfileFile = toml::from_str(&text).expect("profiles must decode");

        assert_eq!(decoded.profiles, vec![profile]);
    }

    #[test]
    fn an_unfiltered_grid_key_is_the_key_it_has_always_been() {
        // A key that grew a third component unconditionally would orphan every
        // snapshot on disk, and every restored tab would open empty and
        // re-query.
        assert_eq!(
            object_grid_key("public", "accounts", ""),
            "o-public.accounts"
        );
        assert_ne!(
            object_grid_key("public", "accounts", r#""id" = '42'"#),
            object_grid_key("public", "accounts", "")
        );
    }

    #[test]
    fn a_queued_result_cannot_collide_with_a_tab_of_its_own() {
        assert_ne!(queued_grid_key(1, 0), query_grid_key(1));
        assert_ne!(queued_grid_key(1, 0), query_grid_key(10));
        assert_ne!(queued_grid_key(1, 0), queued_grid_key(10, 0));
        assert_ne!(queued_grid_key(1, 0), queued_grid_key(1, 1));
        assert_ne!(
            queued_grid_key(1, 0),
            object_grid_key("public", "accounts", "")
        );
    }

    #[test]
    fn a_filter_cannot_collide_a_grid_key_with_another_tab() {
        // The separator-escaping property above, extended to the new component.
        assert_ne!(
            object_grid_key("a", "b", "c"),
            object_grid_key("a", "b.c", "")
        );
        assert_ne!(
            object_grid_key("a", "b", "c"),
            object_grid_key("a.b", "c", "")
        );
    }
}
