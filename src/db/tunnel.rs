//! The transport owns a dial address, never the database's TLS identity.
use super::{
    CloudSqlTunnel, DbError, K8sTunnel, ServerConfig, SshTunnel, SsmTunnel, cloudsql, k8s,
    plain_error, proxy, ssh, ssm,
};
use std::{net::SocketAddr, sync::Arc};

pub(super) enum TunnelConfig<'a> {
    Ssh(&'a SshTunnel),
    Ssm(&'a SsmTunnel),
    Proxy(&'a proxy::Proxy),
    Kubernetes(&'a K8sTunnel),
    CloudSql(&'a CloudSqlTunnel),
}

/// A profile naming more than one way in is refused, never given precedence
/// silently. SSH through a proxy is `~/.ssh/config`'s `ProxyCommand`.
pub(super) fn selected<'a>(
    ssh: Option<&'a SshTunnel>,
    ssm: Option<&'a SsmTunnel>,
    proxy: Option<&'a proxy::Proxy>,
    kubernetes: Option<&'a K8sTunnel>,
    cloud_sql: Option<&'a CloudSqlTunnel>,
) -> Result<Option<TunnelConfig<'a>>, DbError> {
    match (ssh, ssm, proxy, kubernetes, cloud_sql) {
        (Some(ssh), None, None, None, None) => Ok(Some(TunnelConfig::Ssh(ssh))),
        (None, Some(ssm), None, None, None) => {
            ssm.validate().map_err(plain_error)?;
            Ok(Some(TunnelConfig::Ssm(ssm)))
        }
        (None, None, Some(proxy), None, None) => {
            proxy.validate().map_err(plain_error)?;
            Ok(Some(TunnelConfig::Proxy(proxy)))
        }
        (None, None, None, Some(kubernetes), None) => {
            kubernetes.validate().map_err(plain_error)?;
            Ok(Some(TunnelConfig::Kubernetes(kubernetes)))
        }
        (None, None, None, None, Some(cloud_sql)) => {
            cloud_sql.validate().map_err(plain_error)?;
            Ok(Some(TunnelConfig::CloudSql(cloud_sql)))
        }
        (None, None, None, None, None) => Ok(None),
        _ => Err(plain_error(ONE_WAY_IN.into())),
    }
}

pub(crate) const ONE_WAY_IN: &str =
    "Choose one of SSH, AWS SSM, a proxy, Kubernetes or Cloud SQL, not more than one.";

pub(super) enum Tunnel {
    Ssh(ssh::Tunnel),
    Ssm(ssm::Tunnel),
    Proxy(proxy::Tunnel),
    Kubernetes(k8s::Tunnel),
    CloudSql(cloudsql::Tunnel),
}
impl Tunnel {
    pub fn open(config: TunnelConfig<'_>, host: &str, port: u16) -> Result<Self, DbError> {
        match config {
            TunnelConfig::Ssh(config) => ssh::Tunnel::open(config, host, port).map(Self::Ssh),
            TunnelConfig::Ssm(config) => ssm::Tunnel::open(config, host, port).map(Self::Ssm),
            TunnelConfig::Proxy(config) => proxy::Tunnel::open(config, host, port).map(Self::Proxy),
            TunnelConfig::Kubernetes(config) => k8s::Tunnel::open(config).map(Self::Kubernetes),
            TunnelConfig::CloudSql(config) => cloudsql::Tunnel::open(config).map(Self::CloudSql),
        }
    }
    pub fn dial(&self) -> Result<SocketAddr, DbError> {
        match self {
            Self::Ssh(t) => t.dial(),
            Self::Ssm(t) => t.dial(),
            Self::Proxy(t) => t.dial(),
            Self::Kubernetes(t) => t.dial(),
            Self::CloudSql(t) => t.dial(),
        }
    }
    pub fn explain(&self, error: DbError) -> DbError {
        match self {
            Self::Ssh(t) => t.explain(error),
            Self::Ssm(t) => t.explain(error),
            Self::Proxy(t) => t.explain(error),
            Self::Kubernetes(t) => t.explain(error),
            Self::CloudSql(t) => t.explain(error),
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
        server.cloud_sql.as_ref(),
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
        let cloud_sql = || Some(cloudsql::test_tunnel());
        for (ssh, ssm, proxy, kubernetes, cloud_sql) in [
            (ssh(), ssm(), None, None, None),
            (ssh(), None, proxy(), None, None),
            (None, ssm(), proxy(), None, None),
            (ssh(), ssm(), proxy(), None, None),
            (ssh(), None, None, kubernetes(), None),
            (None, ssm(), None, kubernetes(), None),
            (None, None, proxy(), kubernetes(), None),
            (ssh(), ssm(), proxy(), kubernetes(), None),
            (ssh(), None, None, None, cloud_sql()),
            (None, None, proxy(), None, cloud_sql()),
            (None, None, None, kubernetes(), cloud_sql()),
        ] {
            let server = ServerConfig {
                ssh,
                ssm,
                proxy,
                kubernetes,
                cloud_sql,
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
