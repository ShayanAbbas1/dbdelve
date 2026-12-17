//! The transport owns a dial address, never the database's TLS identity.
use super::{
    DbError, K8sTunnel, ServerConfig, SshTunnel, SsmTunnel, k8s, plain_error, proxy, ssh, ssm,
};
use std::{net::SocketAddr, sync::Arc};

pub(super) enum TunnelConfig<'a> {
    Ssh(&'a SshTunnel),
    Ssm(&'a SsmTunnel),
    Proxy(&'a proxy::Proxy),
    Kubernetes(&'a K8sTunnel),
}

/// A profile naming more than one way in is refused, never given precedence
/// silently. SSH through a proxy is `~/.ssh/config`'s `ProxyCommand`.
pub(super) fn selected<'a>(
    ssh: Option<&'a SshTunnel>,
    ssm: Option<&'a SsmTunnel>,
    proxy: Option<&'a proxy::Proxy>,
    kubernetes: Option<&'a K8sTunnel>,
) -> Result<Option<TunnelConfig<'a>>, DbError> {
    match (ssh, ssm, proxy, kubernetes) {
        (Some(ssh), None, None, None) => Ok(Some(TunnelConfig::Ssh(ssh))),
        (None, Some(ssm), None, None) => {
            ssm.validate().map_err(plain_error)?;
            Ok(Some(TunnelConfig::Ssm(ssm)))
        }
        (None, None, Some(proxy), None) => {
            proxy.validate().map_err(plain_error)?;
            Ok(Some(TunnelConfig::Proxy(proxy)))
        }
        (None, None, None, Some(kubernetes)) => {
            kubernetes.validate().map_err(plain_error)?;
            Ok(Some(TunnelConfig::Kubernetes(kubernetes)))
        }
        (None, None, None, None) => Ok(None),
        _ => Err(plain_error(
            "Choose one of SSH, AWS SSM, a proxy or Kubernetes, not more than one.".into(),
        )),
    }
}

pub(super) enum Tunnel {
    Ssh(ssh::Tunnel),
    Ssm(ssm::Tunnel),
    Proxy(proxy::Tunnel),
    Kubernetes(k8s::Tunnel),
}
impl Tunnel {
    pub fn open(config: TunnelConfig<'_>, host: &str, port: u16) -> Result<Self, DbError> {
        match config {
            TunnelConfig::Ssh(config) => ssh::Tunnel::open(config, host, port).map(Self::Ssh),
            TunnelConfig::Ssm(config) => ssm::Tunnel::open(config, host, port).map(Self::Ssm),
            TunnelConfig::Proxy(config) => proxy::Tunnel::open(config, host, port).map(Self::Proxy),
            TunnelConfig::Kubernetes(config) => k8s::Tunnel::open(config).map(Self::Kubernetes),
        }
    }
    pub fn dial(&self) -> Result<SocketAddr, DbError> {
        match self {
            Self::Ssh(t) => t.dial(),
            Self::Ssm(t) => t.dial(),
            Self::Proxy(t) => t.dial(),
            Self::Kubernetes(t) => t.dial(),
        }
    }
    pub fn explain(&self, error: DbError) -> DbError {
        match self {
            Self::Ssh(t) => t.explain(error),
            Self::Ssm(t) => t.explain(error),
            Self::Proxy(t) => t.explain(error),
            Self::Kubernetes(t) => t.explain(error),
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
        server.kubernetes.as_ref(),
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
        let kubernetes = || Some(K8sTunnel::default());
        for (ssh, ssm, proxy, kubernetes) in [
            (ssh(), ssm(), None, None),
            (ssh(), None, proxy(), None),
            (None, ssm(), proxy(), None),
            (ssh(), ssm(), proxy(), None),
            (ssh(), None, None, kubernetes()),
            (None, ssm(), None, kubernetes()),
            (None, None, proxy(), kubernetes()),
            (ssh(), ssm(), proxy(), kubernetes()),
        ] {
            let server = ServerConfig {
                ssh,
                ssm,
                proxy,
                kubernetes,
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
