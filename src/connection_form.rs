//! The connection form: the fields a profile is created and edited through.
//!
//! The form holds inputs rather than a config, because a half-typed connection
//! is not one yet -- `config` is where the fields become something that can be
//! opened.
//!
//! This was a plain type at the crate root. It moved out whole; nothing changed
//! but its visibility.

use std::collections::BTreeMap;
use std::time::Instant;

use gpui::{App, AppContext, Context, Entity, SharedString, Subscription, Task, TextAlign, Window};
use gpui_component::input::{InputEvent, InputState, TextareaState};

use crate::{
    Workspace,
    db::{
        CloudSqlIp, CloudSqlTunnel, ConnectionConfig, Driver, Engine, ExternalConfig, Fields,
        K8sResourceKind, K8sTunnel, Levels, MongoConfig, PasswordCommand, PasswordPreset, Plugin,
        PostgresConfig, PresetInputs, Properties, ServerConfig, SnowflakeConfig, SshTunnel,
        SslMode, SsmTunnel, Target, check_time_zone, cloudsql, k8s, lists_only_itself, odbc_string,
        proxy::{self, Proxy, ProxyKind},
    },
    explorer::Shortcuts,
    session::{Behaviour, Depth, MAX_IDLE_TIMEOUT, MAX_KEEP_ALIVE, MIN_KEEP_ALIVE, Profile},
    sql::Mode,
    theme::ConnectionColor,
    ui::Status,
};

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum K8sDiscovery<T> {
    Loading,
    Loaded(T),
    Failed(String),
}

pub(crate) type K8sToolsKey = (String, String);
pub(crate) type K8sNamespaceKey = (String, String, String);
pub(crate) type K8sResourceKey = (String, String, String, String, K8sResourceKind);

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct K8sCache<K, T> {
    pub(crate) key: K,
    pub(crate) state: K8sDiscovery<T>,
    pub(crate) pending: Option<std::rc::Rc<()>>,
}

pub(crate) struct ConnectionForm {
    pub(crate) return_palette: Option<Entity<crate::palette::Palette>>,
    pub(crate) url: Entity<InputState>,
    /// Which set of fields below is the connection. Every input is built once
    /// and kept; the engine decides which are drawn and which are read, so
    /// switching engine and switching back does not lose what was typed.
    pub(crate) engine: Engine,
    /// What carries the connection. A plugin keeps `engine` as the dialect it
    /// speaks, so every read of `engine` still means the SQL written.
    pub(crate) driver: Driver,
    pub(crate) name: Entity<InputState>,
    pub(crate) color: Option<ConnectionColor>,
    /// What the connection will be allowed to do once it exists. Read only on
    /// creation -- `Workspace::set_mode` is the one place it changes once a
    /// profile is connecting, and it pushes into that profile's live grids,
    /// which a profile still being typed into does not have.
    pub(crate) mode: Mode,
    /// Separate inputs keep a remote path from becoming a local open when
    /// switching locations or picking a local-only engine.
    pub(crate) path: Entity<InputState>,
    /// Dropping the form or switching targets cancels a pending Save dialog.
    pub(crate) creating_database: Option<Task<()>>,
    pub(crate) file_host: Entity<InputState>,
    pub(crate) remote_path: Entity<InputState>,
    /// A plugin's DSN or connection string, stored as typed.
    pub(crate) connection: Entity<InputState>,
    pub(crate) host: Entity<InputState>,
    pub(crate) port: Entity<InputState>,
    pub(crate) database: Entity<InputState>,
    pub(crate) user: Entity<InputState>,
    pub(crate) password: Entity<InputState>,
    /// Server passwords and warehouse tokens share a form field, but
    /// switching engines must never transfer the text between them.
    other_password: Entity<InputState>,
    /// Run for the password at every login, where
    /// `Target::takes_password_command`. While it holds anything the Password
    /// field is disabled and not read, but keeps what was typed in it.
    pub(crate) password_command: Entity<InputState>,
    /// Seconds the command's output is reused for. Blank is 0: every login
    /// runs it.
    pub(crate) password_expires: Entity<InputState>,
    pub(crate) sslmode: SslMode,
    /// Only reachable while the mode consults one, so the field cannot sit
    /// there filled in and doing nothing.
    pub(crate) root_certificate: Entity<InputState>,
    /// Shown while the target takes one and the mode encrypts, for the same
    /// reason. Both or neither.
    pub(crate) client_certificate: Entity<InputState>,
    pub(crate) client_key: Entity<InputState>,
    /// The fields of a transport not picked are kept but not read, the way
    /// another engine's fields are, so picking it again finds them as they
    /// were typed.
    pub(crate) transport: Transport,
    pub(crate) ssm_target: Entity<InputState>,
    pub(crate) ssm_profile: Entity<InputState>,
    pub(crate) ssm_region: Entity<InputState>,
    pub(crate) ssm_aws_cli: Entity<InputState>,
    pub(crate) ssm_plugin: Entity<InputState>,
    pub(crate) ssm_advanced: bool,
    pub(crate) ssm_checking: bool,
    pub(crate) ssm_dependencies: Option<[crate::db::ssm::dependencies::Status; 2]>,
    pub(crate) ssh_host: Entity<InputState>,
    pub(crate) ssh_port: Entity<InputState>,
    pub(crate) ssh_user: Entity<InputState>,
    /// Kept in the Keychain and never read back onto an edited profile's
    /// screen, as the key passphrase is.
    pub(crate) ssh_password: Entity<InputState>,
    pub(crate) ssh_identity_file: Entity<InputState>,
    /// A secret, kept in the Keychain like the password and, like it, never
    /// read back onto the screen of an edited profile.
    pub(crate) ssh_passphrase: Entity<InputState>,
    pub(crate) ssh_run_as: Entity<InputState>,
    pub(crate) proxy_kind: ProxyKind,
    pub(crate) proxy_host: Entity<InputState>,
    pub(crate) proxy_port: Entity<InputState>,
    pub(crate) proxy_user: Entity<InputState>,
    /// Kept in the Keychain and never read back onto an edited profile's
    /// screen, as the key passphrase is.
    pub(crate) proxy_password: Entity<InputState>,
    pub(crate) k8s_context: Entity<InputState>,
    pub(crate) k8s_namespace: Entity<InputState>,
    k8s_namespace_hint: String,
    pub(crate) k8s_resource_kind: K8sResourceKind,
    pub(crate) k8s_resource: Entity<InputState>,
    pub(crate) k8s_port: Entity<InputState>,
    pub(crate) k8s_kubeconfig: Entity<InputState>,
    pub(crate) k8s_kubectl: Entity<InputState>,
    pub(crate) k8s_advanced: bool,
    pub(crate) k8s_contexts: Option<K8sCache<K8sToolsKey, k8s::KubeConfigSummary>>,
    pub(crate) k8s_namespaces: Option<K8sCache<K8sNamespaceKey, Vec<String>>>,
    pub(crate) k8s_resources: Option<K8sCache<K8sResourceKey, Vec<k8s::K8sResource>>>,
    /// Only feeds the instance list; not saved.
    pub(crate) cloud_sql_project: Entity<InputState>,
    pub(crate) cloud_sql_instance: Entity<InputState>,
    pub(crate) cloud_sql_ip: CloudSqlIp,
    /// An IP type saved by a newer build, kept as written until one is picked
    /// here, so editing anything else does not turn it into Public.
    pub(crate) cloud_sql_unknown_ip: Option<String>,
    pub(crate) cloud_sql_proxy: Entity<InputState>,
    pub(crate) cloud_sql_gcloud: Entity<InputState>,
    pub(crate) cloud_sql_credentials: Entity<InputState>,
    pub(crate) cloud_sql_impersonate: Entity<InputState>,
    pub(crate) cloud_sql_advanced: bool,
    /// Keyed by the gcloud path and the project they were listed for.
    pub(crate) cloud_sql_instances: Option<K8sCache<(String, String), Vec<cloudsql::SqlInstance>>>,
    /// What an account has that a server does not. `host`, `database` and
    /// `user` are shared with the server fields: they mean the same thing, and
    /// sharing them is what keeps a value typed under one engine there under the
    /// next.
    pub(crate) account: Entity<InputState>,
    pub(crate) private_key: Entity<InputState>,
    pub(crate) warehouse: Entity<InputState>,
    pub(crate) role: Entity<InputState>,
    /// Driver options passed through as typed, where `Engine::takes_options`.
    pub(crate) options: Entity<InputState>,
    /// A section of a connection service file, where `Target::takes_service`.
    pub(crate) service: Entity<InputState>,
    /// The host is a DNS name listing the servers, where
    /// `Engine::resolves_srv`.
    pub(crate) srv: bool,
    /// The profile's login database, which the form does not show and keeps
    /// as it was.
    pub(crate) login_database: Option<String>,
    /// Whether the new profile starts with a filter showing only its own
    /// database. Read through [`Self::only_database`], since the database or
    /// the engine can change after it is switched on.
    pub(crate) only_database: bool,
    /// The AWS profile and region a login signed with AWS credentials
    /// resolves them with, where `Target::takes_aws_iam`. Blank is the AWS
    /// SDK's own choice of each.
    pub(crate) aws_profile: Entity<InputState>,
    pub(crate) aws_region: Entity<InputState>,
    /// The profile names in the AWS config files, for the picker beside the
    /// field. `None` until they have been read, off the UI thread.
    pub(crate) aws_profiles: Option<Vec<String>>,
    pub(crate) aws_profiles_loading: bool,
    /// The Options as they were when the picker turned AWS IAM on, to put back
    /// when it is turned off with nothing edited in between: the mechanism and
    /// source it replaced are not ones it can write again.
    pub(crate) options_before_aws: Option<String>,
    /// The Encryption the picker moved off when it turned AWS IAM on, to put
    /// back with it, and whether the user chose the mode themselves, which the
    /// picker then leaves alone.
    pub(crate) sslmode_before_aws: Option<SslMode>,
    pub(crate) sslmode_picked: bool,
    /// The session time zone, where `Target::takes_time_zone`. Blank is none.
    /// Kept, not read, under any other target, as another engine's fields are.
    pub(crate) time_zone: Entity<InputState>,
    /// The profile's driver properties, one `key = value` per line, where
    /// `Target::driver_properties` is not empty.
    pub(crate) properties: Entity<TextareaState>,
    /// Seconds, and blank is the same as 0: no limit. Every engine has one, so
    /// unlike the credential fields it is drawn whichever engine is selected.
    pub(crate) statement_timeout: Entity<InputState>,
    /// Seconds between pings of the sessions the connection holds open, read
    /// only under a target where `Target::keeps_alive`. Kept, not read, under
    /// any other.
    pub(crate) keep_alive: Entity<InputState>,
    pub(crate) auto_reconnect: bool,
    pub(crate) idle_timeout: Entity<InputState>,
    /// Which connect-time loads run, read on save for every target as the
    /// statement timeout is.
    pub(crate) depth: Depth,
    /// SQL run on every session opened for this connection, where
    /// `Target::takes_startup_script`. Kept, not read, under any other target,
    /// as another engine's fields are.
    pub(crate) startup_script: Entity<TextareaState>,
    /// An input to focus once it has been mounted.
    ///
    /// A picker can unmount the field the user was typing in, and a window with
    /// nothing focused has no dispatch path — every keybinding in the app goes
    /// dead until something is clicked. So whichever picker takes a field away
    /// names the one that replaces it, and `Workspace::render` hands focus over
    /// on the next frame, once it exists to receive it.
    pub(crate) needs_focus: Option<Entity<InputState>>,
    pub(crate) error: Option<String>,
    pub(crate) test: Option<ConnectionTest>,
    /// What a Help command said while the form was up, which hides the status
    /// bar it would go to. Drawn over `error` and `test` for a few seconds
    /// rather than written into either, so both still stand once it goes.
    pub(crate) notice: Option<(Status, String)>,
    /// The id of the profile being edited, or `None` for a new connection.
    pub(crate) editing: Option<String>,
    /// A saved bearer token belongs to the workspace that issued it. Neither
    /// Test nor Save may reuse it at another endpoint.
    saved_workspace: Option<String>,
    /// Whether the Keychain holds each secret for the profile being edited,
    /// in [`SecretField::ALL`]'s order, never what it is. None where it has
    /// not said: until it answers, for one not asked after or that failed to
    /// read, and on a new form.
    pub(crate) saved: [Option<bool>; 4],
    /// The saved secrets marked to be removed on save.
    pub(crate) removing: [bool; 4],
    /// The project the connection is saved into, or `None` for No project.
    pub(crate) project: Option<String>,
    /// Whether the project control is the name field for a new project, made
    /// when the form is saved, rather than the list of existing ones.
    pub(crate) naming_project: bool,
    pub(crate) project_name: Entity<InputState>,
    /// When the form came up, for its card's entrance.
    pub(crate) opened: Instant,
    /// The welcome surface's contours were already on screen, so the form's,
    /// the same ones, are there from the start rather than fading in again.
    pub(crate) backdrop_shown: bool,
    /// The target the target-dependent placeholders were last written for,
    /// whether a service was typed then, the root certificate's, the secret
    /// fields', whether the host is an SRV name, and the user a preset names.
    pub(crate) placeholders_for: Option<PlaceholdersFor>,
    /// The URL field as of its last change, to tell a URL pasted whole from
    /// one being typed.
    pub(crate) last_url: SharedString,
    /// The name the app itself last wrote into the name field: a URL import's,
    /// or the default of the profile the form was opened on. A name that still
    /// equals it was never the user's.
    pub(crate) auto_name: String,
    /// The host the app itself last wrote into a new form, which follows the
    /// target for as long as the field still holds it. `None` when the host
    /// came from a profile or a URL, which nothing rewrites.
    pub(crate) auto_host: Option<&'static str>,
    /// The command a preset last wrote into Password command, which follows
    /// the fields it was made from while the field still holds it.
    pub(crate) auto_password_command: Option<String>,
    /// The command the form was opened on, where it was just what a preset
    /// writes from the fields saved beside it. Not followed, only known again
    /// once those fields have changed.
    opened_preset_command: Option<String>,
    /// The expiry each command had beside it when a preset was written or
    /// wrote over it, for undo and redo to bring both back.
    expiries: Vec<(String, String)>,
    /// The command as `sync_undone_expiry` last saw it.
    seen_command: String,
    /// What a duplicate takes from the connection it copies, given on save.
    pub(crate) shortcuts: Shortcuts,
    pub(crate) folds: BTreeMap<String, bool>,
    _subscriptions: Vec<Subscription>,
}

/// What carries the connection to the database: one at a time, so a profile
/// saved from the form never names two ways in.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum Transport {
    #[default]
    Direct,
    Ssh,
    Ssm,
    Proxy,
    Kubernetes,
    CloudSql,
}

impl Transport {
    /// In the selector's order, which its segments' ids are numbered by.
    pub(crate) const ALL: [Self; 6] = [
        Self::Direct,
        Self::Ssh,
        Self::Ssm,
        Self::Proxy,
        Self::Kubernetes,
        Self::CloudSql,
    ];

    pub(crate) fn label(self) -> &'static str {
        match self {
            Self::Direct => crate::i18n::t("connection_form.none"),
            Self::Ssh => "SSH",
            Self::Ssm => "AWS SSM",
            Self::Proxy => crate::i18n::t("connection_form.proxy"),
            Self::Kubernetes => "Kubernetes",
            Self::CloudSql => "Cloud SQL",
        }
    }

    pub(crate) fn offered(self, target: Target) -> bool {
        match self {
            Self::Direct | Self::Ssh => true,
            Self::Ssm => target.takes_ssm_tunnel(),
            Self::Proxy => target.takes_proxy(),
            Self::Kubernetes => target.takes_k8s_tunnel(),
            Self::CloudSql => target.takes_cloud_sql(),
        }
    }

    fn of(config: &ConnectionConfig) -> Self {
        if config.ssm().is_some() {
            Self::Ssm
        } else if config.ssh().is_some() {
            Self::Ssh
        } else if config.proxy().is_some() {
            Self::Proxy
        } else if config.kubernetes().is_some() {
            Self::Kubernetes
        } else if config.cloud_sql().is_some() {
            Self::CloudSql
        } else {
            Self::Direct
        }
    }
}

impl ConnectionForm {
    pub(crate) fn target(&self) -> Target {
        Target {
            engine: self.engine,
            driver: self.driver,
        }
    }

    pub(crate) fn file_locations(&self) -> Vec<(&'static str, Target)> {
        let target = self.target();
        let mut choices = vec![(
            crate::i18n::t("connection_form.local"),
            Target::built_in(self.engine),
        )];
        if target.takes_ssh_file() {
            choices.push((
                "SSH",
                Target {
                    driver: Driver::SshFile,
                    ..target
                },
            ));
        }
        choices
    }

    pub(crate) fn ssh_file(&self) -> bool {
        self.driver == Driver::SshFile
    }

    pub(crate) fn temporary_database(&self, cx: &App) -> bool {
        self.target()
            .is_temporary_database(&self.path.read(cx).value())
    }

    pub(crate) fn file_hint(&self) -> Option<SharedString> {
        match self.driver {
            Driver::SshFile => {
                Some(crate::i18n::t("connection_form.uses_your_ssh_config_and_key_install").into())
            }
            _ => None,
        }
    }

    /// The first field the form draws for its target.
    pub(crate) fn lead_field(&self) -> Entity<InputState> {
        match self.target().fields() {
            Fields::Server => self.url.clone(),
            Fields::File if self.driver == Driver::SshFile => self.file_host.clone(),
            Fields::File => self.path.clone(),
            Fields::Account => self.account.clone(),
            Fields::Warehouse => self.host.clone(),
            Fields::ConnectionString => self.connection.clone(),
        }
    }

    pub(crate) fn active_transport(&self) -> Transport {
        if self.transport.offered(self.target()) {
            self.transport
        } else {
            Transport::Direct
        }
    }

    pub(crate) fn set_target(&mut self, target: Target) {
        // The plugin's tile picked again keeps the dialect already chosen
        // under it, which the tile itself would reset to Generic SQL.
        if matches!(target.driver, Driver::Plugin(_)) && target.driver == self.driver {
            return;
        }
        // Only when the field set actually changes: Postgres and MySQL show
        // the same fields, so a switch between them leaves focus where the
        // palette hands it back (the lead field). Only a change of field set
        // moves it, to the new set's first field.
        let previous = self.target();
        if (previous.fields() == Fields::Warehouse) != (target.fields() == Fields::Warehouse) {
            std::mem::swap(&mut self.password, &mut self.other_password);
        }
        if previous != target {
            self.creating_database = None;
        }
        self.engine = target.engine;
        self.driver = target.driver;
        if previous.fields() != target.fields()
            || (target.fields() == Fields::File && previous != target)
        {
            self.needs_focus = Some(if target.fields() == Fields::Server {
                self.host.clone()
            } else {
                self.lead_field()
            });
        }
        // Both belonged to the fields that just left the screen.
        self.error = None;
        self.test = None;
    }

    /// The SQL a plugin's connection is written in. A pass was for the
    /// dialect's own Read-only hold, so it no longer stands.
    pub(crate) fn set_dialect(&mut self, engine: Engine) {
        self.engine = engine;
        self.error = None;
        self.test = None;
    }

    /// Encryption follows the login: one signed with AWS credentials hands
    /// the server a session token and a signed request, so the default stops
    /// being a mode that does not check who the server is, and comes back
    /// with the login it suited. A mode the user picked stays theirs. Called
    /// however the mechanism came to change, the picker or the Options text.
    pub(crate) fn follow_aws_iam(&mut self, aws_iam: bool) {
        // `set_sslmode` moves the focus off a field it unmounts, which is
        // not where the keyboard is here.
        let focus = self.needs_focus.take();
        if aws_iam && !self.sslmode_picked && self.sslmode == SslMode::default() {
            self.sslmode_before_aws = Some(self.sslmode);
            self.set_sslmode(SslMode::VerifyFull);
        } else if !aws_iam && let Some(before) = self.sslmode_before_aws.take() {
            self.set_sslmode(before);
        }
        self.needs_focus = focus;
    }

    pub(crate) fn set_sslmode(&mut self, mode: SslMode) {
        if self.sslmode == mode {
            return;
        }
        // Stepping down from a verifying mode unmounts the certificate field,
        // and Disable the client certificate's, either of which may be the one
        // holding focus.
        if (self.sslmode.checks_certificate() && !mode.checks_certificate())
            || (mode == SslMode::Disable
                && (self.shows_client_certificate() || self.uses_oracle_wallet()))
        {
            self.needs_focus = Some(self.password.clone());
        }
        self.sslmode = mode;
        self.error = None;
        self.test = None;
    }

    pub(crate) fn new(
        config: Option<&ConnectionConfig>,
        window: &mut Window,
        cx: &mut Context<Workspace>,
    ) -> Self {
        let value = |value: Option<&str>| value.unwrap_or_default().to_string();
        let server = config.and_then(ConnectionConfig::server);
        let warehouse_config = match config {
            Some(ConnectionConfig::Databricks(config)) => Some(config),
            _ => None,
        };
        let account = match config {
            Some(ConnectionConfig::Snowflake(account)) => Some(account),
            _ => None,
        };
        let file = config.and_then(ConnectionConfig::file);
        let remote = match config {
            Some(ConnectionConfig::SshFile { host, path, .. }) => {
                Some((host.as_str(), path.as_str()))
            }
            _ => None,
        };
        let mongo = match config {
            Some(ConnectionConfig::MongoDb(mongo)) => Some(mongo),
            _ => None,
        };
        let external = match config {
            Some(ConnectionConfig::External(external)) => Some(external),
            _ => None,
        };

        let url = cx.new(|cx| {
            InputState::new(window, cx).placeholder(crate::i18n::t("form.url_placeholder"))
        });
        // The placeholder is the target's, written by `sync_placeholders`.
        let startup_script = cx.new(|cx| TextareaState::new(window, cx).auto_grow(3, 12));
        let name = cx.new(|cx| {
            InputState::new(window, cx).default_value(value(
                server
                    .map(|server| server.database.as_str())
                    .or_else(|| account.map(|account| account.database.as_str()))
                    .or_else(|| warehouse_config.map(|config| config.catalog.as_str()))
                    .or_else(|| file.map(file_stem)),
            ))
        });
        let path = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder("/path/to/app.sqlite")
                .default_value(value(file))
        });
        let file_host = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder(crate::i18n::t("connection_form.ssh_alias_or_user_host"))
                .default_value(value(remote.map(|(host, _)| host)))
        });
        let remote_path = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder("/absolute/path/on/server.db")
                .default_value(value(remote.map(|(_, path)| path)))
        });
        let connection = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder(crate::i18n::t("connection_form.dsn_or_connection_string"))
                .default_value(value(external.map(|external| external.connection.as_str())))
        });
        let engine = config.map(ConnectionConfig::engine).unwrap_or_default();
        let command = config.and_then(ConnectionConfig::password_command);
        let auto_host = config
            .is_none()
            .then(|| prefilled_host(Target::built_in(engine), false, false));
        let host = cx.new(|cx| {
            InputState::new(window, cx).default_value(auto_host.map_or_else(
                || {
                    value(
                        server
                            .map(|server| server.host.as_str())
                            .or_else(|| account.and_then(|account| account.host.as_deref()))
                            .or_else(|| warehouse_config.map(|config| config.host.as_str())),
                    )
                },
                str::to_string,
            ))
        });
        let port = cx.new(|cx| {
            InputState::new(window, cx).default_value(
                server
                    .and_then(|server| server.port)
                    .map(|port| port.to_string())
                    .unwrap_or_default(),
            )
        });
        let database = cx.new(|cx| {
            InputState::new(window, cx).default_value(value(
                server
                    .map(|server| server.database.as_str())
                    .or_else(|| account.map(|account| account.database.as_str()))
                    .or_else(|| warehouse_config.map(|config| config.catalog.as_str())),
            ))
        });
        let user = cx.new(|cx| {
            InputState::new(window, cx).default_value(value(
                server
                    .map(|server| server.user.as_str())
                    .or_else(|| account.map(|account| account.user.as_str()))
                    .or_else(|| external.map(|external| external.user.as_str())),
            ))
        });
        let password = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder(crate::i18n::t("connection_form.optional"))
                .default_value(value(config.and_then(ConnectionConfig::password)))
                .masked(true)
        });

        let other_password = cx.new(|cx| InputState::new(window, cx).masked(true));
        let password_command = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder(crate::i18n::t(
                    "connection_form.may_use_hostname_port_username",
                ))
                .default_value(value(command.map(|command| command.command.as_str())))
        });
        let password_expires = cx.new(|cx| {
            InputState::new(window, cx).placeholder("0").default_value(
                command
                    .map(|command| command.expires)
                    .filter(|seconds| *seconds > 0)
                    .map(|seconds| seconds.to_string())
                    .unwrap_or_default(),
            )
        });

        let root_certificate = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder(crate::i18n::t("connection_form.system_trust_store"))
                .default_value(value(
                    server.and_then(|server| server.root_certificate.as_deref()),
                ))
        });
        let mut path_input = |placeholder: &'static str, path: Option<&str>| {
            cx.new(|cx| {
                InputState::new(window, cx)
                    .placeholder(placeholder)
                    .default_value(value(path))
            })
        };
        let client_certificate = path_input(
            crate::i18n::t("connection_form.none"),
            server.and_then(|server| server.client_certificate.as_deref()),
        );
        let client_key = path_input(
            crate::i18n::t("connection_form.none"),
            server.and_then(|server| server.client_key.as_deref()),
        );
        let ssh = config.and_then(ConnectionConfig::ssh);
        let [ssh_host, ssh_port, ssh_user, ssh_identity_file, ssh_run_as] = ssh_fields(ssh);
        let mut input = |placeholder: &'static str, value: String| {
            cx.new(|cx| {
                InputState::new(window, cx)
                    .placeholder(placeholder)
                    .default_value(value)
            })
        };
        let ssm = config
            .and_then(ConnectionConfig::ssm)
            .cloned()
            .unwrap_or_default();
        let ssm_target = input(crate::i18n::t("connection_form.i_or_mi"), ssm.target);
        let ssm_profile = input(
            crate::i18n::t("connection_form.aws_default"),
            ssm.profile.unwrap_or_default(),
        );
        let ssm_region = input(
            crate::i18n::t("connection_form.aws_configured_region"),
            ssm.region.unwrap_or_default(),
        );
        let aws_profile = input(
            crate::i18n::t("connection_form.default_credential_chain"),
            value(mongo.map(|mongo| mongo.aws_profile.as_str())),
        );
        let aws_region = input(
            crate::i18n::t("connection_form.optional"),
            value(mongo.map(|mongo| mongo.aws_region.as_str())),
        );
        let ssm_aws_cli = input(
            crate::i18n::t("connection_form.aws_on_path"),
            ssm.aws_cli
                .map(|p| p.display().to_string())
                .unwrap_or_default(),
        );
        let ssm_plugin = input(
            crate::i18n::t("connection_form.session_manager_plugin_on_path"),
            ssm.session_manager_plugin
                .map(|p| p.display().to_string())
                .unwrap_or_default(),
        );
        let ssh_host = input(
            crate::i18n::t("connection_form.host_or_ssh_config_alias"),
            ssh_host,
        );
        let ssh_port = input("22", ssh_port);
        let ssh_user = input(crate::i18n::t("connection_form.optional"), ssh_user);
        let ssh_identity_file = input(
            crate::i18n::t("connection_form.ssh_agent"),
            ssh_identity_file,
        );
        let ssh_run_as = input(crate::i18n::t("connection_form.ssh_user"), ssh_run_as);
        let proxy = config.and_then(ConnectionConfig::proxy);
        let [proxy_host, proxy_port, proxy_user] = proxy_fields(proxy);
        let proxy_host = input(
            crate::i18n::t("connection_form.host_name_or_address"),
            proxy_host,
        );
        let proxy_port = input(crate::i18n::t("connection_form.required"), proxy_port);
        let proxy_user = input(crate::i18n::t("connection_form.optional"), proxy_user);
        let kubernetes = config
            .and_then(ConnectionConfig::kubernetes)
            .cloned()
            .unwrap_or_default();
        let k8s_resource_kind = kubernetes.resource_kind;
        let k8s_context = input(
            crate::i18n::t("connection_form.select_or_type_a_kube_context"),
            kubernetes.context,
        );
        let k8s_namespace = input(
            crate::i18n::t("connection_form.context_namespace"),
            kubernetes.namespace,
        );
        let k8s_resource = input(
            crate::i18n::t("connection_form.resource_name"),
            kubernetes.resource,
        );
        let k8s_port = input(
            crate::i18n::t("connection_form.required"),
            match kubernetes.remote_port {
                0 => String::new(),
                port => port.to_string(),
            },
        );
        let k8s_kubeconfig = input(
            crate::i18n::t("connection_form.default_kubeconfig_or_kube_config"),
            kubernetes
                .kubeconfig
                .as_ref()
                .map(|p| p.display().to_string())
                .unwrap_or_default(),
        );
        let k8s_kubectl = input(
            crate::i18n::t("connection_form.from_path"),
            kubernetes
                .kubectl
                .as_ref()
                .map(|p| p.display().to_string())
                .unwrap_or_default(),
        );
        let cloud_sql = config
            .and_then(ConnectionConfig::cloud_sql)
            .cloned()
            .unwrap_or_default();
        let path_text = |path: &Option<std::path::PathBuf>| {
            path.as_ref()
                .map(|p| p.display().to_string())
                .unwrap_or_default()
        };
        let cloud_sql_project = input(
            crate::i18n::t("connection_form.for_the_instance_list"),
            String::new(),
        );
        let cloud_sql_instance = input("project:region:instance", cloud_sql.instance.clone());
        let cloud_sql_ip = cloud_sql.ip_kind().unwrap_or_default();
        let cloud_sql_unknown_ip = cloud_sql.ip_kind().is_err().then(|| cloud_sql.ip.clone());
        let cloud_sql_proxy = input(
            crate::i18n::t("connection_form.from_path"),
            path_text(&cloud_sql.proxy),
        );
        let cloud_sql_gcloud = input(
            crate::i18n::t("connection_form.from_path"),
            path_text(&cloud_sql.gcloud),
        );
        let cloud_sql_credentials = input(
            crate::i18n::t("connection_form.application_default_credentials"),
            path_text(&cloud_sql.credentials_file),
        );
        let cloud_sql_impersonate = input(
            crate::i18n::t("connection_form.optional"),
            cloud_sql.impersonate.clone(),
        );
        let ssh_passphrase = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder(crate::i18n::t("connection_form.optional"))
                .default_value(value(ssh.map(|ssh| ssh.passphrase.as_str())))
                .masked(true)
        });
        let ssh_password = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder(crate::i18n::t("connection_form.optional"))
                .default_value(value(ssh.map(|ssh| ssh.password.as_str())))
                .masked(true)
        });
        let proxy_password = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder(crate::i18n::t("connection_form.optional"))
                .default_value(value(proxy.and_then(|proxy| proxy.password.as_deref())))
                .masked(true)
        });
        let account_name = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder(crate::i18n::t("connection_form.account_identifier"))
                .default_value(value(account.map(|account| account.account.as_str())))
        });
        let private_key = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder("/absolute/path/to/key.p8")
                .default_value(value(account.map(|account| account.private_key.as_str())))
        });
        let warehouse = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder(crate::i18n::t("connection_form.optional"))
                .default_value(value(
                    account
                        .and_then(|account| account.warehouse.as_deref())
                        .or_else(|| warehouse_config.map(|config| config.warehouse_id.as_str())),
                ))
        });
        let role = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder(crate::i18n::t("connection_form.optional"))
                .default_value(value(account.and_then(|account| account.role.as_deref())))
        });
        let options = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder("authSource=admin&replicaSet=rs0")
                .default_value(value(mongo.map(|mongo| mongo.options.as_str())))
        });
        let service = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder(crate::i18n::t("connection_form.optional"))
                .default_value(value(config.and_then(ConnectionConfig::service)))
        });
        let project_name = cx.new(|cx| {
            InputState::new(window, cx).placeholder(crate::i18n::t("connection_form.project_name"))
        });
        let time_zone = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder("UTC")
                .default_value(value(
                    server
                        .and_then(|server| server.time_zone.as_deref())
                        .or_else(|| external.and_then(|c| c.options.time_zone.as_deref())),
                ))
        });
        let properties = cx.new(|cx| {
            TextareaState::new(window, cx)
                .auto_grow(2, 8)
                .placeholder("application_name = billing")
        });
        if let Some(server) = server {
            let lines = server.properties.lines();
            properties.update(cx, |input, cx| input.set_value(lines, window, cx));
        }
        let statement_timeout = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder(crate::i18n::t("row_limit.no_limit"))
                .default_value(
                    config
                        .map(ConnectionConfig::statement_timeout)
                        .filter(|seconds| *seconds > 0)
                        .map(|seconds| seconds.to_string())
                        .unwrap_or_default(),
                )
        });

        for seconds in [&statement_timeout, &password_expires] {
            seconds.update(cx, |input, cx| input.set_text_align(TextAlign::Right, cx));
        }
        let keep_alive = cx.new(|cx| InputState::new(window, cx).placeholder("120"));
        keep_alive.update(cx, |input, cx| input.set_text_align(TextAlign::Right, cx));
        let idle_timeout = cx.new(|cx| InputState::new(window, cx).placeholder("30"));
        idle_timeout.update(cx, |input, cx| input.set_text_align(TextAlign::Right, cx));

        let mut subscriptions = vec![cx.subscribe_in(
            &url,
            window,
            |workspace, _, event: &InputEvent, window, cx| match event {
                InputEvent::Change => workspace.url_changed(window, cx),
                InputEvent::PressEnter { .. } => workspace.fill_from_url(window, cx),
                _ => {}
            },
        )];
        // The host is shared across engines. A paste can change it while the
        // warehouse credential is hidden in the inactive password slot.
        let mut previous_host = crate::db::databricks_host(&host.read(cx).value());
        subscriptions.push(
            cx.observe_in(&host, window, move |workspace, host, window, cx| {
                let current = crate::db::databricks_host(&host.read(cx).value());
                if previous_host == current {
                    return;
                }
                previous_host = current;
                if let Some(form) = &workspace.form {
                    let token = if form.target().fields() == Fields::Warehouse {
                        &form.password
                    } else {
                        &form.other_password
                    };
                    if !token.read(cx).unmask_value().is_empty() {
                        token.update(cx, |input, cx| input.set_value("", window, cx));
                    }
                }
            }),
        );
        // The header reads the display name, which does not change how the
        // connection opens and must keep any Test result.
        subscriptions.push(cx.subscribe(&name, |_, _, event: &InputEvent, cx| {
            if matches!(event, InputEvent::Change) {
                cx.notify();
            }
        }));
        // Every field that affects how DBDelve connects invalidates the last
        // Test result (and cancels an in-flight one by dropping it), and what
        // Save or Test last refused.
        for input in [
            &path,
            &file_host,
            &remote_path,
            &connection,
            &host,
            &port,
            &database,
            &user,
            &password,
            &other_password,
            &password_command,
            &password_expires,
            &root_certificate,
            &client_certificate,
            &client_key,
            &ssm_target,
            &ssm_profile,
            &ssm_region,
            &ssm_aws_cli,
            &ssm_plugin,
            &ssh_host,
            &ssh_port,
            &ssh_user,
            &ssh_password,
            &ssh_identity_file,
            &ssh_passphrase,
            &ssh_run_as,
            &proxy_host,
            &proxy_port,
            &proxy_user,
            &proxy_password,
            &k8s_context,
            &k8s_namespace,
            &k8s_resource,
            &k8s_port,
            &k8s_kubeconfig,
            &k8s_kubectl,
            &cloud_sql_instance,
            &cloud_sql_gcloud,
            &cloud_sql_proxy,
            &cloud_sql_credentials,
            &cloud_sql_impersonate,
            &account_name,
            &private_key,
            &warehouse,
            &role,
            &options,
            &aws_profile,
            &aws_region,
            &service,
            &statement_timeout,
            &time_zone,
            &keep_alive,
            &idle_timeout,
        ] {
            subscriptions.push(cx.subscribe(input, |workspace, _, event, cx| {
                edited(workspace, event, cx)
            }));
        }
        subscriptions.push(cx.subscribe(&properties, |workspace, _, event, cx| {
            edited(workspace, event, cx)
        }));
        fn edited(workspace: &mut Workspace, event: &InputEvent, cx: &mut Context<Workspace>) {
            if matches!(event, InputEvent::Change) {
                if let Some(form) = &mut workspace.form {
                    form.error = None;
                    form.test = None;
                }
                cx.notify();
            }
        }

        subscriptions.push(
            cx.subscribe(&options, |workspace, _, event: &InputEvent, cx| {
                if matches!(event, InputEvent::Change)
                    && let Some(form) = &mut workspace.form
                {
                    let aws_iam = form.uses_aws_iam(cx);
                    form.follow_aws_iam(aws_iam);
                    cx.notify();
                }
            }),
        );
        for input in [&ssm_aws_cli, &ssm_plugin] {
            subscriptions.push(cx.subscribe(input, |workspace, _, event: &InputEvent, cx| {
                if matches!(event, InputEvent::Change) {
                    if let Some(form) = &mut workspace.form {
                        form.ssm_dependencies = None;
                    }
                    cx.notify();
                }
            }));
        }
        let mut form = Self {
            return_palette: None,
            needs_focus: None,
            url,
            engine,
            driver: config.map_or(Driver::BuiltIn, |config| config.target().driver),
            name,
            color: None,
            mode: starting_mode(None),
            creating_database: None,
            path,
            file_host,
            remote_path,
            connection,
            host,
            port,
            database,
            user,
            password,
            other_password,
            password_command,
            password_expires,
            sslmode: server.map(|server| server.sslmode).unwrap_or_default(),
            root_certificate,
            client_certificate,
            client_key,
            transport: config.map(Transport::of).unwrap_or_default(),
            ssm_target,
            ssm_profile,
            ssm_region,
            ssm_aws_cli,
            ssm_plugin,
            ssm_advanced: false,
            ssm_checking: false,
            ssm_dependencies: None,
            ssh_host,
            ssh_port,
            ssh_user,
            ssh_password,
            ssh_identity_file,
            ssh_passphrase,
            ssh_run_as,
            proxy_kind: proxy.map(|proxy| proxy.kind).unwrap_or_default(),
            proxy_host,
            proxy_port,
            proxy_user,
            proxy_password,
            k8s_context,
            k8s_namespace,
            k8s_namespace_hint: crate::i18n::t("connection_form.context_namespace").into(),
            k8s_resource_kind,
            k8s_resource,
            k8s_port,
            k8s_kubeconfig,
            k8s_kubectl,
            k8s_advanced: false,
            k8s_contexts: None,
            k8s_namespaces: None,
            k8s_resources: None,
            cloud_sql_project,
            cloud_sql_instance,
            cloud_sql_ip,
            cloud_sql_unknown_ip,
            cloud_sql_proxy,
            cloud_sql_gcloud,
            cloud_sql_credentials,
            cloud_sql_impersonate,
            cloud_sql_advanced: false,
            cloud_sql_instances: None,
            account: account_name,
            private_key,
            warehouse,
            role,
            options,
            service,
            srv: mongo.is_some_and(|mongo| mongo.srv),
            login_database: mongo.and_then(|mongo| mongo.login_database.clone()),
            only_database: false,
            aws_profile,
            aws_region,
            aws_profiles: None,
            aws_profiles_loading: false,
            options_before_aws: None,
            sslmode_before_aws: None,
            // A profile saved as an AWS IAM login was saved with its mode.
            sslmode_picked: mongo.is_some_and(MongoConfig::signs_with_aws),
            time_zone,
            properties,
            statement_timeout,
            keep_alive,
            idle_timeout,
            auto_reconnect: false,
            depth: Depth::default(),
            startup_script,
            error: None,
            test: None,
            notice: None,
            editing: None,
            saved_workspace: None,
            saved: [None; 4],
            removing: [false; 4],
            project: None,
            naming_project: false,
            project_name,
            opened: Instant::now(),
            backdrop_shown: false,
            placeholders_for: None,
            last_url: SharedString::default(),
            auto_name: String::new(),
            auto_host,
            auto_password_command: None,
            opened_preset_command: None,
            expiries: Vec::new(),
            seen_command: String::new(),
            shortcuts: Shortcuts::default(),
            folds: BTreeMap::new(),
            _subscriptions: subscriptions,
        };
        // The form is the whole window while it is open, and a window with
        // nothing focused has no dispatch path -- every binding is dead until
        // a field is clicked. So the field the user is meant to start in asks
        // for focus the moment it is mounted.
        form.needs_focus = Some(form.lead_field());
        if form.holds_unedited_preset(cx) {
            form.opened_preset_command = form.typed_password_command(cx);
        }
        form
    }

    /// The same form, pointed at a profile that already exists.
    ///
    /// Its name is the profile's own rather than the database name a fresh form
    /// falls back to, and the secrets start blank: what the Keychain holds is
    /// never read back onto the screen, so leaving one alone keeps it. Which
    /// are saved arrives later, by [`Self::show_saved`].
    pub(crate) fn editing(
        profile: &Profile,
        window: &mut Window,
        cx: &mut Context<Workspace>,
    ) -> Self {
        let mut form = Self::new(Some(&profile.config), window, cx);
        form.editing = Some(profile.id.clone());
        if let ConnectionConfig::Databricks(config) = &profile.config {
            form.saved_workspace = Some(crate::db::databricks_host(&config.host));
        }
        form.color = profile.color;
        form.auto_reconnect = profile.behaviour.auto_reconnect;
        form.depth = profile.behaviour.depth;
        form.startup_script.update(cx, |input, cx| {
            input.set_value(profile.behaviour.startup_script.clone(), window, cx);
        });
        form.keep_alive.update(cx, |input, cx| {
            input.set_value(
                profile
                    .behaviour
                    .keep_alive
                    .map(|seconds| seconds.to_string())
                    .unwrap_or_default(),
                window,
                cx,
            );
        });
        form.idle_timeout.update(cx, |input, cx| {
            input.set_value(
                profile
                    .behaviour
                    .idle_timeout
                    .map(|minutes| minutes.to_string())
                    .unwrap_or_default(),
                window,
                cx,
            );
        });
        // No `form.mode` here: the mode dropdown draws only on a fresh form and
        // `save_profile` has no mode to take, so copying it in was a write
        // nothing ever read. The titlebar picker is where an existing
        // connection's mode changes.
        form.name.update(cx, |name, cx| {
            name.set_value(profile.name.clone(), window, cx);
        });
        form.auto_name = default_profile_name(&profile.config);
        for secret in [
            &form.password,
            &form.ssh_password,
            &form.ssh_passphrase,
            &form.proxy_password,
        ] {
            secret.update(cx, |secret, cx| {
                secret.set_value("", window, cx);
            });
        }
        form
    }

    pub(crate) fn secret_input(&self, field: SecretField) -> &Entity<InputState> {
        match field {
            SecretField::Password => &self.password,
            SecretField::SshPassphrase => &self.ssh_passphrase,
            SecretField::SshPassword => &self.ssh_password,
            SecretField::ProxyPassword => &self.proxy_password,
        }
    }

    /// Takes in which secrets the Keychain holds for the profile being
    /// edited, as `saved_secrets` read it: whether each is saved, never what
    /// it is, so nothing saved can be revealed from the form.
    pub(crate) fn show_saved(
        &mut self,
        saved: [Option<bool>; 4],
        window: &mut Window,
        cx: &mut App,
    ) {
        self.saved = saved;
        self.sync_placeholders(window, cx);
    }

    /// A password and a warehouse token have distinct Keychain entries.
    fn saved_for_target(&self, field: SecretField, cx: &App) -> Option<bool> {
        if field == SecretField::Password {
            if self.target().fields() == Fields::Warehouse {
                let host = crate::db::databricks_host(&self.host.read(cx).value());
                if self.saved_workspace.as_ref() != Some(&host) {
                    return Some(false);
                }
            } else if self.saved_workspace.is_some() {
                return Some(false);
            }
        }
        self.saved[field as usize]
    }

    /// Whether `field` offers to remove its saved secret: one is saved and
    /// nothing is typed over it, which would replace it anyway.
    pub(crate) fn offers_removal(&self, field: SecretField, cx: &App) -> bool {
        self.saved_for_target(field, cx) == Some(true)
            && self.secret_input(field).read(cx).unmask_value().is_empty()
    }

    pub(crate) fn is_removing(&self, field: SecretField) -> bool {
        self.removing[field as usize]
    }

    pub(crate) fn toggle_removing(
        &mut self,
        field: SecretField,
        window: &mut Window,
        cx: &mut App,
    ) {
        self.removing[field as usize] ^= true;
        // A Test passed or running with the saved secret no longer says
        // anything about the credentials a save would keep.
        self.error = None;
        self.test = None;
        self.sync_placeholders(window, cx);
    }

    /// The saved secrets saving the form removes: marked, and not typed
    /// over, which saves the typed one instead.
    pub(crate) fn removed(&self, cx: &App) -> Vec<SecretField> {
        SecretField::ALL
            .into_iter()
            .filter(|field| self.is_removing(*field) && self.offers_removal(*field, cx))
            .collect()
    }

    /// Seeded from `profile` but never bound to it: no `editing` id, so saving
    /// creates a new profile. Unlike `editing`, the password, the key
    /// passphrase and the proxy password are prefilled, because a duplicate
    /// has no Keychain entry of its own to fall back to. The SSH password is
    /// not: a duplicate is usually made to point elsewhere, and a prefilled
    /// one would follow the copy to whatever SSH host it is given.
    pub(crate) fn duplicating(
        profile: &Profile,
        name: String,
        [password, passphrase, proxy_password]: [Option<String>; 3],
        window: &mut Window,
        cx: &mut Context<Workspace>,
    ) -> Self {
        let mut config = profile.config.clone();
        if let ConnectionConfig::Databricks(warehouse) = &mut config {
            // A copy can be pointed at another workspace.
            warehouse.token.clear();
        } else if let Some(password) = password
            && let Some(slot) = config.password_mut()
        {
            *slot = password;
        }
        if let Some(ssh) = config.ssh_mut() {
            if let Some(passphrase) = passphrase {
                ssh.passphrase = passphrase;
            }
            // A connected profile's config may hold it, filled in at connect.
            ssh.password.clear();
        }
        if let Some(password) = proxy_password
            && let Some(proxy) = config.proxy_mut()
        {
            proxy.password = Some(password);
        }
        let mut form = Self::new(Some(&config), window, cx);
        form.color = profile.color;
        form.auto_reconnect = profile.behaviour.auto_reconnect;
        form.depth = profile.behaviour.depth;
        form.startup_script.update(cx, |input, cx| {
            input.set_value(profile.behaviour.startup_script.clone(), window, cx);
        });
        form.keep_alive.update(cx, |input, cx| {
            input.set_value(
                profile
                    .behaviour
                    .keep_alive
                    .map(|seconds| seconds.to_string())
                    .unwrap_or_default(),
                window,
                cx,
            );
        });
        form.idle_timeout.update(cx, |input, cx| {
            input.set_value(
                profile
                    .behaviour
                    .idle_timeout
                    .map(|minutes| minutes.to_string())
                    .unwrap_or_default(),
                window,
                cx,
            );
        });
        form.mode = starting_mode(Some(profile.mode));
        form.shortcuts = profile.shortcuts.duplicated();
        form.folds = profile.folds.clone();
        form.name.update(cx, |input, cx| {
            input.set_value(name, window, cx);
        });
        form.auto_name = default_profile_name(&config);
        form
    }

    /// Whether the form offers to list only the database it names. Only while
    /// creating: a saved profile's list is Filter Databases' to change.
    pub(crate) fn offers_only_database(&self) -> bool {
        self.editing.is_none() && self.target().levels() != Levels::Flat
    }

    /// The one database the new profile lists, spelled as the server lists it.
    /// Asked of `config` rather than the field, which can hold text left from
    /// an engine that had one. None for a name no entry can list
    /// alone.
    pub(crate) fn only_database(&self, config: &ConnectionConfig) -> Option<String> {
        let named = config.database().is_some_and(|name| !name.is_empty())
            && config.target().levels() != Levels::Flat;
        (self.only_database && named)
            .then(|| config.database_name())
            .flatten()
            .filter(|name| lists_only_itself(name))
    }

    /// What the profile does with its connection, as the form has it. Applied
    /// by `Workspace::set_behaviour` after the profile is saved.
    pub(crate) fn behaviour(&self, cx: &App) -> Result<Behaviour, String> {
        Ok(Behaviour {
            auto_reconnect: self.target().can_auto_reconnect() && self.auto_reconnect,
            depth: self.depth,
            startup_script: match self.target().takes_startup_script() {
                true => self.startup_script.read(cx).value().to_string(),
                false => String::new(),
            },
            keep_alive: typed_keep_alive(self.target(), &self.keep_alive.read(cx).value())?,
            // Not read for a DuckDB in memory, whose tables close with it:
            // text left in the row from a file is neither kept nor refused.
            idle_timeout: match self.temporary_database(cx) {
                true => None,
                false => typed_idle_timeout(&self.idle_timeout.read(cx).value())?,
            },
        })
    }

    pub(crate) fn config(&self, cx: &App) -> Result<(String, ConnectionConfig), String> {
        let read = |input: &Entity<InputState>| input.read(cx).value().trim().to_string();
        if let Driver::Plugin(plugin) = self.driver {
            return self.named(ConnectionConfig::External(self.external(plugin, cx)?), cx);
        }
        let statement_timeout = self.statement_timeout(cx)?;
        if self.driver == Driver::SshFile {
            let config = ConnectionConfig::ssh_file(
                self.engine,
                read(&self.file_host),
                self.remote_path.read(cx).value().to_string(),
                statement_timeout,
            )?;
            return self.named(config, cx);
        }
        let file = || match read(&self.path) {
            path if path.is_empty() => {
                Err(crate::i18n::t("connection_form.database_file_is_required").to_string())
            }
            path => Ok(path),
        };
        let config = match self.engine {
            Engine::Sqlite => ConnectionConfig::Sqlite {
                path: file()?,
                statement_timeout,
            },
            Engine::Turso => ConnectionConfig::Turso {
                path: file()?,
                statement_timeout,
            },
            // No file is a database in memory, which is what a profile for
            // reading CSV and Parquet files wants.
            Engine::DuckDb => ConnectionConfig::duckdb(read(&self.path), statement_timeout),
            // A blank username signs in as the system login, as psql does.
            Engine::Postgres => ConnectionConfig::Postgres(PostgresConfig {
                server: self.server_requiring_username(false, cx)?,
                service: self.typed_service(cx),
            }),
            Engine::MySql => ConnectionConfig::MySql(self.server(cx)?),
            Engine::MariaDb => ConnectionConfig::MariaDb(self.server(cx)?),
            Engine::SqlServer => ConnectionConfig::SqlServer(self.server(cx)?),
            Engine::Oracle => ConnectionConfig::Oracle(self.server(cx)?),
            // A blank username sends none, and the server signs in `default`.
            Engine::ClickHouse => {
                ConnectionConfig::ClickHouse(self.server_requiring_username(false, cx)?)
            }
            Engine::Snowflake => ConnectionConfig::Snowflake(self.account(cx)?),
            Engine::Databricks => {
                let config = crate::db::DatabricksConfig {
                    host: crate::db::databricks_host(&read(&self.host)),
                    warehouse_id: read(&self.warehouse),
                    catalog: read(&self.database),
                    token: self.password.read(cx).unmask_value().to_string(),
                    // As on other engines, the titlebar picks the active schema.
                    schema: None,
                    statement_timeout,
                };
                config.validate_target().map_err(|error| error.message)?;
                if config.token.is_empty() && self.saved_workspace.as_ref() != Some(&config.host) {
                    return Err(crate::i18n::t(
                        "connection_form.enter_an_access_token_for_this_databricks",
                    )
                    .into());
                }
                ConnectionConfig::Databricks(config)
            }
            Engine::MongoDb => {
                let mut server = self.server_requiring_username(false, cx)?;
                // Hidden while SRV is on, so whatever it held is not asked for.
                if self.srv {
                    server.port = None;
                }
                // User and Password are hidden under AWS IAM and not asked
                // for either: a password left in them, or one saved earlier,
                // would otherwise be sent as an AWS secret key. The fields
                // keep what they held, and the saved password is not removed.
                let aws_iam = self.uses_aws_iam(cx);
                let options = read(&self.options);
                if let Some(secret) = crate::db::aws_secret_in(&options) {
                    return Err(secret);
                }
                if aws_iam && server.sslmode == SslMode::Disable {
                    return Err(crate::db::AWS_NEEDS_TLS.into());
                }
                if aws_iam {
                    server.user.clear();
                    server.password.clear();
                }
                // Kept only where they are consulted, as a root certificate is.
                let aws = |input: &Entity<InputState>| match aws_iam {
                    true => read(input),
                    false => String::new(),
                };
                ConnectionConfig::MongoDb(MongoConfig {
                    server,
                    srv: self.srv,
                    login_database: self.login_database.clone(),
                    options,
                    aws_profile: aws(&self.aws_profile),
                    aws_region: aws(&self.aws_region),
                })
            }
            // An ACL user and a password are both optional: a server with
            // neither configured takes any connection.
            Engine::Redis => ConnectionConfig::Redis(self.server_requiring_username(false, cx)?),
            engine @ Engine::Generic => {
                return Err(crate::db::no_driver_refusal(engine));
            }
        };
        self.named(config, cx)
    }

    fn named(
        &self,
        config: ConnectionConfig,
        cx: &App,
    ) -> Result<(String, ConnectionConfig), String> {
        let name = match self.name.read(cx).value().trim() {
            "" => default_profile_name(&config),
            name => name.to_string(),
        };
        if name.is_empty() {
            return Err(crate::i18n::t("connection_form.display_name_is_required").into());
        }
        Ok((name, config))
    }

    fn external(&self, plugin: &'static Plugin, cx: &App) -> Result<ExternalConfig, String> {
        let read = |input: &Entity<InputState>| input.read(cx).value().trim().to_string();
        let (password, password_command) = login(
            self.password.read(cx).unmask_value().to_string(),
            self.typed_password_command(cx),
            self.password_expires.read(cx).value().trim(),
        )?;
        checked_external(ExternalConfig {
            options: crate::db::OdbcOptions {
                password_command,
                time_zone: typed_time_zone(self.target(), &read(&self.time_zone))?,
                ..Default::default()
            },
            plugin,
            speaks: self.engine,
            connection: read(&self.connection),
            user: read(&self.user),
            password,
            statement_timeout: self.statement_timeout(cx)?,
            ssm: self.ssm_tunnel(cx)?,
            proxy: self.proxy_tunnel(cx)?,
            kubernetes: self.k8s_tunnel(cx)?,
            ssh: self.ssh_tunnel(cx)?,
        })
    }

    fn ssm_tunnel(&self, cx: &App) -> Result<Option<SsmTunnel>, String> {
        if self.active_transport() != Transport::Ssm {
            return Ok(None);
        }
        let read = |field: &Entity<InputState>| field.read(cx).value().trim().to_owned();
        let optional = |field: &Entity<InputState>| {
            let s = read(field);
            (!s.is_empty()).then_some(s)
        };
        let config = SsmTunnel {
            target: read(&self.ssm_target),
            profile: optional(&self.ssm_profile),
            region: optional(&self.ssm_region),
            aws_cli: optional(&self.ssm_aws_cli).map(Into::into),
            session_manager_plugin: optional(&self.ssm_plugin).map(Into::into),
            ..Default::default()
        };
        config.validate()?;
        Ok(Some(config))
    }

    fn ssh_tunnel(&self, cx: &App) -> Result<Option<SshTunnel>, String> {
        let read = |input: &Entity<InputState>| input.read(cx).value().trim().to_string();
        let tunnel = ssh_tunnel(
            self.active_transport() == Transport::Ssh,
            self.target().reaches_socket_over_ssh(),
            [
                read(&self.ssh_host),
                read(&self.ssh_port),
                read(&self.ssh_user),
                read(&self.ssh_identity_file),
                read(&self.ssh_run_as),
            ],
        )?;
        // Untrimmed, as the password is: a space can be part of any of them.
        Ok(tunnel.map(|ssh| SshTunnel {
            passphrase: self.ssh_passphrase.read(cx).unmask_value().to_string(),
            password: self.ssh_password.read(cx).unmask_value().to_string(),
            ..ssh
        }))
    }

    fn proxy_tunnel(&self, cx: &App) -> Result<Option<Proxy>, String> {
        let read = |input: &Entity<InputState>| input.read(cx).value().trim().to_string();
        proxy_tunnel(
            self.active_transport() == Transport::Proxy,
            self.proxy_kind,
            [
                read(&self.proxy_host),
                read(&self.proxy_port),
                read(&self.proxy_user),
            ],
            // Untrimmed, as the password is.
            self.proxy_password.read(cx).unmask_value().to_string(),
        )
    }

    pub(crate) fn k8s_tools_key(&self, cx: &App) -> K8sToolsKey {
        (
            self.k8s_kubeconfig.read(cx).value().trim().to_string(),
            self.k8s_kubectl.read(cx).value().trim().to_string(),
        )
    }

    pub(crate) fn k8s_namespace_key(&self, cx: &App) -> Option<K8sNamespaceKey> {
        let context = self.k8s_context.read(cx).value().trim().to_string();
        if context.is_empty() {
            return None;
        }
        let (kubeconfig, kubectl) = self.k8s_tools_key(cx);
        Some((kubeconfig, kubectl, context))
    }

    pub(crate) fn k8s_resource_key(&self, cx: &App) -> Option<K8sResourceKey> {
        let (kubeconfig, kubectl, context) = self.k8s_namespace_key(cx)?;
        let namespace = self.effective_k8s_namespace(cx)?;
        Some((
            kubeconfig,
            kubectl,
            context,
            namespace,
            self.k8s_resource_kind,
        ))
    }

    pub(crate) fn k8s_contexts_state(
        &self,
        cx: &App,
    ) -> Option<&K8sDiscovery<k8s::KubeConfigSummary>> {
        let key = self.k8s_tools_key(cx);
        self.k8s_contexts
            .as_ref()
            .filter(|cache| cache.key == key)
            .map(|cache| &cache.state)
    }

    pub(crate) fn k8s_namespaces_state(&self, cx: &App) -> Option<&K8sDiscovery<Vec<String>>> {
        let key = self.k8s_namespace_key(cx)?;
        self.k8s_namespaces
            .as_ref()
            .filter(|cache| cache.key == key)
            .map(|cache| &cache.state)
    }

    pub(crate) fn k8s_resources_state(
        &self,
        cx: &App,
    ) -> Option<&K8sDiscovery<Vec<k8s::K8sResource>>> {
        let key = self.k8s_resource_key(cx)?;
        self.k8s_resources
            .as_ref()
            .filter(|cache| cache.key == key)
            .map(|cache| &cache.state)
    }

    // Only explicit overrides belong in the input. A blank follows the current context.
    pub(crate) fn k8s_default_namespace(&self, cx: &App) -> Option<&str> {
        let context = self.k8s_context.read(cx).value();
        let Some(K8sDiscovery::Loaded(summary)) = self.k8s_contexts_state(cx) else {
            return None;
        };
        summary
            .contexts
            .iter()
            .find(|ctx| ctx.name == context.trim())
            .map(|ctx| ctx.namespace.as_deref().unwrap_or("default"))
    }

    pub(crate) fn effective_k8s_namespace(&self, cx: &App) -> Option<String> {
        let namespace = self.k8s_namespace.read(cx).value();
        if namespace.trim().is_empty() {
            self.k8s_default_namespace(cx).map(str::to_owned)
        } else {
            Some(namespace.trim().to_owned())
        }
    }

    pub(crate) fn k8s_exposed_ports(&self, cx: &App) -> Vec<k8s::K8sPort> {
        let name = self.k8s_resource.read(cx).value();
        let name = name.trim();
        if name.is_empty() {
            return Vec::new();
        }
        let Some(K8sDiscovery::Loaded(resources)) = self.k8s_resources_state(cx) else {
            return Vec::new();
        };
        resources
            .iter()
            .find(|resource| resource.name == name)
            .map(|resource| resource.ports.clone())
            .unwrap_or_default()
    }

    fn cloud_sql_tunnel(&self, cx: &App) -> Result<Option<CloudSqlTunnel>, String> {
        if self.active_transport() != Transport::CloudSql {
            return Ok(None);
        }
        let read = |field: &Entity<InputState>| field.read(cx).value().trim().to_owned();
        let optional = |field: &Entity<InputState>| {
            let value = read(field);
            (!value.is_empty()).then_some(value.into())
        };
        let config = CloudSqlTunnel {
            instance: read(&self.cloud_sql_instance),
            ip: match (&self.cloud_sql_unknown_ip, self.cloud_sql_ip) {
                (Some(unknown), _) => unknown.clone(),
                (None, CloudSqlIp::Public) => String::new(),
                (None, ip) => ip.slug().to_string(),
            },
            proxy: optional(&self.cloud_sql_proxy),
            gcloud: optional(&self.cloud_sql_gcloud),
            credentials_file: optional(&self.cloud_sql_credentials),
            impersonate: read(&self.cloud_sql_impersonate),
        };
        config.validate()?;
        Ok(Some(config))
    }

    /// The gcloud path and project an instance list would be fetched for.
    pub(crate) fn cloud_sql_list_key(&self, cx: &App) -> (String, String) {
        (
            self.cloud_sql_gcloud.read(cx).value().trim().to_string(),
            self.cloud_sql_project.read(cx).value().trim().to_string(),
        )
    }

    fn k8s_tunnel(&self, cx: &App) -> Result<Option<K8sTunnel>, String> {
        if self.active_transport() != Transport::Kubernetes {
            return Ok(None);
        }
        let read = |field: &Entity<InputState>| field.read(cx).value().trim().to_owned();
        let optional = |field: &Entity<InputState>| {
            let value = read(field);
            (!value.is_empty()).then_some(value.into())
        };
        let remote_port = parse_port(
            crate::i18n::t("connection_form.container_port"),
            &read(&self.k8s_port),
        )?
        .ok_or_else(|| crate::i18n::t("connection_form.container_port_is_required").to_string())?;
        let config = K8sTunnel {
            context: read(&self.k8s_context),
            namespace: self.effective_k8s_namespace(cx).ok_or(crate::i18n::t(
                "connection_form.enter_a_namespace_or_wait_for_the",
            ))?,
            resource_kind: self.k8s_resource_kind,
            resource: read(&self.k8s_resource),
            remote_port,
            kubeconfig: optional(&self.k8s_kubeconfig),
            kubectl: optional(&self.k8s_kubectl),
        };
        config.validate()?;
        Ok(Some(config))
    }

    /// What the tunnel will do to the connection string, while it is on and
    /// the string has been started.
    pub(crate) fn tunnel_line(&self, cx: &App) -> Option<Result<String, String>> {
        let connection = self.connection.read(cx).value();
        let connection = connection.trim();
        if self.active_transport() == Transport::Direct || connection.is_empty() {
            return None;
        }
        if self.active_transport() == Transport::Kubernetes {
            return Some(
                odbc_string::endpoint(connection)
                    .map(|endpoint| {
                        let keys = endpoint_keys_phrase(&endpoint.keys);
                        crate::i18n::tf(
                            "connection_form.pointed_at_the_kubernetes_port_forward_when",
                            &[("keys", &keys)],
                        )
                    })
                    .map_err(|refusal| refusal.0),
            );
        }
        Some(tunnel_line(connection))
    }

    /// The placeholders that say what a blank field means, which is the
    /// engine's to say: its port, whether it asks for a user, what it names
    /// a connection after, unless a service answers for the blank instead.
    /// Written whenever any of that has changed since, along with a new
    /// form's Host while it still holds the one the app wrote.
    pub(crate) fn sync_placeholders(&mut self, window: &mut Window, cx: &mut App) {
        self.follow_password_preset(window, cx);
        if self
            .auto_host
            .is_some_and(|written| self.host.read(cx).value().trim() != written)
        {
            self.auto_host = None;
        }
        if self.active_transport() == Transport::Kubernetes {
            let hint = self
                .k8s_default_namespace(cx)
                .unwrap_or(crate::i18n::t("connection_form.context_namespace"));
            if hint != self.k8s_namespace_hint {
                self.k8s_namespace_hint = hint.to_owned();
                self.k8s_namespace.update(cx, |input, cx| {
                    input.set_placeholder(self.k8s_namespace_hint.clone(), window, cx)
                });
            }
        }
        let beside_a_service = self.typed_service(cx).is_some();
        let root_certificate = if self.uses_oracle_wallet() {
            crate::i18n::t("connection_form.directory_containing_ewallet_pem")
        } else {
            root_certificate_placeholder(self.sslmode, beside_a_service)
        };
        let from_command = self.typed_password_command(cx).is_some();
        let secrets = SecretField::ALL.map(|field| {
            let at = field as usize;
            match self.saved_for_target(field, cx) {
                _ if field == SecretField::Password && from_command => {
                    password_placeholder(true, true)
                }
                Some(true) if self.removing[at] => {
                    crate::i18n::t("connection_form.removed_on_save")
                }
                Some(true) => crate::i18n::t("connection_form.saved"),
                Some(false)
                    if field == SecretField::Password
                        && self.target().fields() == Fields::Warehouse =>
                {
                    crate::i18n::t("connection_form.required")
                }
                // Nothing saved, so a blank keeps nothing.
                Some(false) => password_placeholder(false, false),
                None => password_placeholder(false, self.editing.is_some()),
            }
        });
        let srv_name = self.host_is_srv_name();
        let preset_user = self
            .current_password_preset(cx)
            .and_then(|preset| self.target().preset_user(preset))
            .filter(|_| !beside_a_service);
        let written = (
            self.target(),
            beside_a_service,
            root_certificate,
            secrets,
            srv_name,
            preset_user,
        );
        let host = prefilled_host(self.target(), beside_a_service, srv_name);
        if let Some(written_host) = self.auto_host
            && written_host != host
            && self.host.read(cx).value().trim() == written_host
        {
            self.auto_host = Some(host);
            self.host
                .update(cx, |input, cx| input.set_value(host, window, cx));
        }
        if self.placeholders_for == Some(written) {
            return;
        }
        self.placeholders_for = Some(written);
        let blank = if beside_a_service {
            from_the_service(placeholders(self.target()))
        } else if self.target().fields() == Fields::Server {
            Placeholders {
                host: crate::i18n::t("connection_form.required"),
                ..placeholders(self.target())
            }
        } else {
            placeholders(self.target())
        };
        let client = if beside_a_service {
            service_hint()
        } else {
            crate::i18n::t("connection_form.none")
        };
        for (input, placeholder) in [
            (&self.root_certificate, SharedString::from(root_certificate)),
            (&self.client_certificate, client.into()),
            (&self.client_key, client.into()),
            (&self.password, secrets[0].into()),
            (
                &self.warehouse,
                if self.target().fields() == Fields::Warehouse {
                    crate::i18n::t("connection_form.required")
                } else {
                    crate::i18n::t("connection_form.optional")
                }
                .into(),
            ),
            (&self.ssh_passphrase, secrets[1].into()),
            (&self.ssh_password, secrets[2].into()),
            (&self.proxy_password, secrets[3].into()),
            (&self.name, SharedString::from(blank.name)),
            (&self.host, blank.host.into()),
            (&self.port, blank.port.into()),
            (&self.database, blank.database.into()),
            (&self.user, preset_user.unwrap_or(blank.user).into()),
            (&self.path, blank.path.into()),
        ] {
            input.update(cx, |input, cx| {
                input.set_placeholder(placeholder, window, cx)
            });
        }
        // A textarea, so not one of the inputs above.
        self.startup_script.update(cx, |input, cx| {
            input.set_placeholder(blank.startup_script, window, cx)
        });
    }

    /// The service typed, where the engine has one.
    pub(crate) fn typed_service(&self, cx: &App) -> Option<String> {
        Some(self.service.read(cx).value().trim().to_string())
            .filter(|service| self.target().takes_service() && !service.is_empty())
    }

    /// The command typed, where the target runs one.
    pub(crate) fn typed_password_command(&self, cx: &App) -> Option<String> {
        typed_command(self.target(), &self.password_command.read(cx).value())
    }

    /// The password commands on offer for the engine and tunnel picked.
    pub(crate) fn password_presets(&self) -> Vec<PasswordPreset> {
        self.target()
            .password_presets(self.active_transport() == Transport::CloudSql)
    }

    /// The preset on offer that the command typed is.
    pub(crate) fn current_password_preset(&self, cx: &App) -> Option<PasswordPreset> {
        let command = self.typed_password_command(cx)?;
        PasswordPreset::of(&command).filter(|preset| self.password_presets().contains(preset))
    }

    /// What a preset's command takes from the form. A tunnel's own fields
    /// only while it is picked: under another they are out of sight.
    fn preset_inputs(&self, cx: &App) -> PresetInputs {
        let read = |field: &Entity<InputState>| field.read(cx).value().trim().to_string();
        let under = |transport: Transport, field: &Entity<InputState>| match self.active_transport()
            == transport
        {
            true => read(field),
            false => String::new(),
        };
        PresetInputs {
            host: read(&self.host),
            gcloud: under(Transport::CloudSql, &self.cloud_sql_gcloud),
            aws: under(Transport::Ssm, &self.ssm_aws_cli),
            aws_profile: under(Transport::Ssm, &self.ssm_profile),
            aws_region: under(Transport::Ssm, &self.ssm_region),
        }
    }

    /// Fills in `preset`'s command and expiry over what the fields hold.
    pub(crate) fn apply_password_preset(
        &mut self,
        preset: PasswordPreset,
        window: &mut Window,
        cx: &mut App,
    ) {
        self.test = None;
        self.error = None;
        let filled = match preset.command(&self.preset_inputs(cx)) {
            Ok(filled) => filled,
            Err(error) => {
                self.error = Some(error);
                return;
            }
        };
        let command = self.password_command.read(cx).value().to_string();
        let expires = self.password_expires.read(cx).value().to_string();
        self.remember_expiry(command, expires);
        self.remember_expiry(filled.command.clone(), filled.expires.to_string());
        self.seen_command = filled.command.clone();
        self.auto_password_command = Some(filled.command.clone());
        // `set_value` would clear the undo history, and with it the only way
        // back to a command of the user's own.
        self.password_command.update(cx, |input, cx| {
            input.replace_all(filled.command, window, cx)
        });
        self.password_expires.update(cx, |input, cx| {
            input.replace_all(filled.expires.to_string(), window, cx)
        });
        self.needs_focus = Some(match self.user.read(cx).value().trim().is_empty() {
            true => self.user.clone(),
            false => self.password_command.clone(),
        });
    }

    fn remember_expiry(&mut self, command: String, expires: String) {
        self.expiries.retain(|(known, _)| *known != command);
        self.expiries.push((command, expires));
    }

    /// Moves the expiry along when undo or redo swaps one command for another.
    /// The two fields undo apart, and a command would be left with the other's:
    /// the user's own reused for as long as a token, or a token past its end.
    /// An expiry changed since stays.
    fn sync_undone_expiry(&mut self, window: &mut Window, cx: &mut App) {
        let command = self.password_command.read(cx).value().to_string();
        if command == self.seen_command {
            return;
        }
        let left = std::mem::replace(&mut self.seen_command, command);
        let expiry = |command: &str| {
            self.expiries
                .iter()
                .find(|(known, _)| known == command)
                .map(|(_, expires)| expires.clone())
        };
        if let (Some(from), Some(to)) = (expiry(&left), expiry(&self.seen_command))
            && self.password_expires.read(cx).value() == from.as_str()
        {
            self.password_expires
                .update(cx, |input, cx| input.set_value(to, window, cx));
        }
    }

    /// Keeps a command a preset wrote in step with the fields it was made
    /// from, until the user edits it: a gcloud path or a host is as likely
    /// typed after the pick as before.
    fn follow_password_preset(&mut self, window: &mut Window, cx: &mut App) {
        self.sync_undone_expiry(window, cx);
        let Some(written) = &self.auto_password_command else {
            return;
        };
        if self.password_command.read(cx).value() != written.as_str() {
            self.auto_password_command = None;
            return;
        }
        let Some(filled) = self
            .current_password_preset(cx)
            .and_then(|preset| preset.command(&self.preset_inputs(cx)).ok())
            .filter(|filled| filled.command != *written)
        else {
            return;
        };
        self.remember_expiry(filled.command.clone(), filled.expires.to_string());
        self.seen_command = filled.command.clone();
        self.auto_password_command = Some(filled.command.clone());
        self.password_command.update(cx, |input, cx| {
            input.replace_all(filled.command, window, cx)
        });
        self.test = None;
    }

    /// Whether the command is exactly what a preset writes, now or when the
    /// form was opened on it, so nothing is lost with it that picking the
    /// preset does not bring back. One typed by hand to the same letters counts,
    /// and so does one out of sight on an engine that runs none: it is back
    /// with the next engine that does.
    pub(crate) fn holds_unedited_preset(&self, cx: &App) -> bool {
        let field = self.password_command.read(cx).value();
        let command = field.trim();
        [&self.auto_password_command, &self.opened_preset_command]
            .into_iter()
            .any(|written| written.as_deref() == Some(command))
            || PasswordPreset::of(command).is_some_and(|preset| {
                [self.preset_inputs(cx), PresetInputs::default()]
                    .iter()
                    .filter_map(|inputs| preset.command(inputs).ok())
                    .any(|filled| filled.command == command)
            })
    }

    /// What to know about a preset's command before it runs, for the lines
    /// under the field. Asked of the command alone: one kept over a switch of
    /// engine or tunnel still runs, on offer there or not.
    pub(crate) fn password_preset_notes(&self, cx: &App) -> Vec<String> {
        let Some(command) = self.typed_password_command(cx) else {
            return Vec::new();
        };
        let Some(preset) = PasswordPreset::of(&command) else {
            return Vec::new();
        };
        // Not offered there, but one typed for an ODBC driver may well work.
        if self.target().fields() == Fields::ConnectionString {
            return vec![
                "The token goes to whatever server answers, unless the connection string has \
                 the driver check its certificate."
                    .into(),
            ];
        }
        let mut notes = Vec::new();
        let offered = self.password_presets().contains(&preset);
        if !offered {
            notes.push(format!(
                "A {} token does not work with this engine and tunnel. Clear the command to sign \
                 in another way.",
                preset.label()
            ));
        }
        if offered && self.sslmode == SslMode::Disable && self.target().sends_tokens_only_over_tls()
        {
            notes.push(
                "This engine takes the token only over TLS: the login fails while Encryption is \
                 Disable."
                    .into(),
            );
        } else {
            notes.extend(self.unchecked_server_note(preset, cx));
        }
        if offered {
            let inputs = self.preset_inputs(cx);
            notes.extend(preset.signing_note(&command, &inputs.host));
            // Followed until now, so the user has no reason to look at it.
            if self.auto_password_command.as_deref() == Some(command.as_str())
                && let Err(error) = preset.command(&inputs)
            {
                notes.push(format!("{error} The command was left as it was."));
            }
        }
        notes
    }

    /// The warning that a token goes out before anything says who gets it.
    /// Quiet through the Cloud SQL tunnel alone, which dials the instance
    /// itself: any other ends at a hop that forwards to whatever answers.
    fn unchecked_server_note(&self, preset: PasswordPreset, cx: &App) -> Option<String> {
        let transport = self.active_transport();
        if transport == Transport::CloudSql {
            return None;
        }
        let pinned = self.sslmode == SslMode::VerifyCa
            && !self.root_certificate.read(cx).value().trim().is_empty();
        // Verify CA reads no name, so a CA that signs everyone's servers
        // leaves the question open.
        let shared_ca = preset == PasswordPreset::RdsIam;
        if self.sslmode == SslMode::VerifyFull {
            return None;
        }
        let checks_names =
            transport == Transport::Direct || self.target().checks_names_through_a_tunnel();
        // Cloud SQL has both kinds of CA, and the form cannot tell which the
        // file holds, so this also shows where all is well.
        if pinned && !shared_ca {
            let otherwise = if checks_names {
                "for it, choose Verify Full with the instance's DNS name as Host."
            } else {
                "the name that would tell them apart cannot be checked through a tunnel or proxy \
                 on this engine."
            };
            return Some(format!(
                "Verify CA is enough only with the instance's own CA. A shared CA signs every \
                 instance in the region: {otherwise}"
            ));
        }
        // The service may set either, which the form cannot see.
        if self.typed_service(cx).is_some() {
            return Some(
                "Unless the service checks the server's certificate against the cloud's CA, the \
                 token goes to whatever server answers."
                    .into(),
            );
        }
        let reaches = match self.sslmode {
            SslMode::VerifyCa if pinned => {
                "AWS's CA signs every RDS server, so Verify CA does not tell yours from another, \
                 and the token goes to whichever answers."
            }
            SslMode::VerifyCa => {
                "Verify CA without a Root certificate accepts any server with a publicly trusted \
                 certificate, and the token goes to it."
            }
            _ => "The token goes to whatever server answers.",
        };
        let advice = match (shared_ca, checks_names) {
            (false, true) => {
                "To check it first, choose Verify CA under Encryption with the instance's own CA \
                 as Root certificate, or Verify Full with a shared CA and the instance's DNS name \
                 as Host."
            }
            (false, false) => {
                "To check it first, choose Verify CA under Encryption, with the instance's own \
                 CA as Root certificate."
            }
            (true, true) => {
                "To check it first, choose Verify Full under Encryption, with AWS's CA as Root \
                 certificate."
            }
            (true, false) if pinned => {
                "The server's name cannot be checked through a tunnel or proxy on this engine."
            }
            (true, false) => {
                "Verify CA under Encryption, with AWS's CA as Root certificate, at least limits \
                 that to RDS servers."
            }
        };
        Some(format!("{reaches} {advice}"))
    }

    /// Whether the login is signed with credentials the AWS SDK resolves,
    /// which is read from the Options field and nowhere else: the Authentication picker writes
    /// the mechanism there, so a pasted URL and the picker cannot disagree.
    pub(crate) fn uses_aws_iam(&self, cx: &App) -> bool {
        self.target().takes_aws_iam() && crate::db::uses_aws_iam(&self.options.read(cx).value())
    }

    pub(crate) fn uses_oracle_wallet(&self) -> bool {
        self.driver == Driver::BuiltIn && self.engine == Engine::Oracle
    }

    /// Whether the root certificate field means anything for what is typed.
    pub(crate) fn shows_root_certificate(&self, cx: &App) -> bool {
        if self.uses_oracle_wallet() {
            self.sslmode != SslMode::Disable
        } else {
            consults_root_certificate(self.sslmode, self.typed_service(cx).as_deref())
        }
    }

    /// Whether the client certificate fields mean anything for what is typed.
    pub(crate) fn shows_client_certificate(&self) -> bool {
        self.target().takes_client_certificate() && self.sslmode != SslMode::Disable
    }

    /// What Encryption means for what is typed.
    pub(crate) fn encryption_explanation(&self, cx: &App) -> &'static str {
        if self.uses_oracle_wallet() {
            return match self.sslmode {
                SslMode::Disable => self.sslmode.explanation(),
                SslMode::Prefer => {
                    crate::i18n::t("connection_form.try_verified_tls_first_if_setup_fails")
                }
                SslMode::Require | SslMode::VerifyCa | SslMode::VerifyFull => {
                    crate::i18n::t("connection_form.require_tls_and_verify_the_server_certificate")
                }
            };
        }
        // An AWS IAM login is made over TLS or not at all.
        match (self.uses_aws_iam(cx), self.sslmode) {
            (true, SslMode::Disable) => {
                return crate::i18n::t("connection_form.never_encrypted_which_an_aws_iam_login");
            }
            (true, SslMode::Prefer) => return SslMode::Require.explanation(),
            _ => {}
        }
        encryption_explanation(self.sslmode, self.typed_service(cx).as_deref())
    }

    /// Where the form points, for the line under its title.
    pub(crate) fn summary(&self, cx: &App) -> Option<String> {
        let read = |input: &Entity<InputState>| input.read(cx).value().trim().to_string();
        if self.driver == Driver::SshFile {
            let host = read(&self.file_host);
            let path = self.remote_path.read(cx).value().to_string();
            return (!host.is_empty() || !path.is_empty()).then(|| format!("{host}:{path}"));
        }
        let transport = self.active_transport();
        let tunnel = match transport {
            Transport::Ssh => Some(read(&self.ssh_host)),
            Transport::Proxy => Some(read(&self.proxy_host)),
            Transport::Kubernetes => Some(read(&self.k8s_context)),
            Transport::Direct | Transport::Ssm | Transport::CloudSql => None,
        };
        let k8s_place = match transport {
            Transport::Kubernetes => Some(k8s::format_endpoint(
                self.effective_k8s_namespace(cx)
                    .as_deref()
                    .unwrap_or_default(),
                &read(&self.k8s_resource),
                &read(&self.k8s_port),
            )),
            Transport::CloudSql => Some(read(&self.cloud_sql_instance)),
            _ => None,
        };
        let service = self.typed_service(cx);
        summary(
            self.target(),
            self.srv,
            &Typed {
                connection: &read(&self.connection),
                host: &read(&self.host),
                port: &read(&self.port),
                database: &read(&self.database),
                // Hidden under AWS IAM, and not who the login is made as.
                user: &match self.uses_aws_iam(cx) {
                    true => String::new(),
                    false => read(&self.user),
                },
                path: &read(&self.path),
                account: &read(&self.account),
                service: service.as_deref(),
                tunnel: tunnel.as_deref(),
                k8s_place: k8s_place.as_deref(),
            },
        )
    }

    /// Blank is 0 is no limit, so a user who never had an opinion about it is
    /// not made to have one.
    pub(crate) fn statement_timeout(&self, cx: &App) -> Result<u32, String> {
        let value = self.statement_timeout.read(cx).value().trim().to_string();
        if value.is_empty() {
            return Ok(0);
        }
        value.parse().map_err(|_| {
            crate::i18n::t("connection_form.statement_timeout_must_be_a_whole_number").to_string()
        })
    }

    pub(crate) fn account(&self, cx: &App) -> Result<SnowflakeConfig, String> {
        let read = |input: &Entity<InputState>| input.read(cx).value().trim().to_string();
        let optional =
            |input: &Entity<InputState>| Some(read(input)).filter(|value| !value.is_empty());
        let account = crate::db::account_identifier(&read(&self.account));
        let user = read(&self.user);
        let private_key = read(&self.private_key);
        let database = read(&self.database);

        for (label, value) in [
            (crate::i18n::t("form.account"), &account),
            (crate::i18n::t("connection_form.username"), &user),
            (crate::i18n::t("connection_form.private_key"), &private_key),
            (crate::i18n::t("form.database"), &database),
        ] {
            if value.is_empty() {
                return Err(crate::i18n::tf(
                    "connection_form.is_required",
                    &[("label", &label)],
                ));
            }
        }
        // Absolute, because a relative one resolves against wherever the app
        // was launched from -- `/` for one opened from Finder -- and `~` is the
        // shell's to expand, not the file system's.
        if !private_key.starts_with('/') {
            return Err(
                crate::i18n::t("connection_form.private_key_must_be_an_absolute_path").into(),
            );
        }

        Ok(SnowflakeConfig {
            account,
            // Blank is the host the account implies, which is nearly always
            // the right one.
            host: optional(&self.host).map(|host| crate::db::normalize_host(&host)),
            user,
            private_key,
            database,
            warehouse: optional(&self.warehouse),
            role: optional(&self.role),
            statement_timeout: self.statement_timeout(cx)?,
            schema: None,
        })
    }

    /// Whether the host is an SRV name, which is looked up rather than
    /// connected to, so `localhost` can never stand for it.
    fn host_is_srv_name(&self) -> bool {
        self.srv && self.engine.resolves_srv()
    }

    pub(crate) fn server(&self, cx: &App) -> Result<ServerConfig, String> {
        self.server_requiring_username(true, cx)
    }

    /// A server may allow anonymous access. A named service can supply both fields.
    fn server_requiring_username(
        &self,
        require_username: bool,
        cx: &App,
    ) -> Result<ServerConfig, String> {
        let read = |input: &Entity<InputState>| input.read(cx).value().trim().to_string();
        let kubernetes = self.k8s_tunnel(cx)?;
        let host = read(&self.host);
        let port = parse_port(crate::i18n::t("connection_form.port"), &read(&self.port))?;
        let database = read(&self.database);
        let user = read(&self.user);
        let service = self.typed_service(cx);

        // Blank database is the one the server signs the login into, which is
        // what a profile that moves between databases starts on. A service
        // answers for the rest, and says so on connect if it does not.
        for (label, value, needed) in [
            (crate::i18n::t("form.host"), &host, true),
            (
                crate::i18n::t("connection_form.username"),
                &user,
                require_username,
            ),
        ] {
            if value.is_empty() && needed && service.is_none() {
                return Err(crate::i18n::tf(
                    "connection_form.is_required",
                    &[("label", &label)],
                ));
            }
        }

        // Kept only where it is consulted. A path left behind by switching down
        // to `require` would be stored and shown as though it were in force.
        let root_certificate = self
            .shows_root_certificate(cx)
            .then(|| read(&self.root_certificate))
            .filter(|path| !path.is_empty());
        let (client_certificate, client_key) = if self.shows_client_certificate() {
            let path =
                |input: &Entity<InputState>| Some(read(input)).filter(|path| !path.is_empty());
            typed_client_identity(
                path(&self.client_certificate),
                path(&self.client_key),
                service.is_some(),
            )?
        } else {
            (None, None)
        };

        let (password, password_command) = login(
            self.password.read(cx).unmask_value().to_string(),
            self.typed_password_command(cx),
            self.password_expires.read(cx).value().trim(),
        )?;
        let server = ServerConfig {
            host,
            port,
            database,
            user,
            password,
            password_command,
            sslmode: self.sslmode,
            root_certificate,
            client_certificate,
            client_key,
            statement_timeout: self.statement_timeout(cx)?,
            ssm: self.ssm_tunnel(cx)?,
            proxy: self.proxy_tunnel(cx)?,
            kubernetes,
            cloud_sql: self.cloud_sql_tunnel(cx)?,
            ssh: self.ssh_tunnel(cx)?,
            schema: None,
            time_zone: typed_time_zone(self.target(), &read(&self.time_zone))?,
            properties: typed_driver_properties(self.target(), &self.properties.read(cx).value())?,
            read_only: false,
        };
        // A blank Host beside a service is whatever the service names, which
        // may be a socket directory; connect checks the Host it resolves to.
        if server.host.is_empty() && service.is_some() {
            return Ok(server);
        }
        if server.ssm.is_some() && (server.host.starts_with('/') || server.port == Some(0)) {
            return Err(crate::i18n::t("connection_form.ssm_requires_a_tcp_host_and_a").into());
        }
        if let Some(error) = self.target().ssh_socket_error(&server) {
            return Err(error);
        }
        if server.proxy.is_some()
            && let Some(error) = proxy::target_error(
                &server.host,
                server
                    .port
                    .or(self.engine.default_port())
                    .unwrap_or_default(),
            )
        {
            return Err(error);
        }
        Ok(server)
    }
}

/// The active schema `current` holds, picked in the titlebar rather than the
/// form, onto `config`, only while it is on the same engine and database:
/// schemas belong to one database. Read from the profile at save time, so one
/// picked while the form was open stays. The database is compared as the
/// engine spells it, so `analytics` is still Snowflake's `ANALYTICS`.
///
/// DuckDB's database is picked in the titlebar too, among those attached to
/// the file, and the form has no field for it: it stays while the file does.
pub(crate) fn keep_schema(config: &mut ConnectionConfig, current: &ConnectionConfig) {
    if let (
        ConnectionConfig::DuckDb { path, database, .. },
        ConnectionConfig::DuckDb {
            path: was,
            database: picked,
            ..
        },
    ) = (&mut *config, current)
    {
        // Two different files can both have no explicitly picked catalog.
        // Their schemas still belong to different databases.
        if path != was {
            return;
        }
        *database = picked.clone();
    }
    if let (ConnectionConfig::External(next), ConnectionConfig::External(previous)) =
        (&mut *config, current)
    {
        if next.connection != previous.connection
            || next.speaks != previous.speaks
            || next.plugin != previous.plugin
        {
            return;
        }
        next.options.database = previous.options.database.clone();
    }
    if let Some(schema) = current.schema()
        && config.engine() == current.engine()
        && config.database_name() == current.database_name()
        // A blank database beside a service is whichever that service names.
        && config.service() == current.service()
    {
        config.set_schema(Some(schema.to_string()));
    }
}

/// What a new connection may do until told otherwise: read. A copy keeps the
/// mode of the connection it was copied from.
pub(crate) fn starting_mode(copied_from: Option<Mode>) -> Mode {
    copied_from.unwrap_or(Mode::ReadOnly)
}

/// See `placeholders_for`.
type PlaceholdersFor = (
    Target,
    bool,
    &'static str,
    [&'static str; 4],
    bool,
    Option<&'static str>,
);

/// What a blank field means, field by field.
pub(crate) struct Placeholders {
    pub(crate) name: String,
    pub(crate) host: &'static str,
    pub(crate) port: String,
    pub(crate) database: &'static str,
    pub(crate) user: &'static str,
    pub(crate) path: &'static str,
    pub(crate) startup_script: &'static str,
}

fn hint(name: &'static str) -> &'static str {
    match name {
        "Named after the database" => crate::i18n::t("connection_form.named_after_the_database"),
        "Named after the host" => crate::i18n::t("connection_form.named_after_the_host"),
        "Optional" => crate::i18n::t("connection_form.optional"),
        "Required" => crate::i18n::t("connection_form.required"),
        "Service name" => crate::i18n::t("connection_form.service_name"),
        "Implied by the account" => crate::i18n::t("connection_form.implied_by_the_account"),
        "Workspace hostname" => crate::i18n::t("connection_form.workspace_hostname"),
        "Leave blank for a temporary database" => {
            crate::i18n::t("connection_form.leave_blank_for_a_temporary_database")
        }
        "System login name" => crate::i18n::t("connection_form.system_login_name"),
        other => other,
    }
}

/// Read against `ConnectionConfig::server`, `account` and
/// `default_profile_name`, which decide what blank actually does.
pub(crate) fn placeholders(target: Target) -> Placeholders {
    let engine = target.engine;
    let hints = engine.spec().hints;
    let plugin = match target.driver {
        Driver::Plugin(plugin) => Some(plugin),
        Driver::BuiltIn | Driver::SshFile => None,
    };
    Placeholders {
        name: match (target.fields(), plugin) {
            (Fields::ConnectionString, Some(plugin)) => external_name(plugin, engine),
            (Fields::File, _) if target.is_temporary_database("") => {
                crate::i18n::t("connection_form.duckdb_or_the_file_name").into()
            }
            (Fields::File, _) => crate::i18n::t("connection_form.named_after_the_file").into(),
            _ => hint(hints.name).into(),
        },
        host: hint(hints.host),
        port: engine
            .default_port()
            .map(|port| port.to_string())
            .unwrap_or_default(),
        database: hint(hints.database),
        // A plugin's driver decides, and a DSN can carry one of its own.
        user: if plugin.is_some() {
            crate::i18n::t("connection_form.optional")
        } else {
            hint(hints.user)
        },
        path: hint(hints.path),
        startup_script: hints.startup_script,
    }
}

fn service_hint() -> &'static str {
    crate::i18n::t("connection_form.from_the_service")
}

/// Beside a service, a blank host, port, database or user is its to fill. The
/// port field is too narrow for the whole phrase.
fn from_the_service(blank: Placeholders) -> Placeholders {
    Placeholders {
        name: crate::i18n::t("connection_form.database_else_the_service").into(),
        host: service_hint(),
        port: crate::i18n::t("form.service").to_string(),
        database: service_hint(),
        user: service_hint(),
        ..blank
    }
}

/// A file the service names replaces the trust store. A mode that does not
/// verify never reaches that store on its own, so beside a service whether
/// anything is checked is the service's to say.
fn root_certificate_placeholder(mode: SslMode, beside_a_service: bool) -> &'static str {
    match (beside_a_service, mode.checks_certificate()) {
        (false, _) => crate::i18n::t("connection_form.system_trust_store"),
        (true, true) => crate::i18n::t("connection_form.service_else_system_trust_store"),
        (true, false) => service_hint(),
    }
}

/// The line under the selector. The default stands for "not said" beside a
/// service, so what the selector shows may not be the mode that connects, and
/// a root certificate makes `require` check.
fn encryption_explanation(mode: SslMode, service: Option<&str>) -> &'static str {
    match (mode, service) {
        (SslMode::Prefer, Some(_)) => {
            crate::i18n::t("connection_form.the_mode_the_service_or_pgsslmode_sets")
        }
        (SslMode::Require, Some(_)) => {
            crate::i18n::t("connection_form.always_encrypted_a_root_certificate_from_here")
        }
        _ => mode.explanation(),
    }
}

/// Whether a root certificate can change the connection: the mode shown checks
/// one, or a service may set the mode that does, or make `require` check it.
/// `disable` is stated, so no service replaces it.
pub(crate) fn consults_root_certificate(mode: SslMode, service: Option<&str>) -> bool {
    mode.checks_certificate() || (service.is_some() && mode != SslMode::Disable)
}

/// The client certificate and key as typed: both or neither, except beside a
/// service, which may supply the other half; the connector checks the pair
/// the service leaves.
fn typed_client_identity(
    certificate: Option<String>,
    key: Option<String>,
    beside_a_service: bool,
) -> Result<(Option<String>, Option<String>), String> {
    match (certificate, key) {
        (Some(_), None) if !beside_a_service => {
            Err(crate::i18n::t("connection_form.client_key_is_required_with_a_certificate").into())
        }
        (None, Some(_)) if !beside_a_service => {
            Err(crate::i18n::t("connection_form.client_certificate_is_required_with_a_key").into())
        }
        pair => Ok(pair),
    }
}

/// The fields `summary` reads, as typed and trimmed.
#[derive(Clone, Copy, Default)]
pub(crate) struct Typed<'a> {
    pub(crate) connection: &'a str,
    pub(crate) host: &'a str,
    pub(crate) port: &'a str,
    pub(crate) database: &'a str,
    pub(crate) user: &'a str,
    pub(crate) path: &'a str,
    pub(crate) account: &'a str,
    /// The service, where the engine has one.
    pub(crate) service: Option<&'a str>,
    /// The SSH or proxy host, while that one is picked.
    pub(crate) tunnel: Option<&'a str>,
    pub(crate) k8s_place: Option<&'a str>,
}

/// Where a form points, in one line: `user@host:port/database` and the SSH
/// or proxy host it goes through, the file for a file, the account for an account, and
/// for a connection string its DSN or the host and port a tunnel would find
/// in it, never the string, which can carry a password until it is saved.
/// `None` until there is somewhere: a user on its own points nowhere.
pub(crate) fn summary(target: Target, srv: bool, typed: &Typed) -> Option<String> {
    let engine = target.engine;
    let tunnelled = |line: String| match typed.tunnel {
        Some(tunnel) if !tunnel.is_empty() => crate::i18n::tf(
            "connection_form.via",
            &[("line", &line), ("tunnel", &tunnel)],
        ),
        _ => line,
    };
    let signed_in = |place: String| match typed.user {
        "" => place,
        user => format!("{user}@{place}"),
    };
    let database = |place: String| match typed.database {
        "" => place,
        database => format!("{place}/{database}"),
    };
    match target.fields() {
        Fields::ConnectionString => {
            if let Some(place) = typed.k8s_place {
                return (!place.is_empty()).then(|| tunnelled(signed_in(place.to_string())));
            }
            let place = match typed.connection {
                "" => return None,
                dsn if !dsn.contains('=') => dsn.to_string(),
                connection => {
                    let endpoint = odbc_string::endpoint(connection).ok()?;
                    format!("{}:{}", endpoint.host, endpoint.port)
                }
            };
            Some(tunnelled(signed_in(place)))
        }
        Fields::File => Some(typed.path.to_string()).filter(|path| !path.is_empty()),
        Fields::Warehouse => {
            (!typed.host.is_empty()).then(|| database(crate::db::databricks_host(typed.host)))
        }
        Fields::Account => {
            (!typed.account.is_empty()).then(|| signed_in(database(typed.account.to_string())))
        }
        Fields::Server => {
            if let Some(place) = typed.k8s_place {
                if place.is_empty() {
                    return None;
                }
                return Some(tunnelled(signed_in(database(place.to_string()))));
            }
            if typed.host.is_empty() && typed.service.is_none() {
                return None;
            }
            // An SRV name takes no port, so whatever the hidden field holds
            // is not where it points.
            let place = match (typed.host, typed.port, typed.service) {
                ("", _, Some(service)) => {
                    crate::i18n::tf("connection_form.service", &[("service", &service)])
                }
                (host, port, _) if !(port.is_empty() || srv && engine.resolves_srv()) => {
                    format!("{host}:{port}")
                }
                (host, ..) => host.to_string(),
            };
            Some(tunnelled(signed_in(database(place))))
        }
    }
}

/// What a plugin's profile is called when nobody has named it: the string
/// can carry a password, so none of it becomes a name.
fn external_name(plugin: &Plugin, speaks: Engine) -> String {
    format!("{} ({})", plugin.name, speaks.label())
}

/// The dialects a plugin's connection may be written in, Generic SQL first
/// as the one that assumes nothing of the server.
pub(crate) fn dialects() -> Vec<Engine> {
    let mut dialects: Vec<Engine> = Engine::ALL
        .into_iter()
        .filter(|engine| engine.speaks_through_plugins())
        .collect();
    dialects.sort_by_key(|engine| *engine != Engine::Generic);
    dialects
}

/// A plugin profile as it may be saved: no secret in a string that is
/// written to disk in plain text, and through a tunnel only a string whose
/// one host and port can be pointed at the forward.
fn checked_external(config: ExternalConfig) -> Result<ExternalConfig, String> {
    if config.connection.is_empty() {
        return Err(crate::i18n::t("connection_form.dsn_or_connection_string_is_required").into());
    }
    odbc_string::storable(&config.connection).map_err(|refusal| refusal.0)?;
    if config.ssh.is_some()
        || config.ssm.is_some()
        || config.proxy.is_some()
        || config.kubernetes.is_some()
    {
        odbc_string::endpoint(&config.connection).map_err(|refusal| refusal.0)?;
    }
    Ok(config)
}

/// What the tunnel will do to `connection` when connecting, or why it cannot.
pub(crate) fn tunnel_line(connection: &str) -> Result<String, String> {
    let endpoint = odbc_string::endpoint(connection).map_err(|refusal| refusal.0)?;
    let keys = endpoint_keys_phrase(&endpoint.keys);
    Ok(crate::i18n::tf(
        "connection_form.the_tunnel_forwards_to_pointed_at_it",
        &[
            ("endpoint_host", &endpoint.host),
            ("endpoint_port", &endpoint.port),
            ("keys", &keys),
        ],
    ))
}

fn endpoint_keys_phrase(keys: &[String]) -> String {
    match keys {
        [key] => crate::i18n::tf("connection_form.is", &[("key", &key)]),
        [leading @ .., last] => crate::i18n::tf(
            "connection_form.and_are",
            &[("leading_join", &(leading.join(", "))), ("last", &last)],
        ),
        [] => unreachable!("an endpoint is found in at least one key"),
    }
}

/// The built-in dialect the driver's reported DBMS belongs to, when it is not
/// the one picked: offered, never switched to.
pub(crate) fn suggested_dialect(picked: Engine, reported: &Reported) -> Option<Engine> {
    Engine::from_dbms_name(&reported.dbms).filter(|engine| *engine != picked)
}

/// The SSH fields' text for `ssh`, in the order `ssh_tunnel` reads it back.
fn ssh_fields(ssh: Option<&SshTunnel>) -> [String; 5] {
    let ssh = ssh.cloned().unwrap_or_default();
    [
        ssh.host,
        ssh.port.map(|port| port.to_string()).unwrap_or_default(),
        ssh.user,
        ssh.identity_file.unwrap_or_default(),
        ssh.run_as.unwrap_or_default(),
    ]
}

/// Blank port, user and identity file defer to `~/.ssh/config`, which is what
/// lets a config alias carry the whole of it. Run as is read only where the
/// field is shown: a hidden one is not in force.
fn ssh_tunnel(
    on: bool,
    takes_run_as: bool,
    [host, port, user, identity_file, run_as]: [String; 5],
) -> Result<Option<SshTunnel>, String> {
    if !on {
        return Ok(None);
    }
    if host.is_empty() {
        return Err(crate::i18n::t("connection_form.ssh_host_is_required").into());
    }
    if host.starts_with('-') {
        return Err(crate::i18n::t("connection_form.ssh_host_must_not_start_with").into());
    }
    let identity_file = Some(identity_file).filter(|path| !path.is_empty());
    if let Some(error) = identity_file
        .as_deref()
        .and_then(SshTunnel::identity_file_error)
    {
        return Err(error);
    }
    Ok(Some(SshTunnel {
        host,
        port: parse_port(crate::i18n::t("connection_form.ssh_port"), &port)?,
        user,
        identity_file,
        run_as: Some(run_as).filter(|user| takes_run_as && !user.is_empty()),
        passphrase: String::new(),
        password: String::new(),
    }))
}

/// The proxy fields' text for `proxy`, in the order `proxy_tunnel` reads it
/// back.
fn proxy_fields(proxy: Option<&Proxy>) -> [String; 3] {
    let proxy = proxy.cloned().unwrap_or_default();
    [
        proxy.host,
        match proxy.port {
            0 => String::new(),
            port => port.to_string(),
        },
        proxy.user,
    ]
}

/// A blank password is none: on an edited profile, the one the Keychain
/// keeps.
fn proxy_tunnel(
    on: bool,
    kind: ProxyKind,
    [host, port, user]: [String; 3],
    password: String,
) -> Result<Option<Proxy>, String> {
    if !on {
        return Ok(None);
    }
    if host.is_empty() {
        return Err(crate::i18n::t("connection_form.proxy_host_is_required").into());
    }
    let proxy = Proxy {
        kind,
        host,
        port: parse_port(crate::i18n::t("connection_form.proxy_port"), &port)?.unwrap_or_default(),
        user,
        password: Some(password).filter(|password| !password.is_empty()),
    };
    proxy.validate()?;
    Ok(Some(proxy))
}

/// A command left typed under an engine whose login runs none is not read,
/// the way another engine's fields are not.
fn typed_command(target: Target, typed: &str) -> Option<String> {
    let command = typed.trim();
    (target.takes_password_command() && !command.is_empty()).then(|| command.to_string())
}

/// The password a login sends and the command it runs instead, if any. Beside
/// a command the typed password is dropped, so it is neither sent nor saved to
/// the Keychain. Blank expiry is 0: every login runs the command.
fn login(
    password: String,
    command: Option<String>,
    expires: &str,
) -> Result<(String, Option<PasswordCommand>), String> {
    let Some(command) = command else {
        return Ok((password, None));
    };
    let expires = match expires {
        "" => 0,
        seconds => seconds.parse().map_err(|_| {
            crate::i18n::t("connection_form.expires_after_must_be_a_whole_number").to_string()
        })?,
    };
    Ok((String::new(), Some(PasswordCommand { command, expires })))
}

/// What a blank Password field means: an edited profile's blank keeps the
/// password saved for it.
fn password_placeholder(from_command: bool, editing: bool) -> &'static str {
    match (from_command, editing) {
        (true, _) => crate::i18n::t("connection_form.from_the_command"),
        (false, true) => crate::i18n::t("connection_form.unchanged"),
        (false, false) => crate::i18n::t("connection_form.optional"),
    }
}

/// What the Time zone row says, where `target` draws it. Blank is none, and a
/// zone that fails [`check_time_zone`] is the form's error, since it is spliced
/// into a statement on every session. Text left in the row under a target that
/// takes none is not read.
fn typed_time_zone(target: Target, text: &str) -> Result<Option<String>, String> {
    let zone = text.trim();
    if !target.takes_time_zone() || zone.is_empty() {
        return Ok(None);
    }
    check_time_zone(zone)?;
    Ok(Some(zone.to_string()))
}

/// What the Keep-alive row says, where `target` draws it. Blank and 0 are off;
/// anything else is whole seconds from [`MIN_KEEP_ALIVE`] to
/// [`MAX_KEEP_ALIVE`], and one that is not is the form's error. Text left in the row under a target that keeps no
/// session is not read.
fn typed_keep_alive(target: Target, text: &str) -> Result<Option<u32>, String> {
    let text = text.trim();
    if !target.keeps_alive() || text.is_empty() {
        return Ok(None);
    }
    match text.parse::<u32>() {
        Ok(0) => Ok(None),
        Ok(seconds) if (MIN_KEEP_ALIVE..=MAX_KEEP_ALIVE).contains(&seconds) => Ok(Some(seconds)),
        _ => Err(crate::i18n::tf(
            "connection_form.keep_alive_must_be_a_whole_number",
            &[
                ("MIN_KEEP_ALIVE", &MIN_KEEP_ALIVE),
                ("MAX_KEEP_ALIVE", &MAX_KEEP_ALIVE),
            ],
        )),
    }
}

/// What the Idle timeout row says. Blank and 0 are off; anything else is whole
/// minutes up to [`MAX_IDLE_TIMEOUT`], and one that is not is the form's error.
/// Read for every target,
/// since every engine's connection can be left unused.
fn typed_idle_timeout(text: &str) -> Result<Option<u32>, String> {
    let text = text.trim();
    if text.is_empty() {
        return Ok(None);
    }
    match text.parse::<u32>() {
        Ok(0) => Ok(None),
        Ok(minutes) if minutes <= MAX_IDLE_TIMEOUT => Ok(Some(minutes)),
        _ => Err(crate::i18n::tf(
            "connection_form.idle_timeout_must_be_a_whole_number",
            &[("MAX_IDLE_TIMEOUT", &MAX_IDLE_TIMEOUT)],
        )),
    }
}

/// What the Driver properties row says, where `target` draws it: only a key
/// the target lists is taken, and one it does not is refused by name. Text left
/// in the row under a target that lists none is not read.
fn typed_driver_properties(target: Target, text: &str) -> Result<Properties, String> {
    if target.driver_properties().is_empty() {
        return Ok(Properties::default());
    }
    Properties::from_lines(target.engine, text)
}

/// Blank is the default port.
fn parse_port(label: &str, value: &str) -> Result<Option<u16>, String> {
    if value.is_empty() {
        return Ok(None);
    }
    match value.parse() {
        Ok(0) | Err(_) => Err(crate::i18n::tf(
            "connection_form.must_be_a_number_from_1_to",
            &[("label", &label)],
        )),
        Ok(port) => Ok(Some(port)),
    }
}

/// The Test button's last answer. Dropping `Running` drops its task, so a
/// form closed or retested mid-connect never hears back from the stale one.
pub(crate) enum ConnectionTest {
    Running(Task<()>, crate::db::ConnectGuard),
    /// What a plugin's driver said it reached, which a built-in leaves out.
    Passed(Option<Reported>),
    Failed(String),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Reported {
    pub(crate) dbms: String,
    pub(crate) driver: String,
}

impl Reported {
    pub(crate) fn of(connection: &crate::db::Connection) -> Option<Self> {
        Some(Self {
            dbms: connection.reported_dbms()?.to_string(),
            driver: connection.reported_driver()?.to_string(),
        })
    }

    pub(crate) fn sentence(&self) -> String {
        crate::i18n::tf(
            "connection_form.connected_to_through",
            &[("self_dbms", &self.dbms), ("self_driver", &self.driver)],
        )
    }
}

/// What a new form's Host holds until the user types one: the engine's own
/// hint, as an editable value, so a blank Host can stay an error. Blank where
/// something else names the host: a service, an SRV name, Snowflake's account
/// (whose host shares the field), or a target with no host at all.
fn prefilled_host(target: Target, beside_a_service: bool, srv_name: bool) -> &'static str {
    if target.fields() == Fields::Server && !beside_a_service && !srv_name {
        target.engine.spec().hints.host
    } else {
        ""
    }
}

/// Whether a name in the field may be replaced by one derived from a URL: it
/// is blank, or it is still the one the app wrote last.
pub(crate) fn name_is_automatic(current: &str, auto_name: &str) -> bool {
    let current = current.trim();
    current.is_empty() || current == auto_name.trim()
}

/// What a profile is called when nobody has named it: the database for an
/// engine that has one, the host when the database was left to the server, and
/// the file for an engine that is one.
pub(crate) fn default_profile_name(config: &ConnectionConfig) -> String {
    match config {
        ConnectionConfig::Postgres(PostgresConfig { server, .. })
        | ConnectionConfig::MySql(server)
        | ConnectionConfig::MariaDb(server)
        | ConnectionConfig::SqlServer(server)
        | ConnectionConfig::Oracle(server)
        | ConnectionConfig::ClickHouse(server)
        | ConnectionConfig::MongoDb(MongoConfig { server, .. }) => if server.database.is_empty() {
            config
                .service()
                .or_else(|| server.kubernetes.as_ref().map(|k| k.resource.as_str()))
                .unwrap_or(&server.host)
        } else {
            server.database.as_str()
        }
        .to_string(),
        ConnectionConfig::SshFile { host, path, .. } => format!("{} on {host}", file_stem(path)),
        ConnectionConfig::DuckDb { path, .. } if path == crate::db::DUCKDB_IN_MEMORY => {
            "DuckDB".to_string()
        }
        ConnectionConfig::Sqlite { path, .. }
        | ConnectionConfig::Turso { path, .. }
        | ConnectionConfig::DuckDb { path, .. } => file_stem(path).to_string(),
        ConnectionConfig::Snowflake(account) => account.database.clone(),
        ConnectionConfig::Databricks(config) => config.catalog.clone(),
        // A database there is a number, which names nothing.
        ConnectionConfig::Redis(server) => server
            .kubernetes
            .as_ref()
            .map(|k| k.resource.clone())
            .unwrap_or_else(|| server.host.clone()),
        ConnectionConfig::External(external) => external_name(external.plugin, external.speaks),
    }
}

/// Checks display names rather than ids: `store::profile_id` already dedupes
/// the id, but two rows with the same name in the palette are ambiguous.
pub(crate) fn duplicate_profile_name(name: &str, existing: &[String]) -> String {
    (1..)
        .map(|n| match n {
            1 => format!("{name} copy"),
            n => format!("{name} copy {n}"),
        })
        .find(|candidate| !existing.contains(candidate))
        .expect("an unbounded range always finds a free name")
}

/// A database file's name without its directory or extension.
pub(crate) fn file_stem(path: &str) -> &str {
    std::path::Path::new(path)
        .file_stem()
        .and_then(std::ffi::OsStr::to_str)
        .unwrap_or(path)
}

/// The secrets a connection form holds, in the order the arrays over them
/// keep.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SecretField {
    Password,
    SshPassphrase,
    SshPassword,
    ProxyPassword,
}

impl SecretField {
    pub(crate) const ALL: [Self; 4] = [
        Self::Password,
        Self::SshPassphrase,
        Self::SshPassword,
        Self::ProxyPassword,
    ];
}

/// Where a profile's connection details came from, which is what decides
/// whether its password is a saved credential.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Origin {
    Environment,
    Form,
}

/// The key passphrase that earns a Keychain entry, if any: one typed, since
/// blank is none.
pub(crate) fn passphrase_to_persist(config: &ConnectionConfig) -> Option<&str> {
    config
        .ssh()
        .map(|ssh| ssh.passphrase.as_str())
        .filter(|passphrase| !passphrase.is_empty())
}

/// The tunnel whose SSH password earns a Keychain entry, if any: one typed,
/// since blank is none. The tunnel rather than the password alone, as the
/// entry keeps the login it was typed for.
pub(crate) fn ssh_password_to_persist(config: &ConnectionConfig) -> Option<&SshTunnel> {
    config.ssh().filter(|ssh| !ssh.password.is_empty())
}

/// Whether an edit from `old` to `new` leaves a saved SSH password no login to
/// belong to: the tunnel gone, or its SSH host, port or user changed, so the
/// password is never carried to a host it was not typed for. Only a tunnel
/// can have had one saved, so every other edit stays clear of the Keychain,
/// as [`drops_saved_proxy_password`] does.
pub(crate) fn drops_saved_ssh_password(old: &ConnectionConfig, new: &ConnectionConfig) -> bool {
    old.ssh()
        .is_some_and(|old| new.ssh().is_none_or(|new| !old.same_login(new)))
}

/// The proxy password that earns a Keychain entry, if any: one typed, since
/// blank is none.
pub(crate) fn proxy_password_to_persist(config: &ConnectionConfig) -> Option<&str> {
    config
        .proxy()
        .and_then(|proxy| proxy.password.as_deref())
        .filter(|password| !password.is_empty())
}

/// A saved password is for a proxy with a username that was not given one
/// typed; with no username `Proxy::validate` refuses a password.
pub(crate) fn wants_saved_proxy_password(proxy: &Proxy) -> bool {
    !proxy.user.is_empty() && proxy.password.as_deref().is_none_or(str::is_empty)
}

/// Whether an edit from `old` to `new` leaves a saved proxy password nothing
/// to authenticate. Only a proxy with a username can have had one saved, so
/// every other edit stays clear of the Keychain, which on a Linux desktop
/// without a Secret Service fails even a delete of nothing.
pub(crate) fn drops_saved_proxy_password(old: &ConnectionConfig, new: &ConnectionConfig) -> bool {
    old.proxy().is_some_and(|proxy| !proxy.user.is_empty())
        && new.proxy().is_none_or(|proxy| proxy.user.is_empty())
}

/// The password that earns a Keychain entry, if any.
///
/// A file engine has none. A blank one is valid and never warned about, but an
/// empty Keychain item records nothing and is not written. And a password read
/// out of the environment is ephemeral by the convention that put it there --
/// copying it into the login Keychain would outlive the shell that set it, and
/// the session it belongs to already holds it in the config.
pub(crate) fn password_to_persist(config: &ConnectionConfig, origin: Origin) -> Option<&str> {
    if origin == Origin::Environment {
        return None;
    }
    config.password().filter(|password| !password.is_empty())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::{ConnectionConfig, ServerConfig, SslMode};

    #[test]
    fn a_new_form_prefills_the_host_only_where_it_is_a_servers_own() {
        for engine in Engine::ALL {
            let target = Target::built_in(engine);
            let expected = match engine.fields() {
                Fields::Server => "localhost",
                Fields::File | Fields::Account | Fields::Warehouse | Fields::ConnectionString => "",
            };
            assert_eq!(prefilled_host(target, false, false), expected, "{engine:?}");
            assert_eq!(prefilled_host(target, true, false), "", "{engine:?}");
        }
        assert_eq!(
            prefilled_host(Target::built_in(Engine::MongoDb), false, true),
            ""
        );
    }

    #[test]
    fn only_a_blank_or_app_written_name_gives_way_to_a_url() {
        assert!(name_is_automatic("", ""));
        assert!(name_is_automatic("  ", "shop"));
        assert!(name_is_automatic("shop", "shop"));
        assert!(name_is_automatic(" shop ", " shop "));
        assert!(!name_is_automatic("Production", "shop"));
        assert!(!name_is_automatic("Production", ""));
    }

    fn fields(host: &str, port: &str) -> [String; 5] {
        [
            host.into(),
            port.into(),
            String::new(),
            String::new(),
            String::new(),
        ]
    }

    #[test]
    fn session_rows_are_asked_of_the_target() {
        use crate::db::{Driver, Engine, Target};

        for engine in Engine::ALL {
            let takes = matches!(
                engine,
                Engine::Postgres
                    | Engine::MySql
                    | Engine::MariaDb
                    | Engine::SqlServer
                    | Engine::Sqlite
                    | Engine::Turso
                    | Engine::DuckDb
            );
            assert_eq!(
                Target::built_in(engine).takes_startup_script(),
                takes,
                "{engine:?}"
            );
        }
        let plugin = Target {
            engine: Engine::Postgres,
            driver: Driver::Plugin(crate::store::tests::odbc_plugin()),
        };
        assert!(plugin.takes_startup_script());
    }

    #[test]
    fn the_startup_script_placeholder_is_written_in_each_engines_own_dialect() {
        use crate::db::Hints;
        use crate::sql::{Mode, startup_statements};

        let postgres = placeholders(Target::built_in(Engine::Postgres)).startup_script;
        assert_eq!(postgres, "SET search_path TO app, public;");
        for engine in Engine::ALL {
            let target = Target::built_in(engine);
            if !target.takes_startup_script() {
                continue;
            }
            let example = placeholders(target).startup_script;
            assert!(!example.is_empty(), "{engine:?}");
            if engine != Engine::Postgres {
                assert_ne!(example, postgres, "{engine:?} shows Postgres's example");
            }
            if example != Hints::DEFAULT.startup_script {
                assert!(
                    startup_statements(engine, Mode::ReadOnly, &[], example).is_ok(),
                    "{engine:?}: {example}"
                );
            }
        }
        for engine in [Engine::Sqlite, Engine::Turso] {
            assert_eq!(
                placeholders(Target::built_in(engine)).startup_script,
                Hints::DEFAULT.startup_script,
                "{engine:?} has no statement Read-only admits"
            );
        }
    }

    #[test]
    fn driver_property_lines_are_read_and_refused_by_name() {
        let postgres = Target::built_in(Engine::Postgres);
        let read = typed_driver_properties(
            postgres,
            "application_name = o'brien app\nconnect_timeout = 5",
        )
        .expect("both are listed on Postgres");
        assert_eq!(read.application_name.as_deref(), Some("o'brien app"));
        assert_eq!(read.connect_timeout, Some(5));

        let message = typed_driver_properties(postgres, "foo = 1").expect_err("not listed");
        assert!(message.contains("`foo`"), "{message}");
        let message =
            typed_driver_properties(postgres, "connect_timeout = 5\nfoo").expect_err("no `=`");
        assert!(message.contains("line 2"), "{message}");

        // Not read where the row is not drawn, so text left in it by another
        // engine neither fails the save nor is stored.
        let sqlite = Target::built_in(Engine::Sqlite);
        assert_eq!(
            typed_driver_properties(sqlite, "foo = 1"),
            Ok(Properties::default())
        );
        let sql_server = Target::built_in(Engine::SqlServer);
        assert!(typed_driver_properties(sql_server, "connect_timeout = 5").is_err());

        for engine in Engine::ALL {
            let target = Target::built_in(engine);
            let listed = matches!(
                engine,
                Engine::Postgres | Engine::MySql | Engine::MariaDb | Engine::SqlServer
            );
            assert_eq!(!target.driver_properties().is_empty(), listed, "{engine:?}");
        }
        let plugin = Target {
            engine: Engine::Postgres,
            driver: crate::db::Driver::Plugin(crate::store::tests::odbc_plugin()),
        };
        assert!(plugin.driver_properties().is_empty());
    }

    #[test]
    fn an_idle_timeout_that_is_not_a_whole_number_of_minutes_up_to_a_day_is_refused() {
        assert_eq!(typed_idle_timeout(""), Ok(None));
        assert_eq!(typed_idle_timeout("  "), Ok(None));
        assert_eq!(typed_idle_timeout("0"), Ok(None), "0 reads as off");
        for refused in ["half", "-5", "1.5", "4294967296"] {
            let error = typed_idle_timeout(refused).expect_err(refused);
            assert!(error.starts_with("Idle timeout"), "{refused}: {error}");
        }
        assert_eq!(typed_idle_timeout("1"), Ok(Some(1)));
        assert_eq!(typed_idle_timeout(" 30 "), Ok(Some(30)));
        assert_eq!(typed_idle_timeout("1440"), Ok(Some(1440)), "a day is kept");
        let error = typed_idle_timeout("1441").expect_err("past a day");
        assert!(error.starts_with("Idle timeout"), "{error}");
        assert!(error.contains("1440"), "{error}");
    }

    #[test]
    fn a_keep_alive_that_is_not_a_whole_number_of_seconds_from_ten_to_an_hour_is_refused() {
        let postgres = Target::built_in(Engine::Postgres);
        assert_eq!(typed_keep_alive(postgres, ""), Ok(None));
        assert_eq!(typed_keep_alive(postgres, "  "), Ok(None));
        assert_eq!(typed_keep_alive(postgres, "0"), Ok(None), "0 reads as off");
        for refused in ["9", "ten", "-1", "1.5", "4294967296"] {
            let error = typed_keep_alive(postgres, refused).expect_err(refused);
            assert!(error.starts_with("Keep-alive"), "{refused}: {error}");
        }
        assert_eq!(typed_keep_alive(postgres, "10"), Ok(Some(10)));
        assert_eq!(typed_keep_alive(postgres, " 120 "), Ok(Some(120)));
        assert_eq!(
            typed_keep_alive(postgres, "3600"),
            Ok(Some(3600)),
            "an hour is kept"
        );
        let error = typed_keep_alive(postgres, "3601").expect_err("past an hour");
        assert!(error.starts_with("Keep-alive"), "{error}");
        assert!(error.contains("10") && error.contains("3600"), "{error}");
        // Not read where the row is not drawn, so text left in it by another
        // engine neither fails the save nor is stored.
        let sqlite = Target::built_in(Engine::Sqlite);
        assert_eq!(typed_keep_alive(sqlite, "9"), Ok(None));
        assert_eq!(typed_keep_alive(sqlite, "120"), Ok(None));
    }

    #[test]
    fn the_time_zone_row_is_asked_of_the_target() {
        let postgres = Target::built_in(Engine::Postgres);
        assert_eq!(
            typed_time_zone(postgres, " Europe/Paris "),
            Ok(Some("Europe/Paris".to_string()))
        );
        assert!(typed_time_zone(postgres, "Europe/Paris'").is_err());
        assert_eq!(typed_time_zone(postgres, "  "), Ok(None));
        for engine in Engine::ALL {
            let takes = matches!(
                engine,
                Engine::Postgres | Engine::MySql | Engine::MariaDb | Engine::ClickHouse
            );
            assert_eq!(
                Target::built_in(engine).takes_time_zone(),
                takes,
                "{engine:?}"
            );
        }
        // Not read where the row is not drawn, so text left in it by another
        // engine neither fails the save nor is stored.
        let sql_server = Target::built_in(Engine::SqlServer);
        assert_eq!(typed_time_zone(sql_server, "Europe/Paris'"), Ok(None));
    }

    #[test]
    fn the_active_schema_stays_only_on_the_engine_and_database_it_was_picked_on() {
        let postgres = |database: &str| {
            ConnectionConfig::postgres(ServerConfig {
                database: database.into(),
                ..ServerConfig::default()
            })
        };
        let snowflake = |database: &str| {
            ConnectionConfig::Snowflake(SnowflakeConfig {
                database: database.into(),
                ..SnowflakeConfig::default()
            })
        };
        let kept = |picked_on: &ConnectionConfig, mut saved: ConnectionConfig| {
            let mut current = picked_on.clone();
            current.set_schema(Some("sales".into()));
            keep_schema(&mut saved, &current);
            saved.schema().map(str::to_string)
        };
        let sales = Some("sales".to_string());
        assert_eq!(kept(&postgres("app"), postgres("app")), sales);
        assert_eq!(kept(&postgres("app"), postgres("other")), None);
        // Blank is the `postgres` it connects to.
        assert_eq!(kept(&postgres(""), postgres("postgres")), sales);
        // Neither states a database, and each service may name its own.
        let on_service = |service: &str| {
            ConnectionConfig::Postgres(PostgresConfig {
                service: Some(service.into()),
                ..PostgresConfig::default()
            })
        };
        assert_eq!(kept(&on_service("a"), on_service("a")), sales);
        assert_eq!(kept(&on_service("a"), on_service("b")), None);
        assert_eq!(kept(&postgres("app"), snowflake("app")), None);
        assert_eq!(kept(&snowflake("ANALYTICS"), snowflake("analytics")), sales);
        assert_eq!(
            kept(&snowflake("ANALYTICS"), snowflake(r#""analytics""#)),
            None
        );

        let duckdb = |path: &str| ConnectionConfig::duckdb(path.into(), 0);
        let mut picked = duckdb("/data/dev.duckdb");
        assert_eq!(kept(&picked, duckdb("/data/dev.duckdb")), sales);
        assert_eq!(kept(&picked, duckdb("/data/prod.duckdb")), None);
        picked.set_database("other".into());
        picked.set_schema(Some("sales".into()));
        let saved = |mut saved: ConnectionConfig| {
            keep_schema(&mut saved, &picked);
            (saved.database_name(), saved.schema().map(str::to_string))
        };
        assert_eq!(
            saved(duckdb("/data/dev.duckdb")),
            (Some("other".into()), sales.clone())
        );
        assert_eq!(saved(duckdb("/data/prod.duckdb")), (None, None));
    }

    #[test]
    fn the_ssh_fields_are_a_tunnel_only_while_it_is_on() {
        assert_eq!(
            ssh_tunnel(false, false, fields("bastion", "nope")),
            Ok(None)
        );
        assert_eq!(
            ssh_tunnel(true, false, fields("bastion", "")),
            Ok(Some(SshTunnel {
                host: "bastion".into(),
                port: None,
                user: String::new(),
                identity_file: None,
                run_as: None,
                passphrase: String::new(),
                password: String::new(),
            }))
        );
        assert_eq!(
            ssh_tunnel(true, false, fields("", "")),
            Err("SSH host is required.".into())
        );
        assert_eq!(
            ssh_tunnel(true, false, fields("-oProxyCommand=x", "")),
            Err("SSH host must not start with '-'.".into())
        );
        for port in ["0", "65536", "22a"] {
            assert_eq!(
                ssh_tunnel(true, false, fields("bastion", port)),
                Err("SSH port must be a number from 1 to 65535.".into())
            );
        }
        assert_eq!(
            ssh_tunnel(
                true,
                false,
                [
                    "bastion".into(),
                    String::new(),
                    String::new(),
                    "id_ed25519".into(),
                    String::new()
                ]
            ),
            Err("Identity file must be an absolute path to the key file.".into())
        );
    }

    #[test]
    fn an_edited_tunnel_reads_back_as_it_was_saved() {
        let saved = SshTunnel {
            host: "bastion.example".into(),
            port: Some(2222),
            user: "deploy".into(),
            identity_file: Some("~/.ssh/id_ed25519".into()),
            run_as: Some("postgres".into()),
            passphrase: String::new(),
            password: String::new(),
        };
        assert_eq!(
            ssh_tunnel(true, true, ssh_fields(Some(&saved))),
            Ok(Some(saved))
        );
    }

    #[test]
    fn the_proxy_fields_are_a_proxy_only_while_it_is_picked() {
        let typed = |host: &str, port: &str, user: &str| [host.into(), port.into(), user.into()];
        let socks =
            |typed, password: &str| proxy_tunnel(true, ProxyKind::Socks5, typed, password.into());
        assert_eq!(
            proxy_tunnel(false, ProxyKind::Socks5, typed("", "nope", ""), "x".into()),
            Ok(None)
        );
        assert_eq!(
            socks(typed("proxy", "1080", "a@b.example"), " correct horse "),
            Ok(Some(Proxy {
                kind: ProxyKind::Socks5,
                host: "proxy".into(),
                port: 1080,
                user: "a@b.example".into(),
                password: Some(" correct horse ".into()),
            }))
        );
        assert_eq!(
            socks(typed("", "1080", ""), ""),
            Err("Proxy host is required.".into())
        );
        assert_eq!(
            socks(typed("proxy", "", ""), ""),
            Err("Proxy port is required.".into())
        );
        for port in ["0", "65536", "1080a"] {
            assert_eq!(
                socks(typed("proxy", port, ""), ""),
                Err("Proxy port must be a number from 1 to 65535.".into())
            );
        }
        assert_eq!(
            socks(typed("proxy", "1080", ""), "hunter2"),
            Err("A proxy password needs a username.".into())
        );
    }

    #[test]
    fn an_edited_proxy_reads_back_as_it_was_saved() {
        let saved = Proxy {
            kind: ProxyKind::HttpConnect,
            host: "proxy.example".into(),
            port: 3128,
            user: "deploy".into(),
            password: None,
        };
        // Blank on an edit: the Keychain's is kept, not replaced by none.
        assert_eq!(
            proxy_tunnel(true, saved.kind, proxy_fields(Some(&saved)), String::new()),
            Ok(Some(saved))
        );
    }

    #[test]
    fn run_as_is_read_only_where_it_is_shown_and_blank_is_none() {
        let with = |run_as: &str, shown| {
            let mut typed = fields("/var/run/postgresql", "");
            typed[4] = run_as.into();
            ssh_tunnel(true, shown, typed).unwrap().unwrap().run_as
        };
        assert_eq!(with("postgres", true), Some("postgres".into()));
        assert_eq!(with("", true), None);
        assert_eq!(with("postgres", false), None);
    }

    #[test]
    fn the_summary_says_where_the_form_points_once_it_points_somewhere() {
        let at = |engine, srv, typed: &Typed| summary(Target::built_in(engine), srv, typed);
        let server = Typed {
            host: "db.internal",
            port: "5432",
            database: "orders",
            user: "ada",
            ..Typed::default()
        };
        assert_eq!(
            at(Engine::Postgres, false, &server).as_deref(),
            Some("ada@db.internal:5432/orders")
        );
        assert_eq!(
            at(
                Engine::Postgres,
                false,
                &Typed {
                    tunnel: Some("bastion.internal"),
                    ..server
                }
            )
            .as_deref(),
            Some("ada@db.internal:5432/orders via bastion.internal")
        );
        // Switched on before its host is typed, the tunnel names nothing yet.
        assert_eq!(
            at(
                Engine::Postgres,
                false,
                &Typed {
                    tunnel: Some(""),
                    ..server
                }
            )
            .as_deref(),
            Some("ada@db.internal:5432/orders")
        );
        // Only what was typed: a blank port is the default, not "".
        assert_eq!(
            at(
                Engine::MySql,
                false,
                &Typed {
                    host: "localhost",
                    ..Typed::default()
                }
            )
            .as_deref(),
            Some("localhost")
        );
        // The port an SRV name hides is not where it points.
        assert_eq!(
            at(
                Engine::MongoDb,
                true,
                &Typed {
                    host: "cluster0.example.net",
                    port: "27017",
                    ..Typed::default()
                }
            )
            .as_deref(),
            Some("cluster0.example.net")
        );
        assert_eq!(
            at(
                Engine::Sqlite,
                false,
                &Typed {
                    path: "~/Projects/app/data.sqlite",
                    ..server
                }
            )
            .as_deref(),
            Some("~/Projects/app/data.sqlite")
        );
        assert_eq!(
            at(
                Engine::Snowflake,
                false,
                &Typed {
                    account: "acme-prod",
                    user: "ada",
                    database: "ANALYTICS",
                    ..Typed::default()
                }
            )
            .as_deref(),
            Some("ada@acme-prod/ANALYTICS")
        );
        for engine in Engine::ALL {
            assert_eq!(at(engine, false, &Typed::default()), None, "{engine:?}");
        }
        // A user on its own points nowhere.
        assert_eq!(
            at(
                Engine::Postgres,
                false,
                &Typed {
                    user: "ada",
                    ..Typed::default()
                }
            ),
            None
        );
    }

    #[test]
    fn a_new_connection_starts_read_only_and_a_copy_keeps_its_mode() {
        assert_eq!(starting_mode(None), Mode::ReadOnly);
        for mode in Mode::ALL {
            assert_eq!(starting_mode(Some(mode)), mode);
        }
    }

    #[test]
    fn a_blank_field_says_what_blank_means_for_the_engine() {
        let postgres = placeholders(Target::built_in(Engine::Postgres));
        assert_eq!(postgres.port, "5432");
        assert_eq!(postgres.database, "postgres");
        assert_eq!(postgres.user, "System login name");
        let beside_a_service = from_the_service(postgres);
        assert_eq!(beside_a_service.host, "From the service");
        assert_eq!(beside_a_service.user, "From the service");
        assert_eq!(beside_a_service.database, "From the service");
        assert_eq!(beside_a_service.port, "Service");
        assert_eq!(beside_a_service.name, "Database, else the service");
        assert_eq!(
            root_certificate_placeholder(SslMode::Require, true),
            "From the service"
        );
        assert_eq!(
            root_certificate_placeholder(SslMode::Require, false),
            "System trust store"
        );
        assert_eq!(
            root_certificate_placeholder(SslMode::VerifyFull, true),
            "Service, else system trust store"
        );
        assert_eq!(
            placeholders(Target::built_in(Engine::MongoDb)).user,
            "Optional"
        );
        assert_eq!(
            placeholders(Target::built_in(Engine::Redis)).name,
            "Named after the host"
        );
        assert_eq!(
            placeholders(Target::built_in(Engine::Turso)).name,
            "Named after the file"
        );
        assert_eq!(
            placeholders(Target::built_in(Engine::DuckDb)).path,
            "Leave blank for a temporary database"
        );
        assert_eq!(placeholders(Target::built_in(Engine::Snowflake)).port, "");
    }

    #[test]
    fn a_duplicate_name_does_not_collide_with_one_already_there() {
        assert_eq!(duplicate_profile_name("Prod", &[]), "Prod copy");
        assert_eq!(
            duplicate_profile_name("Prod", &["Prod copy".to_string()]),
            "Prod copy 2"
        );
        assert_eq!(
            duplicate_profile_name(
                "Prod",
                &["Prod copy".to_string(), "Prod copy 2".to_string()]
            ),
            "Prod copy 3"
        );
        // Unrelated names are not what it is dodging.
        assert_eq!(
            duplicate_profile_name("Prod", &["Staging".to_string()]),
            "Prod copy"
        );
    }

    #[test]
    fn a_password_command_is_read_only_where_the_login_runs_one_and_blank_is_none() {
        let typed = |engine| typed_command(Target::built_in(engine), " printf %s token ");
        assert_eq!(typed(Engine::Postgres).as_deref(), Some("printf %s token"));
        assert_eq!(typed(Engine::Redis).as_deref(), Some("printf %s token"));
        assert_eq!(typed(Engine::MongoDb), None);
        assert_eq!(typed(Engine::Sqlite), None);
        let plugin = Target {
            engine: Engine::Postgres,
            driver: Driver::Plugin(odbc()),
        };
        assert_eq!(
            typed_command(plugin, "printf %s token").as_deref(),
            Some("printf %s token")
        );
        assert_eq!(
            typed_command(Target::built_in(Engine::Postgres), "  "),
            None
        );
    }

    #[test]
    fn a_password_command_takes_the_place_of_the_password_and_its_keychain_entry() {
        let command = || Some("printf %s token".to_string());
        let (password, with) = login("hunter2".into(), command(), "").unwrap();
        // Blank expiry runs it at every login.
        assert_eq!(
            with,
            Some(PasswordCommand {
                command: "printf %s token".into(),
                expires: 0,
            })
        );
        let config = ConnectionConfig::postgres(ServerConfig {
            password,
            password_command: with,
            ..ServerConfig::default()
        });
        assert_eq!(password_to_persist(&config, Origin::Form), None);

        assert_eq!(
            login(String::new(), command(), "900")
                .unwrap()
                .1
                .unwrap()
                .expires,
            900
        );
        assert_eq!(
            login(String::new(), command(), "15m"),
            Err("Expires after must be a whole number of seconds.".into())
        );
        // Without a command the expiry is not read, and the password is kept.
        assert_eq!(
            login("hunter2".into(), None, "15m"),
            Ok(("hunter2".into(), None))
        );
    }

    #[test]
    fn a_blank_password_says_what_blank_means() {
        assert_eq!(password_placeholder(false, false), "Optional");
        assert_eq!(password_placeholder(false, true), "Unchanged");
        assert_eq!(password_placeholder(true, true), "From the command");
    }

    #[test]
    fn the_environment_password_is_never_copied_into_the_keychain() {
        let server = |password: &str| ServerConfig {
            host: "db.example".to_string(),
            port: None,
            database: "app".to_string(),
            user: "dbdelve".to_string(),
            password: password.to_string(),
            password_command: None,
            sslmode: SslMode::default(),
            root_certificate: None,
            client_certificate: None,
            client_key: None,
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
        };
        let typed = ConnectionConfig::postgres(server("hunter2"));
        assert_eq!(password_to_persist(&typed, Origin::Form), Some("hunter2"));
        // `PGPASSWORD` belongs to the shell that set it.
        assert_eq!(password_to_persist(&typed, Origin::Environment), None);
        // Blank is a valid password; an empty keychain item is not how one is
        // recorded.
        assert_eq!(
            password_to_persist(&ConnectionConfig::MySql(server("")), Origin::Form),
            None
        );
        assert_eq!(
            password_to_persist(
                &ConnectionConfig::Sqlite {
                    path: "/tmp/dbdelve.db".to_string(),
                    statement_timeout: 0
                },
                Origin::Form
            ),
            None
        );
        // An account signs in with a key file the profile only points at, so
        // there is no secret for the Keychain to hold.
        let account = ConnectionConfig::Snowflake(crate::db::SnowflakeConfig {
            database: "ANALYTICS".to_string(),
            private_key: "/Users/dev/.ssh/snowflake.p8".to_string(),
            ..Default::default()
        });
        assert_eq!(password_to_persist(&account, Origin::Form), None);
        assert_eq!(default_profile_name(&account), "ANALYTICS");
    }

    #[test]
    fn a_typed_key_passphrase_goes_to_the_keychain_and_blank_is_none() {
        let tunnelled = |passphrase: &str| {
            ConnectionConfig::MySql(ServerConfig {
                ssm: None,
                ssh: Some(SshTunnel {
                    host: "bastion".into(),
                    passphrase: passphrase.into(),
                    ..SshTunnel::default()
                }),
                ..ServerConfig::default()
            })
        };
        assert_eq!(
            passphrase_to_persist(&tunnelled("correct horse")),
            Some("correct horse")
        );
        assert_eq!(passphrase_to_persist(&tunnelled("")), None);
        assert_eq!(
            passphrase_to_persist(&ConnectionConfig::MySql(ServerConfig::default())),
            None
        );
    }

    #[test]
    fn a_typed_ssh_password_goes_to_the_keychain_and_dropping_the_tunnel_drops_it() {
        let tunnelled = |password: &str| {
            ConnectionConfig::MySql(ServerConfig {
                ssm: None,
                ssh: Some(SshTunnel {
                    host: "bastion".into(),
                    password: password.into(),
                    ..SshTunnel::default()
                }),
                ..ServerConfig::default()
            })
        };
        let direct = ConnectionConfig::MySql(ServerConfig::default());
        assert_eq!(
            ssh_password_to_persist(&tunnelled("hunter2")).map(|ssh| ssh.password.as_str()),
            Some("hunter2")
        );
        assert_eq!(ssh_password_to_persist(&tunnelled("")), None);
        assert_eq!(ssh_password_to_persist(&direct), None);

        assert!(drops_saved_ssh_password(&tunnelled(""), &direct));
        let elsewhere = |field: fn(&mut SshTunnel)| {
            let mut config = tunnelled("");
            field(config.ssh_mut().unwrap());
            config
        };
        for moved in [
            elsewhere(|ssh| ssh.host = "other".into()),
            elsewhere(|ssh| ssh.port = Some(2222)),
            elsewhere(|ssh| ssh.user = "root".into()),
        ] {
            assert!(drops_saved_ssh_password(&tunnelled(""), &moved));
        }
        assert!(!drops_saved_ssh_password(
            &tunnelled(""),
            &elsewhere(|ssh| ssh.identity_file = Some("~/.ssh/k".into()))
        ));
        // Blank on the form keeps the saved one.
        assert!(!drops_saved_ssh_password(
            &tunnelled("hunter2"),
            &tunnelled("")
        ));
        assert!(!drops_saved_ssh_password(&direct, &tunnelled("hunter2")));
    }

    #[test]
    fn a_typed_proxy_password_goes_to_the_keychain_and_blank_is_none() {
        let proxied = |password: Option<&str>| {
            ConnectionConfig::MySql(ServerConfig {
                proxy: Some(Proxy {
                    host: "proxy".into(),
                    port: 1080,
                    user: "relay".into(),
                    password: password.map(str::to_string),
                    ..Default::default()
                }),
                ..ServerConfig::default()
            })
        };
        assert_eq!(
            proxy_password_to_persist(&proxied(Some("correct horse"))),
            Some("correct horse")
        );
        assert_eq!(proxy_password_to_persist(&proxied(Some(""))), None);
        assert_eq!(proxy_password_to_persist(&proxied(None)), None);
        assert_eq!(
            proxy_password_to_persist(&ConnectionConfig::MySql(ServerConfig::default())),
            None
        );
    }

    #[test]
    fn a_saved_proxy_password_is_filled_only_for_a_proxy_with_a_user() {
        let proxy = |user: &str, password: Option<&str>| Proxy {
            host: "proxy".into(),
            port: 1080,
            user: user.into(),
            password: password.map(str::to_string),
            ..Default::default()
        };
        assert!(wants_saved_proxy_password(&proxy("relay", None)));
        assert!(wants_saved_proxy_password(&proxy("relay", Some(""))));
        assert!(!wants_saved_proxy_password(&proxy("relay", Some("typed"))));
        assert!(!wants_saved_proxy_password(&proxy("", None)));
    }

    #[test]
    fn only_an_edit_that_drops_a_proxy_user_deletes_its_saved_password() {
        let proxied = |user: &str| {
            ConnectionConfig::MySql(ServerConfig {
                proxy: Some(Proxy {
                    host: "proxy".into(),
                    port: 1080,
                    user: user.into(),
                    ..Default::default()
                }),
                ..ServerConfig::default()
            })
        };
        let direct = ConnectionConfig::MySql(ServerConfig::default());
        let ssh = ConnectionConfig::MySql(ServerConfig {
            ssh: Some(SshTunnel {
                host: "bastion".into(),
                ..Default::default()
            }),
            ..ServerConfig::default()
        });
        for (old, new, drops) in [
            (&direct, &proxied("relay"), false),
            (&direct, &direct, false),
            (&proxied("relay"), &ssh, true),
            (&proxied("relay"), &direct, true),
            (&proxied("relay"), &proxied("relay"), false),
            (&proxied("relay"), &proxied(""), true),
            (&proxied(""), &direct, false),
            (&proxied(""), &proxied(""), false),
        ] {
            assert_eq!(
                drops_saved_proxy_password(old, new),
                drops,
                "{:?} -> {:?}",
                old.proxy(),
                new.proxy()
            );
        }
    }

    #[test]
    fn a_plugin_profiles_password_goes_to_the_keychain_like_a_servers() {
        let plugin = Box::leak(Box::new(crate::db::plugin::Plugin {
            id: "odbc".into(),
            name: "ODBC".into(),
            version: "1".into(),
            executable: "dbdelve-odbc".into(),
        }));
        let external = |password: &str| {
            ConnectionConfig::External(crate::db::ExternalConfig {
                options: Default::default(),
                plugin,
                speaks: crate::db::Engine::Generic,
                connection: "DRIVER=Db2;HOSTNAME=h;PORT=50000".into(),
                user: "a@b.example".into(),
                password: password.into(),
                statement_timeout: 0,
                ssm: None,
                proxy: None,
                kubernetes: None,
                ssh: None,
            })
        };
        assert_eq!(
            password_to_persist(&external("hunter2"), Origin::Form),
            Some("hunter2")
        );
        assert_eq!(password_to_persist(&external(""), Origin::Form), None);
        assert_eq!(default_profile_name(&external("")), "ODBC (Generic SQL)");
    }

    fn odbc() -> &'static Plugin {
        Box::leak(Box::new(Plugin {
            id: "odbc".into(),
            name: "ODBC".into(),
            version: "1".into(),
            executable: "dbdelve-odbc".into(),
        }))
    }

    fn odbc_config(connection: &str, ssh: Option<SshTunnel>) -> ExternalConfig {
        ExternalConfig {
            options: Default::default(),
            plugin: odbc(),
            speaks: Engine::Generic,
            connection: connection.into(),
            user: "a@b.example".into(),
            password: String::new(),
            statement_timeout: 0,
            ssh,
            ssm: None,
            proxy: None,
            kubernetes: None,
        }
    }

    #[test]
    fn a_connection_string_saves_through_a_tunnel_only_where_its_endpoint_is_found() {
        let bastion = || {
            Some(SshTunnel {
                host: "bastion".into(),
                ..SshTunnel::default()
            })
        };
        let string = "DRIVER=Db2;HOSTNAME=h;PORT=50000";
        let saved = checked_external(odbc_config(string, bastion())).unwrap();
        assert_eq!(saved.connection, string);
        assert_eq!(saved.ssh, bastion());
        assert_eq!(
            checked_external(odbc_config("Db2Dev", bastion())).map(|_| ()),
            Err(
                "A DSN keeps its server's address in odbc.ini, where DBDelve cannot route it \
                 through a tunnel. Write the connection string out to use one."
                    .into()
            )
        );
        assert!(checked_external(odbc_config("Db2Dev", None)).is_ok());
        assert_eq!(
            checked_external(odbc_config("", None)).map(|_| ()),
            Err("DSN or connection string is required.".into())
        );
    }

    #[test]
    fn a_connection_string_saves_through_a_proxy_only_where_its_endpoint_is_found() {
        let proxied = |connection| ExternalConfig {
            proxy: Some(Proxy {
                host: "proxy".into(),
                port: 1080,
                ..Proxy::default()
            }),
            ..odbc_config(connection, None)
        };
        assert!(checked_external(proxied("DRIVER=Db2;HOSTNAME=h;PORT=50000")).is_ok());
        assert!(
            checked_external(proxied("Db2Dev"))
                .unwrap_err()
                .starts_with("A DSN keeps its server's address in odbc.ini")
        );
    }

    #[test]
    fn a_password_in_the_string_is_refused_and_a_blank_one_in_its_field_is_not() {
        let refused = checked_external(odbc_config("DRIVER=Db2;HOSTNAME=h;PWD=x", None));
        assert!(
            refused.unwrap_err().ends_with(
                "Put the password in the Password field, which is kept in the Keychain."
            )
        );
        // Hard rule 5: a blank password and a user with an `@` are a profile.
        let saved = checked_external(odbc_config("DRIVER=Db2;HOSTNAME=h;PORT=50000", None));
        let saved = saved.unwrap();
        assert_eq!(
            (saved.user.as_str(), saved.password.as_str()),
            ("a@b.example", "")
        );
        assert_eq!(
            default_profile_name(&ConnectionConfig::External(saved)),
            "ODBC (Generic SQL)"
        );
    }

    #[test]
    fn the_tunnel_line_names_the_endpoint_and_the_keys_it_rewrites() {
        assert_eq!(
            tunnel_line("DRIVER=Db2;HOSTNAME=db.example.com;PORT=50000").as_deref(),
            Ok(
                "The tunnel forwards to db.example.com:50000; HOSTNAME and PORT are pointed at \
                it when connecting."
            )
        );
        assert_eq!(
            tunnel_line("DRIVER={ODBC Driver 18 for SQL Server};Server=sql.internal,1433")
                .as_deref(),
            Ok(
                "The tunnel forwards to sql.internal:1433; Server is pointed at it when \
                connecting."
            )
        );
        assert_eq!(
            tunnel_line("DRIVER=Db2;HOSTNAME=db.example.com"),
            Err(
                "Name the port (PORT=…, or Server=host,port) so the tunnel knows where to \
                 forward."
                    .into()
            )
        );
    }

    #[test]
    fn a_plugin_speaks_sql_with_a_session_hold_generic_first() {
        let offered = dialects();
        assert_eq!(offered[0], Engine::Generic);
        for engine in [Engine::ClickHouse, Engine::MongoDb, Engine::Redis] {
            assert!(!offered.contains(&engine), "{engine:?}");
        }
        assert!(offered.contains(&Engine::Postgres));
    }

    #[test]
    fn the_reported_dbms_suggests_a_dialect_only_when_it_differs() {
        let reported = |dbms: &str| Reported {
            dbms: dbms.into(),
            driver: "psqlodbcw.so".into(),
        };
        assert_eq!(
            suggested_dialect(Engine::Generic, &reported("PostgreSQL")),
            Some(Engine::Postgres)
        );
        assert_eq!(
            suggested_dialect(Engine::Postgres, &reported("PostgreSQL")),
            None
        );
        assert_eq!(
            suggested_dialect(Engine::Generic, &reported("Oracle")),
            Some(Engine::Oracle)
        );
        assert_eq!(suggested_dialect(Engine::Oracle, &reported("Oracle")), None);
        assert_eq!(
            suggested_dialect(Engine::Generic, &reported("DB2/LINUXX8664")),
            None
        );
        assert_eq!(
            reported("PostgreSQL").sentence(),
            "Connected to PostgreSQL through psqlodbcw.so."
        );
    }

    #[test]
    fn a_plugin_form_points_at_its_dsn_or_the_endpoint_never_the_string() {
        let target = Target {
            engine: Engine::Generic,
            driver: Driver::Plugin(odbc()),
        };
        let at = |connection: &str, tunnel| {
            summary(
                target,
                false,
                &Typed {
                    connection,
                    user: "a@b.example",
                    tunnel,
                    ..Typed::default()
                },
            )
        };
        assert_eq!(at("Db2Dev", None).as_deref(), Some("a@b.example@Db2Dev"));
        assert_eq!(
            at("DRIVER=Db2;HOSTNAME=h;PORT=50000;PWD=x", Some("bastion")).as_deref(),
            Some("a@b.example@h:50000 via bastion")
        );
        assert_eq!(at("DRIVER=Unknown;Opaque=1", None), None);
        assert_eq!(at("", None), None);

        let blank = placeholders(target);
        assert_eq!(blank.name, "ODBC (Generic SQL)");
        assert_eq!(blank.user, "Optional");
    }

    #[test]
    fn a_service_is_where_a_form_with_no_host_points() {
        let typed = Typed {
            service: Some("harness"),
            ..Typed::default()
        };
        assert_eq!(
            summary(Target::built_in(Engine::Postgres), false, &typed).as_deref(),
            Some("service harness")
        );
        let typed = Typed {
            host: "db.internal",
            port: "6432",
            ..typed
        };
        assert_eq!(
            summary(Target::built_in(Engine::Postgres), false, &typed).as_deref(),
            Some("db.internal:6432")
        );
    }

    #[test]
    fn half_a_client_certificate_is_kept_only_beside_a_service_that_may_finish_it() {
        let half = |certificate: Option<&str>, key: Option<&str>, service| {
            typed_client_identity(certificate.map(Into::into), key.map(Into::into), service)
        };
        assert!(half(Some("/c.pem"), None, false).is_err());
        assert!(half(None, Some("/k.pem"), false).is_err());
        assert_eq!(
            half(Some("/c.pem"), None, true),
            Ok((Some("/c.pem".into()), None))
        );
        assert_eq!(
            half(None, Some("/k.pem"), true),
            Ok((None, Some("/k.pem".into())))
        );
    }

    #[test]
    fn a_root_certificate_is_kept_beside_a_service_unless_the_mode_is_disable() {
        assert!(!consults_root_certificate(SslMode::Prefer, None));
        assert!(!consults_root_certificate(SslMode::Require, None));
        assert!(consults_root_certificate(SslMode::VerifyFull, None));
        assert!(consults_root_certificate(SslMode::Prefer, Some("harness")));
        assert!(consults_root_certificate(SslMode::Require, Some("harness")));
        assert!(!consults_root_certificate(
            SslMode::Disable,
            Some("harness")
        ));
    }

    #[test]
    fn the_line_under_the_selector_says_what_a_service_can_change() {
        let prefer = encryption_explanation(SslMode::Prefer, Some("harness"));
        assert!(prefer.contains("service or PGSSLMODE"), "{prefer}");
        assert!(prefer.contains("If neither sets one"), "{prefer}");
        let require = encryption_explanation(SslMode::Require, Some("harness"));
        assert!(require.contains("checked as Verify CA"), "{require}");
        assert_eq!(
            encryption_explanation(SslMode::Require, None),
            SslMode::Require.explanation()
        );
        assert_eq!(
            encryption_explanation(SslMode::Prefer, None),
            SslMode::Prefer.explanation()
        );
        assert_eq!(
            encryption_explanation(SslMode::VerifyFull, Some("harness")),
            SslMode::VerifyFull.explanation()
        );
    }

    #[test]
    fn a_profile_with_only_a_service_is_named_after_it() {
        let config = ConnectionConfig::Postgres(PostgresConfig {
            service: Some("harness".into()),
            ..Default::default()
        });
        assert_eq!(default_profile_name(&config), "harness");
        assert_eq!(config.endpoint(), "service harness");
    }

    #[test]
    fn a_server_left_to_pick_the_database_is_named_after_its_host() {
        let mut server = ServerConfig {
            host: "db.example".to_string(),
            database: "app".to_string(),
            ..Default::default()
        };
        assert_eq!(
            default_profile_name(&ConnectionConfig::postgres(server.clone())),
            "app"
        );
        server.database.clear();
        assert_eq!(
            default_profile_name(&ConnectionConfig::SqlServer(server)),
            "db.example"
        );
    }

    #[test]
    fn kubernetes_summary_default_name_and_external_checks_use_resource() {
        let k8s_summary = summary(
            Target::built_in(Engine::Postgres),
            false,
            &Typed {
                user: "ada",
                database: "orders",
                tunnel: Some("prod"),
                k8s_place: Some("db/pg-rw:5432"),
                ..Typed::default()
            },
        );
        assert_eq!(
            k8s_summary.as_deref(),
            Some("ada@db/pg-rw:5432/orders via prod")
        );
        assert_eq!(
            summary(
                Target::built_in(Engine::Postgres),
                false,
                &Typed {
                    user: "ada",
                    k8s_place: Some(""),
                    ..Typed::default()
                }
            ),
            None
        );

        let k8s = k8s::test_tunnel();
        assert_eq!(
            default_profile_name(&ConnectionConfig::postgres(ServerConfig {
                host: "localhost".into(),
                kubernetes: Some(k8s.clone()),
                ..Default::default()
            })),
            "pg-rw"
        );
        assert_eq!(
            default_profile_name(&ConnectionConfig::Redis(ServerConfig {
                host: "localhost".into(),
                database: "0".into(),
                kubernetes: Some(k8s.clone()),
                ..Default::default()
            })),
            "pg-rw"
        );

        assert!(Transport::Kubernetes.offered(Target::built_in(Engine::Postgres)));
        assert!(!Transport::Kubernetes.offered(Target::built_in(Engine::MongoDb)));

        let k8s_odbc = ExternalConfig {
            kubernetes: Some(k8s),
            ..odbc_config("DRIVER=Db2;HOSTNAME=localhost;PORT=50000", None)
        };
        assert_eq!(
            summary(
                Target {
                    engine: k8s_odbc.speaks,
                    driver: Driver::Plugin(k8s_odbc.plugin)
                },
                false,
                &Typed {
                    connection: &k8s_odbc.connection,
                    tunnel: Some("prod"),
                    k8s_place: Some("db/db2:50001"),
                    ..Typed::default()
                },
            )
            .as_deref(),
            Some("db/db2:50001 via prod")
        );
        assert!(checked_external(k8s_odbc).is_ok());
        assert!(
            checked_external(ExternalConfig {
                kubernetes: Some(K8sTunnel {
                    resource: "db2".into(),
                    remote_port: 50000,
                    ..k8s::test_tunnel()
                }),
                ..odbc_config("Db2Dev", None)
            })
            .is_err()
        );
    }
}
