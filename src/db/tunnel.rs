//! The transport owns a dial address, never the database's TLS identity.
use super::{DbError, ServerConfig, SshTunnel, SsmTunnel, plain_error, proxy, ssh, ssm};
use std::{net::SocketAddr, sync::Arc};

pub(super) enum TunnelConfig<'a> {
    Ssh(&'a SshTunnel),
    Ssm(&'a SsmTunnel),
    Proxy(&'a proxy::Proxy),
}

/// A profile naming more than one way in is refused, never given precedence
/// silently. SSH through a proxy is `~/.ssh/config`'s `ProxyCommand`.
pub(super) fn selected<'a>(
    ssh: Option<&'a SshTunnel>,
    ssm: Option<&'a SsmTunnel>,
    proxy: Option<&'a proxy::Proxy>,
) -> Result<Option<TunnelConfig<'a>>, DbError> {
    match (ssh, ssm, proxy) {
        (Some(ssh), None, None) => Ok(Some(TunnelConfig::Ssh(ssh))),
        (None, Some(ssm), None) => {
            ssm.validate().map_err(plain_error)?;
            Ok(Some(TunnelConfig::Ssm(ssm)))
        }
        (None, None, Some(proxy)) => {
            proxy.validate().map_err(plain_error)?;
            Ok(Some(TunnelConfig::Proxy(proxy)))
        }
        (None, None, None) => Ok(None),
        _ => Err(plain_error(
            "Choose one of SSH, AWS SSM or a proxy, not more than one.".into(),
        )),
    }
}

pub(super) enum Tunnel {
    Ssh(ssh::Tunnel),
    Ssm(ssm::Tunnel),
    Proxy(proxy::Tunnel),
}
impl Tunnel {
    pub fn open(config: TunnelConfig<'_>, host: &str, port: u16) -> Result<Self, DbError> {
        match config {
            TunnelConfig::Ssh(config) => ssh::Tunnel::open(config, host, port).map(Self::Ssh),
            TunnelConfig::Ssm(config) => ssm::Tunnel::open(config, host, port).map(Self::Ssm),
            TunnelConfig::Proxy(config) => proxy::Tunnel::open(config, host, port).map(Self::Proxy),
        }
    }
    pub fn dial(&self) -> Result<SocketAddr, DbError> {
        match self {
            Self::Ssh(t) => t.dial(),
            Self::Ssm(t) => t.dial(),
            Self::Proxy(t) => t.dial(),
        }
    }
    pub fn explain(&self, error: DbError) -> DbError {
        match self {
            Self::Ssh(t) => t.explain(error),
            Self::Ssm(t) => t.explain(error),
            Self::Proxy(t) => t.explain(error),
        }
    }
}
pub(super) fn tunnelled<C>(
    server: &ServerConfig,
    default_port: u16,
    connect: impl FnOnce(Option<Arc<Tunnel>>) -> Result<C, DbError>,
) -> Result<C, DbError> {
    let Some(config) = selected(
        server.ssh.as_ref(),
        server.ssm.as_ref(),
        server.proxy.as_ref(),
    )?
    else {
        return connect(None);
    };
    let tunnel = Arc::new(Tunnel::open(
        config,
        &server.host,
        server.port.unwrap_or(default_port),
    )?);
    connect(Some(tunnel.clone())).map_err(|error| tunnel.explain(error))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn ambiguous_transport_never_connects() {
        let ssh = || Some(SshTunnel::default());
        let ssm = || Some(SsmTunnel::default());
        let proxy = || Some(proxy::Proxy::default());
        for (ssh, ssm, proxy) in [
            (ssh(), ssm(), None),
            (ssh(), None, proxy()),
            (None, ssm(), proxy()),
            (ssh(), ssm(), proxy()),
        ] {
            let server = ServerConfig {
                ssh,
                ssm,
                proxy,
                ..Default::default()
            };
            let error = tunnelled(&server, 5432, |_| -> Result<(), DbError> {
                panic!("must not connect")
            })
            .unwrap_err();
            assert!(error.message.contains("not more than one"));
        }
    }
    #[test]
    fn direct_transport_does_not_spawn() {
        tunnelled(&ServerConfig::default(), 5432, |t| {
            assert!(t.is_none());
            Ok(())
        })
        .unwrap();
    }
}
