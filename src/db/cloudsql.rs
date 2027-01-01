//! Google Cloud SQL through the user's own `cloud-sql-proxy` v2, run on a
//! loopback port the way `k8s.rs` runs `kubectl port-forward`.

use std::ffi::{OsStr, OsString};
use std::io;
use std::net::{Ipv4Addr, SocketAddr, TcpListener};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

use super::k8s::{Said, drain_pipe, drained_stderr, find_on_path, flag_arg, is_executable_file};
use super::{DbError, plain_error};

/// Generous: `--run-connection-test` waits on the Admin API and a TLS
/// handshake with the instance before the proxy reports back.
const READY_WITHIN: Duration = Duration::from_secs(30);
const EXPLAINED_WITHIN: Duration = Duration::from_millis(500);
const DISCOVERY_WITHIN: Duration = Duration::from_secs(30);
const KEPT_LINES: usize = 20;
const TEST_PASSED: &str = "Connection test passed";

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum CloudSqlIp {
    #[default]
    Public,
    Private,
    Psc,
}

impl CloudSqlIp {
    pub const ALL: [Self; 3] = [Self::Public, Self::Private, Self::Psc];

    pub fn label(self) -> &'static str {
        match self {
            Self::Public => crate::i18n::t("db.cloudsql.public"),
            Self::Private => crate::i18n::t("db.cloudsql.private"),
            Self::Psc => "PSC",
        }
    }

    /// Stored as this slug rather than as a serde enum, so a value written by
    /// a newer build costs that one profile at connect, not the whole file.
    pub fn slug(self) -> &'static str {
        match self {
            Self::Public => "public",
            Self::Private => "private",
            Self::Psc => "psc",
        }
    }

    fn of_slug(slug: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|ip| ip.slug() == slug)
    }

    fn flag(self) -> Option<&'static str> {
        match self {
            Self::Public => None,
            Self::Private => Some("--private-ip"),
            Self::Psc => Some("--psc"),
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CloudSqlTunnel {
    /// `project:region:instance`, or `domain:project:region:instance`.
    pub instance: String,
    /// A `CloudSqlIp` slug; blank is public.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub ip: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub proxy: Option<PathBuf>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gcloud: Option<PathBuf>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub credentials_file: Option<PathBuf>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub impersonate: String,
}

impl CloudSqlTunnel {
    pub fn ip_kind(&self) -> Result<CloudSqlIp, String> {
        let slug = self.ip.trim();
        if slug.is_empty() {
            return Ok(CloudSqlIp::Public);
        }
        CloudSqlIp::of_slug(slug).ok_or_else(|| {
            "This connection's Cloud SQL IP type was saved by a newer DBDelve.".to_string()
        })
    }

    pub fn endpoint(&self) -> String {
        let instance = self.instance.trim();
        match self.ip_kind() {
            Ok(CloudSqlIp::Public) | Err(_) => instance.to_string(),
            Ok(ip) => format!("{instance} · {} IP", ip.label().to_lowercase()),
        }
    }

    pub fn validate(&self) -> Result<(), String> {
        validate_instance(&self.instance)?;
        self.ip_kind()?;
        if !self.impersonate.trim().is_empty() && !is_service_account_chain(&self.impersonate) {
            return Err("Impersonate takes service account emails, separated by commas.".into());
        }
        for (path, label) in [
            (&self.proxy, "cloud-sql-proxy path"),
            (&self.gcloud, "gcloud path"),
            (&self.credentials_file, "Credentials file"),
        ] {
            if path.as_ref().is_some_and(|p| p.as_os_str().is_empty()) {
                return Err(format!("{label} is not valid."));
            }
        }
        Ok(())
    }
}

/// An allowlist, not a denylist: the proxy reads `instance?key=value` as
/// per-instance flags, so `?address=0.0.0.0` would open the listener to the
/// network whatever `--address` says.
pub fn validate_instance(raw: &str) -> Result<(), String> {
    let instance = raw.trim();
    if instance.is_empty() {
        return Err("Instance is required, as project:region:instance.".into());
    }
    let parts = instance.split(':').collect::<Vec<_>>();
    let (domain, rest) = match parts.len() {
        3 => (None, &parts[..]),
        4 => (Some(parts[0]), &parts[1..]),
        _ => return Err("Instance must read project:region:instance.".into()),
    };
    if domain.is_some_and(|domain| !is_name(domain, true))
        || !rest.iter().all(|p| is_name(p, false))
    {
        return Err("Instance must read project:region:instance, in lower-case letters, digits and hyphens.".into());
    }
    Ok(())
}

pub fn validate_project(raw: &str) -> Result<(), String> {
    let project = raw.trim();
    let valid = match project.split_once(':') {
        Some((domain, name)) => is_name(domain, true) && is_name(name, false),
        None => is_name(project, false),
    };
    if valid {
        Ok(())
    } else {
        Err("Project must be a project id, in lower-case letters, digits and hyphens.".into())
    }
}

fn is_name(part: &str, dots: bool) -> bool {
    !part.is_empty()
        && !part.starts_with(['-', '.'])
        && part
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-' || (dots && c == '.'))
}

fn is_service_account_chain(raw: &str) -> bool {
    raw.split(',').all(|account| {
        let account = account.trim();
        !account.is_empty()
            && !account.starts_with('-')
            && account.contains('@')
            && account
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '@' | '.' | '-' | '_'))
    })
}

fn no_proxy() -> String {
    "Could not find cloud-sql-proxy on PATH. Choose the executable under Advanced if the desktop app cannot find it."
        .into()
}

fn no_gcloud() -> String {
    "Could not find gcloud on PATH. Choose the executable under Advanced, or type the instance."
        .into()
}

/// A path as typed, `~` expanded: the proxy and the OS take it literally.
fn home_expanded(path: &Path) -> PathBuf {
    path.to_str()
        .map_or_else(|| path.to_path_buf(), crate::store::home_expanded)
}

fn resolve(
    explicit: Option<&Path>,
    names: &[&str],
    tool: &str,
    not_found: fn() -> String,
) -> Result<PathBuf, String> {
    if let Some(path) = explicit.filter(|p| !p.as_os_str().is_empty()) {
        let expanded = home_expanded(path);
        let found = if expanded.components().count() > 1 || expanded.is_absolute() {
            is_executable_file(&expanded).then_some(expanded)
        } else {
            find_on_path(&expanded)
        };
        return found.ok_or_else(|| format!("Could not find {tool} at {}.", path.display()));
    }
    names
        .iter()
        .find_map(|name| find_on_path(Path::new(name)))
        .ok_or_else(not_found)
}

pub fn resolve_proxy(explicit: Option<&Path>) -> Result<PathBuf, String> {
    let names: &[&str] = if cfg!(windows) {
        &["cloud-sql-proxy.exe"]
    } else {
        &["cloud-sql-proxy"]
    };
    resolve(explicit, names, "cloud-sql-proxy", no_proxy)
}

pub fn resolve_gcloud(explicit: Option<&Path>) -> Result<PathBuf, String> {
    let names: &[&str] = if cfg!(windows) {
        &["gcloud.cmd", "gcloud.exe"]
    } else {
        &["gcloud"]
    };
    resolve(explicit, names, "gcloud", no_gcloud)
}

/// Every `CSQL_PROXY_*` variable is a flag the proxy would take: an extra
/// instance, a private IP, a config file. Go reads them without regard to
/// case on Windows, so neither does this.
fn proxy_variables() -> Vec<OsString> {
    std::env::vars_os()
        .map(|(name, _)| name)
        .filter(|name| is_proxy_variable(name))
        .collect()
}

fn is_proxy_variable(name: &OsStr) -> bool {
    name.as_encoded_bytes()
        .get(..11)
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case(b"CSQL_PROXY_"))
}

pub(crate) fn proxy_args(config: &CloudSqlTunnel, port: u16) -> Result<Vec<OsString>, String> {
    let mut args = vec![
        OsString::from("--address=127.0.0.1"),
        OsString::from(format!("--port={port}")),
        OsString::from("--run-connection-test"),
    ];
    if let Some(flag) = config.ip_kind()?.flag() {
        args.push(OsString::from(flag));
    }
    if let Some(file) = config
        .credentials_file
        .as_deref()
        .filter(|p| !p.as_os_str().is_empty())
    {
        args.push(flag_arg(
            "--credentials-file",
            home_expanded(file).as_os_str(),
        ));
    }
    // Each account as validated: a space after a comma would reach Google as
    // part of the account's name.
    let impersonate = config
        .impersonate
        .split(',')
        .map(str::trim)
        .filter(|account| !account.is_empty())
        .collect::<Vec<_>>()
        .join(",");
    if !impersonate.is_empty() {
        args.push(flag_arg(
            "--impersonate-service-account",
            impersonate.as_ref(),
        ));
    }
    args.push(OsString::from("--"));
    args.push(OsString::from(config.instance.trim()));
    Ok(args)
}

/// The proxy's plain log line, with its timestamp, for the port we chose:
/// `2026/12/18 20:06:21 [p:r:i] Listening on 127.0.0.1:54321`.
pub(crate) fn listens_on(line: &str, port: u16) -> bool {
    line.trim_end()
        .ends_with(&format!("] Listening on 127.0.0.1:{port}"))
}

/// The proxy prints Listening and "ready for new connections" before its
/// connection test runs, so only a pass after our port's Listening line is
/// ready.
pub(super) fn heard(said: &mut Said, line: &str, port: u16) {
    if listens_on(line, port) {
        said.local_port = Some(port);
    } else if said.local_port.is_some() && line.trim_end().ends_with(TEST_PASSED) {
        said.ready = true;
    }
}

/// The proxy's own words for why it stopped, from its terminal error line,
/// with a plain-language hint in front where the cause is a known one.
pub(crate) fn reason(said: &str) -> String {
    let terminal = said
        .lines()
        .rev()
        .find_map(|line| line.split_once("terminal error: ").map(|(_, why)| why))
        .or_else(|| said.lines().rev().find(|line| !line.trim().is_empty()))
        .unwrap_or_default()
        .trim();
    let hint = if terminal.contains("could not find default credentials") {
        Some("Sign in with gcloud auth application-default login, or choose a credentials file.")
    } else if terminal.contains("SERVICE_DISABLED") || terminal.contains("accessNotConfigured") {
        Some("Enable the Cloud SQL Admin API for the project.")
    } else if terminal.contains("Error 403") || terminal.contains("NOT_AUTHORIZED") {
        Some("The account needs the Cloud SQL Client role on the project.")
    } else if terminal.contains("does not have IP of type") {
        Some("The instance has no address of that type; pick another under IP.")
    } else if terminal.contains("could not listen to address") {
        Some("The local port was taken; connect again.")
    } else {
        None
    };
    match hint {
        Some(hint) if terminal.is_empty() => hint.to_string(),
        Some(hint) => format!("{hint}\n{terminal}"),
        None => terminal.to_string(),
    }
}

pub(super) struct Tunnel {
    local: SocketAddr,
    instance: String,
    said: Arc<Mutex<Said>>,
    process: Mutex<Child>,
    #[cfg(windows)]
    _job: std::os::windows::io::OwnedHandle,
}

enum Ready {
    Passed,
    Exited(ExitStatus),
    TimedOut,
}

impl Tunnel {
    pub fn open(config: &CloudSqlTunnel) -> Result<Self, DbError> {
        let started = Instant::now();
        let opened = Self::opened(config);
        let elapsed = started.elapsed();
        match opened {
            Ok(tunnel) => {
                tracing::info!(?elapsed, "cloud sql proxy up");
                Ok(tunnel)
            }
            Err((kind, error)) => {
                tracing::warn!(kind, ?elapsed, "cloud sql proxy failed");
                tracing::debug!("cloud sql proxy failed: {}", error.message);
                Err(error)
            }
        }
    }

    fn opened(config: &CloudSqlTunnel) -> Result<Self, (&'static str, DbError)> {
        config
            .validate()
            .map_err(|error| ("validation", plain_error(error)))?;
        let program = resolve_proxy(config.proxy.as_deref())
            .map_err(|error| ("no proxy", plain_error(error)))?;
        // ponytail: the port is free when we look and taken by the proxy a
        // moment later; another process can win that race, and the proxy then
        // fails saying so. An OS-chosen port in the proxy is the upgrade.
        let port = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
            .and_then(|listener| listener.local_addr())
            .map(|addr| addr.port())
            .map_err(|error| {
                (
                    "port",
                    plain_error(format!("Could not find a free local port: {error}")),
                )
            })?;
        let args = proxy_args(config, port).map_err(|error| ("validation", plain_error(error)))?;
        let instance = config.instance.trim().to_string();
        let mut tunnel = spawn(&program, &args, &instance).map_err(|error| {
            if error.kind() == io::ErrorKind::NotFound {
                ("no proxy", plain_error(no_proxy()))
            } else {
                (
                    "spawn",
                    plain_error(format!("Could not start cloud-sql-proxy: {error}")),
                )
            }
        })?;

        let said = tunnel.said.clone();
        let process = tunnel
            .process
            .get_mut()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let stdout_drain = drain_pipe(
            process.stdout.take().expect("stdout is piped"),
            said.clone(),
            false,
            move |said, line| heard(said, &line, port),
        );
        let stderr_drain = drain_pipe(
            process.stderr.take().expect("stderr is piped"),
            said.clone(),
            true,
            |said, line| {
                if !line.is_empty() {
                    said.lines.push_back(line);
                    if said.lines.len() > KEPT_LINES {
                        // The terminal error comes before Google's long Details
                        // block; it is the line reason() reports.
                        let oldest = said
                            .lines
                            .iter()
                            .position(|kept| !kept.contains("terminal error: "))
                            .unwrap_or(0);
                        said.lines.remove(oldest);
                    }
                }
            },
        );

        let deadline = Instant::now() + READY_WITHIN;
        let ready = loop {
            if let Ok(Some(status)) = process.try_wait() {
                break Ready::Exited(status);
            }
            if said
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .ready
            {
                break Ready::Passed;
            }
            if Instant::now() >= deadline {
                break Ready::TimedOut;
            }
            thread::sleep(Duration::from_millis(20));
        };

        match ready {
            Ready::Passed => {
                drop(stdout_drain);
                drop(stderr_drain);
                tunnel.said().lines.clear();
                tunnel.local = SocketAddr::from((Ipv4Addr::LOCALHOST, port));
                Ok(tunnel)
            }
            Ready::Exited(status) => {
                drop(stdout_drain);
                drained_stderr(stderr_drain, &tunnel.said);
                let said = tunnel.said().shown_all();
                let message = if said.is_empty() {
                    format!("Cloud SQL proxy for {instance} failed: it exited ({status}).")
                } else {
                    format!("Cloud SQL proxy for {instance} failed: {}", reason(&said))
                };
                Err(("proxy exited", plain_error(message)))
            }
            Ready::TimedOut => {
                drop(stdout_drain);
                drop(stderr_drain);
                Err((
                    "timed out",
                    plain_error(format!(
                        "Cloud SQL proxy for {instance} did not pass its connection test within {} seconds.",
                        READY_WITHIN.as_secs()
                    )),
                ))
            }
        }
    }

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
        tracing::warn!("cloud sql proxy found closed");
        let said = self.said().shown_all();
        Err(plain_error(if said.is_empty() {
            format!("Cloud SQL proxy for {} closed.", self.instance)
        } else {
            format!(
                "Cloud SQL proxy for {} closed: {}",
                self.instance,
                reason(&said)
            )
        }))
    }

    pub fn explain(&self, mut error: DbError) -> DbError {
        let deadline = Instant::now() + EXPLAINED_WITHIN;
        loop {
            let said = self.said().shown_all();
            if !said.is_empty() {
                error.message = format!(
                    "{}\nCloud SQL proxy ({}): {}",
                    error.message,
                    self.instance,
                    reason(&said)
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
}

impl Drop for Tunnel {
    fn drop(&mut self) {
        tracing::info!("cloud sql proxy down");
        let process = self
            .process
            .get_mut()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        #[cfg(unix)]
        drop(process.stdin.take());
        #[cfg(windows)]
        let _ = process.kill();
        let _ = process.wait();
    }
}

#[cfg(unix)]
fn spawn(program: &Path, args: &[OsString], instance: &str) -> io::Result<Tunnel> {
    let mut command = Command::new("/bin/sh");
    command
        .args(["-c", super::ssh::WATCHDOG, "sh"])
        .arg(program)
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    for name in proxy_variables() {
        command.env_remove(name);
    }
    super::ssh::unmask_signals(&mut command);
    let process = crate::db::spawn(&mut command)?;
    Ok(Tunnel {
        local: SocketAddr::from((Ipv4Addr::LOCALHOST, 0)),
        instance: instance.to_owned(),
        said: Arc::default(),
        process: Mutex::new(process),
    })
}

#[cfg(windows)]
fn spawn(program: &Path, args: &[OsString], instance: &str) -> io::Result<Tunnel> {
    use std::os::windows::process::CommandExt;

    let mut command = Command::new(program);
    command
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .creation_flags(windows_sys::Win32::System::Threading::CREATE_NO_WINDOW);
    for name in proxy_variables() {
        command.env_remove(name);
    }
    let mut process = crate::db::spawn(&mut command)?;
    match super::ssh::kill_on_close_job(&process) {
        Ok(job) => Ok(Tunnel {
            local: SocketAddr::from((Ipv4Addr::LOCALHOST, 0)),
            instance: instance.to_owned(),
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

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SqlInstance {
    pub connection_name: String,
    pub version: String,
    pub region: String,
    pub state: String,
    pub ips: Vec<CloudSqlIp>,
}

impl SqlInstance {
    /// Whether the instance runs the engine a tile connects to, from the
    /// `POSTGRES_16` / `MYSQL_8_0` / `SQLSERVER_2022_STANDARD` prefix.
    pub fn runs(&self, family: &str) -> bool {
        self.version.starts_with(family)
    }

    /// `POSTGRES_16` as "Postgres 16", `MYSQL_8_0` as "MySQL 8.0".
    pub fn version_label(&self) -> String {
        let (engine, number) = self
            .version
            .split_once('_')
            .unwrap_or((self.version.as_str(), ""));
        let engine = match engine {
            "POSTGRES" => crate::i18n::t("db.cloudsql.postgres"),
            "MYSQL" => "MySQL",
            "SQLSERVER" => crate::i18n::t("db.cloudsql.sql_server"),
            other => other,
        };
        let number = number.replace('_', ".").to_lowercase();
        format!("{engine} {number}").trim().to_string()
    }
}

fn gcloud(gcloud: Option<&Path>, args: &[&str]) -> Result<String, String> {
    let program = resolve_gcloud(gcloud)?;
    let args = args.iter().map(OsString::from).collect::<Vec<_>>();
    super::k8s::run_capture(&program, "gcloud", no_gcloud, &args, DISCOVERY_WITHIN)
}

/// gcloud's configured project; `Ok(None)` when it has none, an error when
/// gcloud itself could not be asked.
pub fn active_project(gcloud_path: Option<&Path>) -> Result<Option<String>, String> {
    let value = gcloud(gcloud_path, &["config", "get-value", "project"])?;
    let value = value.trim();
    Ok(validate_project(value).ok().map(|()| value.to_string()))
}

pub fn list_instances(
    gcloud_path: Option<&Path>,
    project: &str,
) -> Result<Vec<SqlInstance>, String> {
    validate_project(project)?;
    let project = format!("--project={}", project.trim());
    let json = gcloud(
        gcloud_path,
        &[
            "sql",
            "instances",
            "list",
            &project,
            "--format=json(connectionName,databaseVersion,region,state,ipAddresses,settings.ipConfiguration)",
        ],
    )?;
    parse_instances(&json)
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawInstance {
    connection_name: String,
    #[serde(default)]
    database_version: String,
    #[serde(default)]
    region: String,
    #[serde(default)]
    state: String,
    // gcloud may print null rather than leave the field out.
    #[serde(default, deserialize_with = "null_as_empty")]
    ip_addresses: Vec<RawIp>,
    #[serde(default)]
    settings: Option<RawSettings>,
}

fn null_as_empty<'de, D, T>(deserializer: D) -> Result<Vec<T>, D::Error>
where
    D: serde::Deserializer<'de>,
    T: Deserialize<'de>,
{
    Ok(Option::<Vec<T>>::deserialize(deserializer)?.unwrap_or_default())
}

#[derive(Deserialize)]
struct RawIp {
    #[serde(rename = "type", default)]
    kind: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawSettings {
    #[serde(default)]
    ip_configuration: Option<RawIpConfiguration>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawIpConfiguration {
    #[serde(default)]
    psc_config: Option<RawPsc>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawPsc {
    #[serde(default)]
    psc_enabled: bool,
}

pub(crate) fn parse_instances(json: &str) -> Result<Vec<SqlInstance>, String> {
    let raw: Vec<RawInstance> = serde_json::from_str(json)
        .map_err(|_| "gcloud returned instances DBDelve could not read.".to_string())?;
    Ok(raw
        .into_iter()
        .filter(|instance| validate_instance(&instance.connection_name).is_ok())
        .map(|instance| {
            let mut ips = Vec::new();
            if instance.ip_addresses.iter().any(|ip| ip.kind == "PRIMARY") {
                ips.push(CloudSqlIp::Public);
            }
            if instance.ip_addresses.iter().any(|ip| ip.kind == "PRIVATE") {
                ips.push(CloudSqlIp::Private);
            }
            if instance
                .settings
                .and_then(|settings| settings.ip_configuration)
                .and_then(|config| config.psc_config)
                .is_some_and(|psc| psc.psc_enabled)
            {
                ips.push(CloudSqlIp::Psc);
            }
            SqlInstance {
                connection_name: instance.connection_name,
                version: instance.database_version,
                region: instance.region,
                state: instance.state,
                ips,
            }
        })
        .collect())
}

#[cfg(test)]
pub(crate) fn test_tunnel() -> CloudSqlTunnel {
    CloudSqlTunnel {
        instance: "my-proj:europe-west6:db-1".into(),
        ..CloudSqlTunnel::default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_instance_is_three_plain_names_or_a_domain_and_three() {
        for good in [
            "my-proj:europe-west6:db-1",
            "example.com:my-proj:us-central1:db",
        ] {
            assert_eq!(validate_instance(good), Ok(()), "{good}");
        }
        for bad in [
            "",
            "my-proj:db",
            "p:r:i?address=0.0.0.0",
            "p:r:i&port=1",
            "p:r:i=x",
            "p:r:%PATH%",
            "p:r:i x",
            "-p:r:i",
            "P:r:i",
            "a:b:c:d:e",
        ] {
            assert!(validate_instance(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn arguments_are_flag_equals_value_and_the_instance_comes_after_a_separator() {
        let config = CloudSqlTunnel {
            ip: "private".into(),
            credentials_file: Some("/keys/sa.json".into()),
            impersonate: " a@p.iam.gserviceaccount.com , b@p.iam.gserviceaccount.com".into(),
            ..test_tunnel()
        };
        let args = proxy_args(&config, 54321).unwrap();
        let args = args
            .iter()
            .map(|arg| arg.to_str().unwrap())
            .collect::<Vec<_>>();
        assert_eq!(
            args,
            [
                "--address=127.0.0.1",
                "--port=54321",
                "--run-connection-test",
                "--private-ip",
                "--credentials-file=/keys/sa.json",
                "--impersonate-service-account=a@p.iam.gserviceaccount.com,b@p.iam.gserviceaccount.com",
                "--",
                "my-proj:europe-west6:db-1",
            ]
        );
    }

    #[test]
    fn an_ip_type_from_a_newer_build_refuses_the_profile_not_the_file() {
        let config = CloudSqlTunnel {
            ip: "auto".into(),
            ..test_tunnel()
        };
        assert!(config.validate().unwrap_err().contains("newer DBDelve"));
        assert!(proxy_args(&config, 1).is_err());
    }

    #[test]
    fn only_our_port_on_loopback_is_listening() {
        let line = "2026/12/18 20:06:21 [my-proj:europe-west6:db-1] Listening on 127.0.0.1:54321";
        assert!(listens_on(line, 54321));
        assert!(!listens_on(line, 5432));
        assert!(!listens_on(
            "2026/12/18 20:06:21 [p:r:i] Listening on 0.0.0.0:54321",
            54321
        ));
    }

    #[test]
    fn ready_waits_for_the_connection_test_after_our_listening_line() {
        let lines = [
            "2026/12/18 20:06:21 Authorizing with Application Default Credentials",
            "2026/12/18 20:06:21 [p:r:i] Listening on 127.0.0.1:54321",
            "2026/12/18 20:06:21 The proxy has started successfully and is ready for new connections!",
            "2026/12/18 20:06:21 Connection test started",
        ];
        let mut said = Said::default();
        for line in lines {
            heard(&mut said, line, 54321);
        }
        assert!(!said.ready);
        heard(
            &mut said,
            "2026/12/18 20:06:22 Connection test passed",
            54321,
        );
        assert!(said.ready);

        let mut elsewhere = Said::default();
        heard(&mut elsewhere, lines[1], 5432);
        heard(
            &mut elsewhere,
            "2026/12/18 20:06:22 Connection test passed",
            5432,
        );
        assert!(!elsewhere.ready);
    }

    #[test]
    fn a_known_failure_is_explained_and_keeps_the_proxys_words() {
        let said = "2026/12/18 19:13:26 The proxy has encountered a terminal error: unable to start: \
                    error initializing dialer: failed to create default credentials: credentials: \
                    could not find default credentials. See https://cloud.google.com/docs/authentication/external/set-up-adc for more information";
        let reason = reason(said);
        assert!(reason.starts_with("Sign in with gcloud auth application-default login"));
        assert!(reason.contains("unable to start"));
        assert!(!reason.contains("2026/12/18"));
    }

    #[test]
    fn a_disabled_api_asks_to_enable_it_though_google_answers_403() {
        let said = "The proxy has encountered a terminal error: unable to start: googleapi: \
                    Error 403: Cloud SQL Admin API has not been used in project 1 before or it \
                    is disabled., accessNotConfigured";
        assert!(reason(said).starts_with("Enable the Cloud SQL Admin API"));
    }

    #[test]
    fn the_proxy_variables_are_found_whatever_their_case() {
        assert!(is_proxy_variable(OsStr::new("CSQL_PROXY_PRIVATE_IP")));
        assert!(is_proxy_variable(OsStr::new("csql_proxy_address")));
        assert!(!is_proxy_variable(OsStr::new("CSQL_PROXYé_NOT_A_FLAG")));
        assert!(!is_proxy_variable(OsStr::new("CSQL_PROXY")));
    }

    #[test]
    fn an_instance_without_addresses_is_still_listed() {
        let json =
            r#"[{"connectionName":"p:r:pg","databaseVersion":"POSTGRES_16","ipAddresses":null}]"#;
        let instances = parse_instances(json).unwrap();
        assert_eq!(instances.len(), 1);
        assert!(instances[0].ips.is_empty());
    }

    #[test]
    fn instances_say_which_addresses_they_have() {
        let json = r#"[
          {"connectionName":"p:europe-west6:pg","databaseVersion":"POSTGRES_16","region":"europe-west6",
           "state":"RUNNABLE","ipAddresses":[{"ipAddress":"10.0.0.3","type":"PRIVATE"}],
           "settings":{"ipConfiguration":{"pscConfig":{"pscEnabled":true}}}},
          {"connectionName":"p:us-central1:my","databaseVersion":"MYSQL_8_0","region":"us-central1",
           "state":"RUNNABLE","ipAddresses":[{"ipAddress":"34.1.2.3","type":"PRIMARY"}]},
          {"connectionName":"p:r:bad?port=1","databaseVersion":"POSTGRES_16"}
        ]"#;
        let instances = parse_instances(json).unwrap();
        assert_eq!(instances.len(), 2);
        assert_eq!(instances[0].ips, [CloudSqlIp::Private, CloudSqlIp::Psc]);
        assert!(instances[0].runs("POSTGRES"));
        assert_eq!(instances[1].ips, [CloudSqlIp::Public]);
    }
}
