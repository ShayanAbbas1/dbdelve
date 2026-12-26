//! DBDelve's saved SSM settings and its adapter to the `ssm-tunnel` crate,
//! which runs the user's AWS CLI and Session Manager plugin. DBDelve keeps the
//! database's own host and port for TLS and IAM; the tunnel only hands out a
//! loopback address.
use super::{DbError, plain_error};
use serde::{Deserialize, Serialize};
use std::{net::SocketAddr, path::PathBuf};
pub(crate) mod cleanup;
pub(crate) use ssm_tunnel::dependencies;
pub use ssm_tunnel::{
    Attempt as ConnectAttempt, AttemptGuard as ConnectGuard, Cleanup as CleanupResult,
};

/// The watchdog variable DBDelve used from 0.7.3 until the move to the
/// `ssm-tunnel` crate. An older DBDelve still running after an in-place update
/// re-executes the new binary with it; unanswered, that opens a second
/// DBDelve instead of a watchdog.
const LEGACY_WATCHDOG: &str = "DBDELVE_SSM_COMMAND";

/// Runs the watchdog in a process the SSM code re-executed; `main` calls it
/// before anything else, with no other thread running.
pub fn helper() -> Option<i32> {
    if let Some(payload) = std::env::var_os(LEGACY_WATCHDOG) {
        // SAFETY: called first thing in `main`, or before libtest in tests,
        // so no other thread can be reading the environment.
        unsafe {
            std::env::remove_var(LEGACY_WATCHDOG);
            std::env::set_var("SSM_TUNNEL_WATCHDOG", payload);
        }
    }
    ssm_tunnel::dispatch_watchdog()
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SsmTunnel {
    pub target: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub profile: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub region: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub aws_cli: Option<PathBuf>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_manager_plugin: Option<PathBuf>,
    /// Only the connection attempt owns this. It never reaches profiles.toml.
    /// It travels in the config so every driver's interface stays as it is.
    #[serde(skip)]
    pub attempt: Option<ConnectAttempt>,
}
impl SsmTunnel {
    pub fn config(&self) -> ssm_tunnel::Config {
        let mut config = ssm_tunnel::Config::new(self.target.clone());
        config.profile = self.profile.clone();
        config.region = self.region.clone();
        config.aws_cli = self.aws_cli.clone();
        config.session_manager_plugin = self.session_manager_plugin.clone();
        config
    }
    pub fn validate(&self) -> Result<(), String> {
        self.config().validate().map_err(|error| error.to_string())
    }
}

/// The workspace owns the attempt's cancellation guard and cleanup
/// subscription. Keep the tunnel there too, even for a remote driver.
#[cfg(remote_drivers)]
pub(super) fn forward(
    server: &super::ServerConfig,
    default_port: u16,
) -> Result<Option<(Tunnel, SocketAddr)>, DbError> {
    if server.ssm.is_none() {
        return Ok(None);
    }
    let Some(super::tunnel::TunnelConfig::Ssm(config)) = super::tunnel::for_server(server)? else {
        return Err(plain_error("Missing SSM configuration.".into()));
    };
    let tunnel = Tunnel::open(config, &server.host, server.port.unwrap_or(default_port))?;
    let address = tunnel.dial()?;
    Ok(Some((tunnel, address)))
}

pub(super) struct Tunnel(ssm_tunnel::Tunnel);
impl Tunnel {
    pub fn open(config: &SsmTunnel, host: &str, port: u16) -> Result<Self, DbError> {
        // A config without an attempt (a test, a plugin probe) gets its own,
        // which nothing cancels and whose report nobody reads.
        let attempt = config.attempt.clone().unwrap_or_default();
        ssm_tunnel::Tunnel::open(&config.config(), host, port, &attempt)
            .map(Self)
            .map_err(|error| plain_error(error.to_string()))
    }
    pub fn dial(&self) -> Result<SocketAddr, DbError> {
        self.0
            .local_addr()
            .map_err(|error| plain_error(error.to_string()))
    }
    pub fn explain(&self, mut error: DbError) -> DbError {
        if let Some(reason) = self.0.diagnostic() {
            error.message.push_str(&format!("\nSSM: {reason}"));
        }
        error
    }
}

/// The watchdog re-executes the test binary too, so it dispatches before
/// libtest starts, as `main` does before GPUI.
#[cfg(all(
    test,
    any(all(target_os = "linux", target_env = "gnu"), target_os = "macos")
))]
#[used]
#[cfg_attr(target_os = "linux", unsafe(link_section = ".init_array"))]
#[cfg_attr(target_os = "macos", unsafe(link_section = "__DATA,__mod_init_func"))]
static BEFORE_LIBTEST: extern "C" fn() = {
    extern "C" fn before() {
        if let Some(code) = helper() {
            std::process::exit(code);
        }
    }
    before
};

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn saved_settings_carry_no_runtime_state() {
        let ssm = SsmTunnel {
            target: "i-0123456789abcdef0".into(),
            profile: Some("prod".into()),
            attempt: Some(ConnectAttempt::new()),
            ..Default::default()
        };
        let saved = toml::to_string(&ssm).unwrap();
        assert!(!saved.contains("attempt"), "{saved}");
        let config = ssm.config();
        assert_eq!(config.target, ssm.target);
        assert_eq!(config.profile.as_deref(), Some("prod"));
        assert!(ssm.validate().is_ok());
        assert!(
            SsmTunnel::default()
                .validate()
                .unwrap_err()
                .contains("managed instance ID")
        );
    }

    /// Mirrors the hook above: libtest then runs no test, so a broken
    /// mapping shows as missing output rather than a recursive run.
    #[cfg(any(all(target_os = "linux", target_env = "gnu"), target_os = "macos"))]
    #[test]
    fn legacy_watchdog_variable_runs_the_watchdog() {
        use std::process::{Command, Stdio};
        let payload = serde_json::to_string(&("sh", ["-c", "echo legacy-watchdog"])).unwrap();
        let mut child = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "no-such-test"])
            .env(LEGACY_WATCHDOG, payload)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let stdin = child.stdin.take();
        let output = child.wait_with_output().unwrap();
        drop(stdin);
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(stdout.contains("legacy-watchdog"), "{stdout}");
        assert!(!stdout.contains("running 0 tests"), "{stdout}");
        assert!(output.status.success());
    }
}
