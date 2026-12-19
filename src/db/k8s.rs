use std::collections::VecDeque;
use std::ffi::OsString;
use std::io::{self, Read};
use std::net::{Ipv4Addr, SocketAddr};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

use super::{DbError, plain_error};

const READY_WITHIN: Duration = Duration::from_secs(30);
const EXPLAINED_WITHIN: Duration = Duration::from_millis(500);
const CONTEXTS_WITHIN: Duration = Duration::from_secs(10);
const DISCOVERY_WITHIN: Duration = Duration::from_secs(15);
const KEPT_LINES: usize = 20;
const SHOWN_LINES: usize = 3;
const STDERR_LIMIT: usize = 64 * 1024;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum K8sResourceKind {
    #[default]
    Service,
    Pod,
    Deployment,
    StatefulSet,
}

impl K8sResourceKind {
    pub const ALL: [Self; 4] = [
        Self::Service,
        Self::Pod,
        Self::Deployment,
        Self::StatefulSet,
    ];

    pub fn label(self) -> &'static str {
        match self {
            Self::Service => "Service",
            Self::Pod => "Pod",
            Self::Deployment => "Deployment",
            Self::StatefulSet => "StatefulSet",
        }
    }

    pub fn prefix(self) -> &'static str {
        match self {
            Self::Service => "service",
            Self::Pod => "pod",
            Self::Deployment => "deployment",
            Self::StatefulSet => "statefulset",
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct K8sTunnel {
    pub context: String,
    pub namespace: String,
    #[serde(default)]
    pub resource_kind: K8sResourceKind,
    pub resource: String,
    pub remote_port: u16,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kubeconfig: Option<PathBuf>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kubectl: Option<PathBuf>,
}

pub(crate) fn format_endpoint(namespace: &str, resource: &str, port: &str) -> String {
    let resource = resource.trim();
    if resource.is_empty() {
        return String::new();
    }
    let namespace = namespace.trim();
    let port = port.trim();
    match (namespace.is_empty(), port.is_empty()) {
        (false, false) => format!("{namespace}/{resource}:{port}"),
        (false, true) => format!("{namespace}/{resource}"),
        (true, false) => format!("{resource}:{port}"),
        (true, true) => resource.to_string(),
    }
}

impl K8sTunnel {
    pub fn endpoint(&self) -> String {
        format_endpoint(
            &self.namespace,
            &self.resource,
            &self.remote_port.to_string(),
        )
    }

    pub fn target_spec(&self) -> String {
        format!("{}/{}", self.resource_kind.prefix(), self.resource.trim())
    }

    pub fn validate(&self) -> Result<(), String> {
        validate_name(&self.context, "Kubernetes context", true, false)?;
        validate_name(&self.namespace, "Kubernetes namespace", false, false)?;
        validate_name(&self.resource, self.resource_kind.label(), false, true)?;
        if self.remote_port == 0 {
            return Err("Container port must be between 1 and 65535.".into());
        }
        if self
            .kubeconfig
            .as_ref()
            .is_some_and(|p| p.as_os_str().is_empty())
        {
            return Err("Kubeconfig path is not valid.".into());
        }
        if self
            .kubectl
            .as_ref()
            .is_some_and(|p| p.as_os_str().is_empty())
        {
            return Err("kubectl path is not valid.".into());
        }
        Ok(())
    }
}

fn validate_name(
    raw: &str,
    label: &str,
    allow_space: bool,
    forbid_slash: bool,
) -> Result<(), String> {
    let value = raw.trim();
    if value.is_empty() {
        return Err(format!("{label} is required."));
    }
    if value.starts_with('-')
        || value.chars().any(|c| {
            c.is_control() || (!allow_space && c.is_whitespace()) || (forbid_slash && c == '/')
        })
    {
        return Err(format!("{label} is not valid."));
    }
    Ok(())
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct KubeContext {
    pub name: String,
    pub cluster: String,
    pub namespace: Option<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct KubeConfigSummary {
    pub current_context: Option<String>,
    pub contexts: Vec<KubeContext>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct K8sPort {
    pub port: u16,
    pub name: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct K8sResource {
    pub name: String,
    pub ports: Vec<K8sPort>,
}

fn no_kubectl() -> String {
    "Could not find kubectl on PATH. Choose the executable under Advanced if the desktop app cannot find it."
        .into()
}

pub fn resolve_kubectl(explicit: Option<&Path>) -> Result<PathBuf, String> {
    if let Some(path) = explicit.filter(|p| !p.as_os_str().is_empty()) {
        if path.components().count() > 1 || path.is_absolute() {
            if is_executable_file(path) {
                return Ok(path.to_path_buf());
            }
            return Err(format!("Could not find kubectl at {}.", path.display()));
        }
        return find_on_path(path)
            .ok_or_else(|| format!("Could not find kubectl at {}.", path.display()));
    }

    let binary = Path::new(if cfg!(windows) {
        "kubectl.exe"
    } else {
        "kubectl"
    });
    find_on_path(binary).ok_or_else(no_kubectl)
}

pub(super) fn find_on_path(name: &Path) -> Option<PathBuf> {
    let path_env = std::env::var_os("PATH")?;
    std::env::split_paths(&path_env).find_map(|dir| {
        let candidate = dir.join(name);
        is_executable_file(&candidate).then_some(candidate)
    })
}

pub(super) fn is_executable_file(path: &Path) -> bool {
    let Ok(meta) = path.metadata() else {
        return false;
    };
    if !meta.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        meta.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    {
        true
    }
}

pub(super) fn flag_arg(flag: &str, value: &std::ffi::OsStr) -> OsString {
    let mut arg = OsString::from(flag);
    arg.push("=");
    arg.push(value);
    arg
}

pub fn list_contexts(
    kubectl: Option<&Path>,
    kubeconfig: Option<&Path>,
) -> Result<KubeConfigSummary, String> {
    let args = [
        OsString::from("config"),
        OsString::from("view"),
        OsString::from("-o"),
        OsString::from("json"),
    ];
    let stdout = run_kubectl_capture(kubectl, kubeconfig, &args, CONTEXTS_WITHIN)?;
    parse_contexts_json(&stdout)
}

pub fn list_namespaces(
    kubectl: Option<&Path>,
    kubeconfig: Option<&Path>,
    context: &str,
) -> Result<Vec<String>, String> {
    validate_name(context, "Kubernetes context", true, false)?;
    let args = [
        flag_arg("--context", context.trim().as_ref()),
        OsString::from("get"),
        OsString::from("namespaces"),
        OsString::from("-o"),
        OsString::from("json"),
        OsString::from("--request-timeout=10s"),
    ];
    let stdout = run_kubectl_capture(kubectl, kubeconfig, &args, DISCOVERY_WITHIN)?;
    parse_namespaces_json(&stdout)
}

pub fn list_resources(
    kubectl: Option<&Path>,
    kubeconfig: Option<&Path>,
    context: &str,
    namespace: &str,
    kind: K8sResourceKind,
) -> Result<Vec<K8sResource>, String> {
    validate_name(context, "Kubernetes context", true, false)?;
    validate_name(namespace, "Kubernetes namespace", false, false)?;
    let args = [
        flag_arg("--context", context.trim().as_ref()),
        flag_arg("--namespace", namespace.trim().as_ref()),
        OsString::from("get"),
        OsString::from(kind.prefix()),
        OsString::from("-o"),
        OsString::from("json"),
        OsString::from("--request-timeout=10s"),
    ];
    let stdout = run_kubectl_capture(kubectl, kubeconfig, &args, DISCOVERY_WITHIN)?;
    parse_resources_json(&stdout, kind)
}

fn trim_non_empty(raw: Option<String>) -> Option<String> {
    raw.map(|s| s.trim().to_string()).filter(|s| !s.is_empty())
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct RawKubeConfig {
    #[serde(rename = "current-context")]
    current_context: Option<String>,
    contexts: Option<Vec<RawNamedContext>>,
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct RawNamedContext {
    name: Option<String>,
    context: Option<RawContextDetails>,
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct RawContextDetails {
    cluster: Option<String>,
    namespace: Option<String>,
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct RawList<T> {
    items: Option<Vec<T>>,
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct RawMetadata {
    name: Option<String>,
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct RawNamespaceItem {
    metadata: Option<RawMetadata>,
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct RawResourceItem {
    metadata: Option<RawMetadata>,
    spec: Option<RawResourceSpec>,
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct RawResourceSpec {
    #[serde(rename = "type")]
    service_type: Option<String>,
    ports: Option<Vec<RawPort>>,
    containers: Option<Vec<RawContainer>>,
    template: Option<RawPodTemplate>,
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct RawPodTemplate {
    spec: Option<RawPodTemplateSpec>,
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct RawPodTemplateSpec {
    containers: Option<Vec<RawContainer>>,
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct RawContainer {
    ports: Option<Vec<RawPort>>,
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct RawPort {
    name: Option<String>,
    protocol: Option<String>,
    port: Option<i64>,
    #[serde(rename = "containerPort")]
    container_port: Option<i64>,
}

pub(crate) fn parse_contexts_json(bytes: &str) -> Result<KubeConfigSummary, String> {
    let root: RawKubeConfig = serde_json::from_str(bytes)
        .map_err(|error| format!("Could not read kubeconfig output: {error}"))?;
    let current_context = trim_non_empty(root.current_context);
    let mut contexts = root
        .contexts
        .into_iter()
        .flatten()
        .filter_map(|entry| {
            let name = trim_non_empty(entry.name)?;
            let details = entry.context.unwrap_or_default();
            Some(KubeContext {
                name,
                cluster: trim_non_empty(details.cluster).unwrap_or_default(),
                namespace: trim_non_empty(details.namespace),
            })
        })
        .collect::<Vec<_>>();
    contexts.sort_by(|a, b| {
        let a_current = current_context.as_deref() == Some(a.name.as_str());
        let b_current = current_context.as_deref() == Some(b.name.as_str());
        b_current.cmp(&a_current).then_with(|| a.name.cmp(&b.name))
    });
    Ok(KubeConfigSummary {
        current_context,
        contexts,
    })
}

pub(crate) fn parse_namespaces_json(bytes: &str) -> Result<Vec<String>, String> {
    let root: RawList<RawNamespaceItem> = serde_json::from_str(bytes)
        .map_err(|error| format!("Could not read namespaces output: {error}"))?;
    let mut namespaces = root
        .items
        .into_iter()
        .flatten()
        .filter_map(|item| trim_non_empty(item.metadata?.name))
        .collect::<Vec<_>>();
    namespaces.sort();
    namespaces.dedup();
    Ok(namespaces)
}

pub(crate) fn parse_resources_json(
    bytes: &str,
    kind: K8sResourceKind,
) -> Result<Vec<K8sResource>, String> {
    let root: RawList<RawResourceItem> = serde_json::from_str(bytes)
        .map_err(|error| format!("Could not read {}s output: {error}", kind.prefix()))?;
    let mut resources = root
        .items
        .into_iter()
        .flatten()
        .filter_map(|item| {
            let name = trim_non_empty(item.metadata?.name)?;
            let spec = item.spec.unwrap_or_default();
            let ports = match kind {
                K8sResourceKind::Service => {
                    if trim_non_empty(spec.service_type).as_deref() == Some("ExternalName") {
                        return None;
                    }
                    collect_ports(spec.ports.into_iter().flatten(), |raw| raw.port)
                }
                K8sResourceKind::Pod => collect_container_ports(spec.containers),
                K8sResourceKind::Deployment | K8sResourceKind::StatefulSet => {
                    let containers = spec
                        .template
                        .and_then(|template| template.spec)
                        .and_then(|pod_spec| pod_spec.containers);
                    collect_container_ports(containers)
                }
            };
            Some(K8sResource { name, ports })
        })
        .collect::<Vec<_>>();
    resources.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(resources)
}

fn collect_container_ports(containers: Option<Vec<RawContainer>>) -> Vec<K8sPort> {
    collect_ports(
        containers
            .into_iter()
            .flatten()
            .flat_map(|container| container.ports.into_iter().flatten()),
        |raw| raw.container_port,
    )
}

fn collect_ports(
    entries: impl IntoIterator<Item = RawPort>,
    port_of: impl Fn(&RawPort) -> Option<i64>,
) -> Vec<K8sPort> {
    let mut ports: Vec<K8sPort> = Vec::new();
    for entry in entries {
        let tcp = trim_non_empty(entry.protocol.clone())
            .is_none_or(|protocol| protocol.eq_ignore_ascii_case("TCP"));
        if !tcp {
            continue;
        }
        let Some(port) = port_of(&entry)
            .and_then(|value| u16::try_from(value).ok())
            .filter(|&value| value > 0)
        else {
            continue;
        };
        let name = trim_non_empty(entry.name);
        if let Some(existing) = ports.iter_mut().find(|existing| existing.port == port) {
            if existing.name.is_none() {
                existing.name = name;
            }
        } else {
            ports.push(K8sPort { port, name });
        }
    }
    ports
}

fn run_kubectl_capture(
    kubectl: Option<&Path>,
    kubeconfig: Option<&Path>,
    args: &[OsString],
    timeout: Duration,
) -> Result<String, String> {
    let program = resolve_kubectl(kubectl)?;
    let mut full = Vec::new();
    if let Some(kubeconfig) = kubeconfig.filter(|p| !p.as_os_str().is_empty()) {
        full.push(flag_arg("--kubeconfig", kubeconfig.as_os_str()));
    }
    full.extend_from_slice(args);
    run_capture(&program, "kubectl", no_kubectl, &full, timeout)
}

/// Runs a discovery command to completion and returns its stdout, killing its
/// whole process group at `timeout`: a credential helper can outlive the tool.
pub(super) fn run_capture(
    program: &Path,
    tool: &str,
    not_found: fn() -> String,
    args: &[OsString],
    timeout: Duration,
) -> Result<String, String> {
    let mut command = Command::new(program);
    command
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        command.process_group(0);
        super::ssh::unmask_signals(&mut command);
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        command.creation_flags(windows_sys::Win32::System::Threading::CREATE_NO_WINDOW);
    }

    let mut child = crate::db::spawn(&mut command).map_err(|error| {
        if error.kind() == io::ErrorKind::NotFound {
            not_found()
        } else {
            format!("Could not start {tool}: {error}")
        }
    })?;

    #[cfg(windows)]
    let _job = super::ssh::kill_on_close_job(&child).map_err(|error| {
        let _ = child.kill();
        let _ = child.wait();
        format!("Could not start {tool}: {error}")
    })?;

    let mut stdout_pipe = child.stdout.take().expect("stdout is piped");
    let stderr_pipe = child.stderr.take().expect("stderr is piped");
    let stdout_handle = thread::spawn(move || {
        let mut buf = Vec::new();
        let _ = stdout_pipe.read_to_end(&mut buf);
        buf
    });
    let stderr_handle = thread::spawn(move || {
        let mut buf = Vec::new();
        let mut limited = stderr_pipe.take(STDERR_LIMIT as u64);
        let _ = limited.read_to_end(&mut buf);
        let _ = io::copy(&mut limited.into_inner(), &mut io::sink());
        buf
    });

    let deadline = Instant::now() + timeout;
    // A credential helper can inherit stderr and outlive the tool. Keep the group
    // leader unreaped until both pipes close so its ID cannot be reused.
    let stop = |child: &mut Child| {
        #[cfg(unix)]
        if let Ok(group) = libc::pid_t::try_from(child.id()) {
            // SAFETY: the negative ID names the private process group above.
            unsafe { libc::kill(-group, libc::SIGKILL) };
        }
        let _ = child.kill();
        let _ = child.wait();
    };
    let status = loop {
        if stdout_handle.is_finished() && stderr_handle.is_finished() {
            match child.try_wait() {
                Ok(Some(status)) => break status,
                Ok(None) => {}
                Err(error) => {
                    stop(&mut child);
                    return Err(format!("Could not wait for {tool}: {error}"));
                }
            }
        }
        if Instant::now() >= deadline {
            stop(&mut child);
            return Err(format!("{tool} did not answer in time."));
        }
        thread::sleep(Duration::from_millis(15));
    };

    let stdout_bytes = stdout_handle
        .join()
        .map_err(|_| format!("Could not read {tool} output."))?;
    let stderr_bytes = stderr_handle
        .join()
        .map_err(|_| format!("Could not read {tool} errors."))?;

    if !status.success() {
        let stderr_text = String::from_utf8_lossy(&stderr_bytes);
        let lines = stderr_text
            .lines()
            .map(super::ssh::printable)
            .filter(|line| !line.is_empty())
            .collect::<Vec<_>>();
        let skip = lines.len().saturating_sub(SHOWN_LINES);
        let shown = lines[skip..].join("\n");
        if shown.is_empty() {
            return Err(format!("{tool} exited ({status})."));
        }
        return Err(shown);
    }

    Ok(String::from_utf8_lossy(&stdout_bytes).into_owned())
}

pub(crate) fn parse_forwarding_port(line: &str) -> Option<u16> {
    let rest = line.trim().strip_prefix("Forwarding from 127.0.0.1:")?;
    let port_str = rest.split([' ', '\t', '-']).next()?;
    port_str.parse::<u16>().ok().filter(|&port| port > 0)
}

#[derive(Default)]
pub(super) struct Said {
    pub(super) lines: VecDeque<String>,
    pub(super) local_port: Option<u16>,
    /// Set by a tool whose ready line comes after the one naming its port.
    pub(super) ready: bool,
    unfinished: String,
}

impl Said {
    pub(super) fn shown_all(&self) -> String {
        self.lines
            .iter()
            .map(String::as_str)
            .collect::<Vec<_>>()
            .join("\n")
    }

    pub(super) fn shown(&self) -> String {
        let skip = self.lines.len().saturating_sub(SHOWN_LINES);
        self.lines
            .iter()
            .skip(skip)
            .map(String::as_str)
            .collect::<Vec<_>>()
            .join("\n")
    }
}

pub(super) struct Tunnel {
    local: SocketAddr,
    target_label: String,
    said: Arc<Mutex<Said>>,
    process: Mutex<Child>,
    #[cfg(windows)]
    _job: std::os::windows::io::OwnedHandle,
}

impl Tunnel {
    pub fn open(config: &K8sTunnel) -> Result<Self, DbError> {
        let started = Instant::now();
        tracing::debug!("opening kubernetes port forward");
        let opened = Self::opened(config);
        let elapsed = started.elapsed();
        match opened {
            Ok(tunnel) => {
                tracing::info!(?elapsed, "kubernetes port forward up");
                Ok(tunnel)
            }
            Err((kind, error)) => {
                tracing::warn!(kind, ?elapsed, "kubernetes port forward failed");
                tracing::debug!("kubernetes port forward failed: {}", error.message);
                Err(error)
            }
        }
    }

    fn opened(config: &K8sTunnel) -> Result<Self, (&'static str, DbError)> {
        config
            .validate()
            .map_err(|error| ("validation", plain_error(error)))?;
        let program = resolve_kubectl(config.kubectl.as_deref())
            .map_err(|error| ("no kubectl", plain_error(error)))?;

        let mut args = Vec::new();
        if let Some(kubeconfig) = config
            .kubeconfig
            .as_deref()
            .filter(|p| !p.as_os_str().is_empty())
        {
            args.push(flag_arg("--kubeconfig", kubeconfig.as_os_str()));
        }
        args.push(flag_arg("--context", config.context.trim().as_ref()));
        args.push(flag_arg("--namespace", config.namespace.trim().as_ref()));
        args.push(OsString::from("port-forward"));
        args.push(OsString::from("--address=127.0.0.1"));
        args.push(OsString::from(config.target_spec()));
        args.push(OsString::from(format!("0:{}", config.remote_port)));

        let target_label = config.endpoint();
        let mut tunnel = spawn(&program, &args, &target_label).map_err(|error| {
            if error.kind() == io::ErrorKind::NotFound {
                ("no kubectl", plain_error(no_kubectl()))
            } else {
                (
                    "spawn",
                    plain_error(format!("Could not start kubectl: {error}")),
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
            |said, line| {
                if said.local_port.is_none()
                    && let Some(port) = parse_forwarding_port(&line)
                {
                    said.local_port = Some(port);
                }
            },
        );
        let stderr_drain = drain_pipe(
            process.stderr.take().expect("stderr is piped"),
            said.clone(),
            true,
            |said, line| {
                if !line.is_empty() {
                    said.lines.push_back(line);
                    if said.lines.len() > KEPT_LINES {
                        said.lines.pop_front();
                    }
                }
            },
        );

        let deadline = Instant::now() + READY_WITHIN;
        let ready = loop {
            if let Ok(Some(status)) = process.try_wait() {
                break Ready::Exited(status);
            }
            if let Some(port) = said
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .local_port
            {
                break Ready::Listening(port);
            }
            if Instant::now() >= deadline {
                break Ready::TimedOut;
            }
            thread::sleep(Duration::from_millis(20));
        };

        match ready {
            Ready::Listening(port) => {
                drop(stdout_drain);
                drop(stderr_drain);
                tunnel.said().lines.clear();
                tunnel.local = SocketAddr::from((Ipv4Addr::LOCALHOST, port));
                Ok(tunnel)
            }
            Ready::Exited(status) => {
                drop(stdout_drain);
                drained_stderr(stderr_drain, &tunnel.said);
                let said = tunnel.shown();
                let message = if said.is_empty() {
                    format!(
                        "Kubernetes port forward to {target_label} failed: kubectl exited ({status})."
                    )
                } else {
                    format!("Kubernetes port forward to {target_label} failed: {said}")
                };
                Err(("kubectl exited", plain_error(message)))
            }
            Ready::TimedOut => {
                drop(stdout_drain);
                drop(stderr_drain);
                Err((
                    "timed out",
                    plain_error(format!(
                        "Kubernetes port forward to {target_label} did not come up within {} seconds.",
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
        tracing::warn!("kubernetes port forward found closed");
        let said = self.shown();
        Err(plain_error(if said.is_empty() {
            format!("Kubernetes port forward to {} closed.", self.target_label)
        } else {
            format!(
                "Kubernetes port forward to {} closed: {said}",
                self.target_label
            )
        }))
    }

    pub fn explain(&self, mut error: DbError) -> DbError {
        let deadline = Instant::now() + EXPLAINED_WITHIN;
        loop {
            let reason = self.shown();
            if !reason.is_empty() {
                error.message = format!(
                    "{}\nKubernetes port forward ({}): {reason}",
                    error.message, self.target_label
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

impl Drop for Tunnel {
    fn drop(&mut self) {
        tracing::info!("kubernetes port forward down");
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

enum Ready {
    Listening(u16),
    Exited(ExitStatus),
    TimedOut,
}

#[cfg(unix)]
fn spawn(program: &Path, args: &[OsString], target_label: &str) -> io::Result<Tunnel> {
    let mut command = Command::new("/bin/sh");
    command
        .args(["-c", super::ssh::WATCHDOG, "sh"])
        .arg(program)
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    super::ssh::unmask_signals(&mut command);
    let process = crate::db::spawn(&mut command)?;
    Ok(Tunnel {
        local: SocketAddr::from((Ipv4Addr::LOCALHOST, 0)),
        target_label: target_label.to_owned(),
        said: Arc::default(),
        process: Mutex::new(process),
    })
}

#[cfg(windows)]
fn spawn(program: &Path, args: &[OsString], target_label: &str) -> io::Result<Tunnel> {
    use std::os::windows::process::CommandExt;

    let mut command = Command::new(program);
    command
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .creation_flags(windows_sys::Win32::System::Threading::CREATE_NO_WINDOW);
    let mut process = crate::db::spawn(&mut command)?;
    match super::ssh::kill_on_close_job(&process) {
        Ok(job) => Ok(Tunnel {
            local: SocketAddr::from((Ipv4Addr::LOCALHOST, 0)),
            target_label: target_label.to_owned(),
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

pub(super) fn drain_pipe(
    mut reader: impl Read + Send + 'static,
    said: Arc<Mutex<Said>>,
    track_unfinished: bool,
    mut on_line: impl FnMut(&mut Said, String) + Send + 'static,
) -> JoinHandle<()> {
    thread::spawn(move || {
        let mut chunk = [0; super::ssh::LINE_LIMIT];
        let mut raw = Vec::new();
        loop {
            let read = match reader.read(&mut chunk) {
                Ok(read) => read,
                Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                Err(_) => 0,
            };
            raw.extend_from_slice(&chunk[..read]);
            let mut said = said.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            while let Some(end) = super::ssh::line_end(&raw, read == 0) {
                let line = super::ssh::printable(&String::from_utf8_lossy(&raw[..end]));
                raw.drain(..end);
                on_line(&mut said, line);
            }
            if track_unfinished {
                said.unfinished = super::ssh::printable(&String::from_utf8_lossy(&raw));
            }
            if read == 0 {
                break;
            }
        }
    })
}

pub(super) fn drained_stderr(draining: JoinHandle<()>, said: &Mutex<Said>) {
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
    if !unfinished.is_empty() {
        said.lines.push_back(unfinished);
    }
}

#[cfg(test)]
pub(crate) fn test_tunnel() -> K8sTunnel {
    K8sTunnel {
        context: "prod".into(),
        namespace: "db".into(),
        resource_kind: K8sResourceKind::Service,
        resource: "pg-rw".into(),
        remote_port: 5432,
        kubeconfig: None,
        kubectl: None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    struct TempDirGuard(PathBuf);

    #[cfg(unix)]
    impl Drop for TempDirGuard {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn validates_k8s_tunnel_fields() {
        let valid = test_tunnel();
        assert!(valid.validate().is_ok());
        assert_eq!(valid.endpoint(), "db/pg-rw:5432");
        assert_eq!(valid.target_spec(), "service/pg-rw");

        assert!(
            K8sTunnel {
                context: "".into(),
                ..valid.clone()
            }
            .validate()
            .is_err()
        );
        assert!(
            K8sTunnel {
                context: "-evil".into(),
                ..valid.clone()
            }
            .validate()
            .is_err()
        );
        assert!(
            K8sTunnel {
                namespace: "bad space".into(),
                ..valid.clone()
            }
            .validate()
            .is_err()
        );
        assert!(
            K8sTunnel {
                resource: "pod/other".into(),
                ..valid.clone()
            }
            .validate()
            .is_err()
        );
        assert!(
            K8sTunnel {
                remote_port: 0,
                ..valid
            }
            .validate()
            .is_err()
        );
    }

    #[test]
    fn parses_contexts_putting_current_first() {
        let json = r#"{
            "current-context": "prod",
            "contexts": [
                {"name": "staging", "context": {"cluster": "eks-stg", "namespace": "stg"}},
                {"name": "dev", "context": {"cluster": "kind-dev"}},
                {"name": "prod", "context": {"cluster": "eks-prod", "namespace": "db"}}
            ]
        }"#;
        let summary = parse_contexts_json(json).unwrap();
        assert_eq!(summary.current_context.as_deref(), Some("prod"));
        let names: Vec<_> = summary.contexts.iter().map(|c| c.name.as_str()).collect();
        assert_eq!(names, ["prod", "dev", "staging"]);
        assert_eq!(summary.contexts[0].namespace.as_deref(), Some("db"));
        assert_eq!(summary.contexts[1].namespace, None);

        let null_contexts = r#"{"current-context": null, "contexts": null}"#;
        assert_eq!(
            parse_contexts_json(null_contexts).unwrap(),
            KubeConfigSummary::default()
        );
    }

    #[test]
    fn parses_namespaces_sorted_and_deduped() {
        let json = r#"{
            "items": [
                {"metadata": {"name": "zeta"}},
                {"metadata": {"name": "alpha"}},
                {"metadata": {"name": "zeta"}}
            ]
        }"#;
        assert_eq!(parse_namespaces_json(json).unwrap(), ["alpha", "zeta"]);
    }

    #[test]
    fn parses_services_skipping_external_name_and_udp() {
        let json = r#"{
            "items": [
                {
                    "metadata": {"name": "ext"},
                    "spec": {"type": "ExternalName", "ports": [{"port": 5432}]}
                },
                {
                    "metadata": {"name": "pg-rw"},
                    "spec": {
                        "type": "ClusterIP",
                        "ports": [
                            {"name": "pg", "port": 5432, "protocol": "TCP"},
                            {"name": "dns", "port": 53, "protocol": "UDP"},
                            {"name": "metrics", "port": 9187},
                            {"name": "bad", "port": -1}
                        ]
                    }
                },
                {
                    "metadata": {"name": "headless"},
                    "spec": {"type": "ClusterIP", "ports": null}
                }
            ]
        }"#;
        let parsed = parse_resources_json(json, K8sResourceKind::Service).unwrap();
        assert_eq!(parsed.len(), 2);
        assert_eq!(parsed[0].name, "headless");
        assert!(parsed[0].ports.is_empty());
        assert_eq!(parsed[1].name, "pg-rw");
        assert_eq!(
            parsed[1].ports,
            [
                K8sPort {
                    port: 5432,
                    name: Some("pg".into())
                },
                K8sPort {
                    port: 9187,
                    name: Some("metrics".into())
                }
            ]
        );
    }

    #[test]
    fn parses_pods_deployments_and_statefulsets() {
        let pods = r#"{
            "items": [{
                "metadata": {"name": "pg-0"},
                "spec": {
                    "containers": [
                        {"ports": [{"name": "pg", "containerPort": 5432}, {"containerPort": 5432}]},
                        {"ports": [{"name": "udp", "containerPort": 8125, "protocol": "UDP"}]}
                    ]
                }
            }]
        }"#;
        let parsed_pods = parse_resources_json(pods, K8sResourceKind::Pod).unwrap();
        assert_eq!(
            parsed_pods[0].ports,
            [K8sPort {
                port: 5432,
                name: Some("pg".into())
            }]
        );

        let deployments = r#"{
            "items": [{
                "metadata": {"name": "api"},
                "spec": {
                    "template": {"spec": {"containers": [{"ports": [{"containerPort": 8080}]}]}}
                }
            }]
        }"#;
        let parsed_dep = parse_resources_json(deployments, K8sResourceKind::Deployment).unwrap();
        assert_eq!(
            parsed_dep[0].ports,
            [K8sPort {
                port: 8080,
                name: None
            }]
        );
    }

    #[test]
    fn parses_forwarding_port_lines() {
        assert_eq!(
            parse_forwarding_port("Forwarding from 127.0.0.1:54321 -> 5432"),
            Some(54321)
        );
        assert_eq!(
            parse_forwarding_port("Forwarding from 127.0.0.1:54321->5432"),
            Some(54321)
        );
        assert_eq!(
            parse_forwarding_port("Forwarding from [::1]:54321 -> 5432"),
            None
        );
        assert_eq!(
            parse_forwarding_port("Forwarding from 127.0.0.1:0 -> 5432"),
            None
        );
    }

    #[cfg(unix)]
    #[test]
    fn fake_kubectl_discovers_forwards_and_stops_on_drop() {
        use std::os::unix::fs::PermissionsExt;

        let dir = TempDirGuard(
            std::env::temp_dir().join(format!("dbdelve-k8s-test-{}", std::process::id())),
        );
        std::fs::create_dir_all(&dir.0).unwrap();
        let pid_file = dir.0.join("child.pid");
        let script_path = dir.0.join("kubectl");
        let script = format!(
            "#!/bin/sh
for arg in \"$@\"; do
  case \"$arg\" in
    orphan)
      sleep 2 >&2 &
      exit 0
      ;;
    config)
      echo '{{\"current-context\":\"ctx-a\",\"contexts\":[{{\"name\":\"ctx-a\",\"context\":{{\"cluster\":\"c1\",\"namespace\":\"ns1\"}}}}]}}'
      exit 0
      ;;
    namespaces)
      echo '{{\"items\":[{{\"metadata\":{{\"name\":\"ns1\"}}}},{{\"metadata\":{{\"name\":\"default\"}}}}]}}'
      exit 0
      ;;
    service)
      echo '{{\"items\":[{{\"metadata\":{{\"name\":\"pg\"}},\"spec\":{{\"type\":\"ClusterIP\",\"ports\":[{{\"name\":\"pg\",\"port\":5432}}]}}}}]}}'
      exit 0
      ;;
    port-forward)
      echo $$ > \"{}\"
      echo \"Forwarding from 127.0.0.1:43210 -> 5432\"
      while true; do sleep 1; done
      ;;
  esac
done
echo \"unexpected args\" >&2
exit 1
",
            pid_file.display()
        );
        std::fs::write(&script_path, script).unwrap();
        let mut perms = std::fs::metadata(&script_path).unwrap().permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&script_path, perms).unwrap();

        let started = Instant::now();
        let result = run_kubectl_capture(
            Some(&script_path),
            None,
            &["orphan".into()],
            Duration::from_millis(300),
        );
        assert_eq!(result.unwrap_err(), "kubectl did not answer in time.");
        assert!(started.elapsed() < Duration::from_secs(2));

        let summary = list_contexts(Some(&script_path), None).unwrap();
        assert_eq!(summary.current_context.as_deref(), Some("ctx-a"));
        let namespaces = list_namespaces(Some(&script_path), None, "ctx-a").unwrap();
        assert_eq!(namespaces, ["default", "ns1"]);
        let services = list_resources(
            Some(&script_path),
            None,
            "ctx-a",
            "ns1",
            K8sResourceKind::Service,
        )
        .unwrap();
        assert_eq!(services[0].name, "pg");
        assert_eq!(services[0].ports[0].port, 5432);

        let cfg = K8sTunnel {
            context: "ctx-a".into(),
            namespace: "ns1".into(),
            resource: "pg".into(),
            kubectl: Some(script_path),
            ..test_tunnel()
        };

        let tunnel = thread::spawn({
            let cfg = cfg.clone();
            move || {
                unsafe {
                    let mut all = std::mem::MaybeUninit::uninit();
                    libc::sigfillset(all.as_mut_ptr());
                    libc::pthread_sigmask(libc::SIG_SETMASK, all.as_ptr(), std::ptr::null_mut());
                }
                Tunnel::open(&cfg).unwrap()
            }
        })
        .join()
        .unwrap();

        assert_eq!(tunnel.dial().unwrap(), "127.0.0.1:43210".parse().unwrap());
        let child_pid: libc::pid_t = std::fs::read_to_string(&pid_file)
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        drop(tunnel);
        let deadline = Instant::now() + Duration::from_secs(1);
        while unsafe { libc::kill(child_pid, 0) } == 0 && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(10));
        }
        let alive = unsafe { libc::kill(child_pid, 0) } == 0;
        assert!(!alive, "fake kubectl child survived drop");
    }

    #[cfg(unix)]
    #[test]
    fn fake_kubectl_reports_early_exit_and_closed_dial() {
        use std::os::unix::fs::PermissionsExt;

        let dir = TempDirGuard(
            std::env::temp_dir().join(format!("dbdelve-k8s-fail-{}", std::process::id())),
        );
        std::fs::create_dir_all(&dir.0).unwrap();
        let fail_script = dir.0.join("kubectl-fail");
        std::fs::write(
            &fail_script,
            "#!/bin/sh\necho 'error: services \"missing\" not found' >&2\nexit 1\n",
        )
        .unwrap();
        let mut perms = std::fs::metadata(&fail_script).unwrap().permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&fail_script, perms).unwrap();

        let cfg = K8sTunnel {
            context: "ctx-a".into(),
            namespace: "ns1".into(),
            resource: "missing".into(),
            kubectl: Some(fail_script),
            ..test_tunnel()
        };
        let err = Tunnel::open(&cfg).err().unwrap();
        assert!(err.message.contains("missing"), "{}", err.message);

        let stop_file = dir.0.join("die");
        let die_script = dir.0.join("kubectl-die");
        std::fs::write(
            &die_script,
            format!(
                "#!/bin/sh\necho 'Forwarding from 127.0.0.1:43211 -> 5432'\nwhile [ ! -f \"{}\" ]; do sleep 0.01; done\necho 'lost connection to pod' >&2\nexit 1\n",
                stop_file.display()
            ),
        )
        .unwrap();
        let mut perms = std::fs::metadata(&die_script).unwrap().permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&die_script, perms).unwrap();

        let tunnel = Tunnel::open(&K8sTunnel {
            kubectl: Some(die_script),
            ..cfg
        })
        .unwrap();
        std::fs::write(&stop_file, b"").unwrap();
        let deadline = Instant::now() + Duration::from_secs(2);
        let dial_err = loop {
            match tunnel.dial() {
                Err(err) => break err,
                Ok(_) if Instant::now() < deadline => thread::sleep(Duration::from_millis(10)),
                Ok(_) => panic!("closed tunnel did not error"),
            }
        };
        assert!(dial_err.message.contains("closed"), "{}", dial_err.message);
    }
}
