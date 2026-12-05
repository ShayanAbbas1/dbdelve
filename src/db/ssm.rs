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
    dispatch_watchdog as helper,
};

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
        if let Some(code) = ssm_tunnel::dispatch_watchdog() {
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
}
