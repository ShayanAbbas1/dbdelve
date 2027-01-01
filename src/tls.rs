//! TLS for the Postgres connection.
//!
//! The Rust driver ships no TLS of its own: `Client::connect` takes a connector
//! as an argument, and the `NoTls` dbdelve passed until now is a real type whose
//! whole behaviour is to refuse. That is why `sslmode` had to be rejected
//! rather than honoured — see the note on [`SslMode::parse`] for what a
//! connection string's `sslmode` actually buys you here.
//!
//! `rustls` rather than `native-tls`, because `rustls` and `rustls-native-certs`
//! were already in the dependency graph through gpui, and the latter reads the
//! platform trust store through `security-framework`, which dbdelve already
//! depends on for the Keychain. The choice costs one adapter crate instead of a
//! second TLS stack, and no OpenSSL on any platform.
//!
//! The driver's own `SslMode` has three rungs — disable, prefer, require — and
//! leaves *verification* entirely to the connector. So libpq's top two rungs are
//! `require` on the wire plus a stricter verifier in here, and the inversion
//! worth remembering is that `verify-full` is the cheap one: `rustls` checks the
//! chain and the hostname by default. It is `require` and `verify-ca`, the modes
//! that encrypt without fully establishing who answered, that need code written
//! for them.

use std::sync::Arc;

use rustls::{
    ClientConfig, DigitallySignedStruct, Error, RootCertStore, SignatureScheme,
    client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier},
    client::verify_server_cert_signed_by_trust_anchor,
    crypto::{CryptoProvider, verify_tls12_signature, verify_tls13_signature},
    pki_types::{CertificateDer, PrivateKeyDer, ServerName, UnixTime},
    server::ParsedCertificate,
};
pub use tokio_postgres_rustls::MakeRustlsConnect;

/// What a connection asks of TLS, in libpq's vocabulary because that is the
/// vocabulary every connection string is written in.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum SslMode {
    Disable,
    /// libpq's default, and so dbdelve's: encrypt when the server offers it, and
    /// carry on in the clear when it does not.
    #[default]
    Prefer,
    Require,
    VerifyCa,
    VerifyFull,
}

impl SslMode {
    /// Weakest first, which is the order the form draws them in.
    pub const ALL: [Self; 5] = [
        Self::Disable,
        Self::Prefer,
        Self::Require,
        Self::VerifyCa,
        Self::VerifyFull,
    ];

    /// The spelling libpq uses, which is the spelling that goes back into a URL
    /// and into the profile on disk.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Disable => "disable",
            Self::Prefer => "prefer",
            Self::Require => "require",
            Self::VerifyCa => "verify-ca",
            Self::VerifyFull => "verify-full",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Disable => crate::i18n::t("tls.disable"),
            Self::Prefer => crate::i18n::t("tls.prefer"),
            Self::Require => crate::i18n::t("tls.require"),
            Self::VerifyCa => crate::i18n::t("tls.verify_ca"),
            Self::VerifyFull => crate::i18n::t("tls.verify_full"),
        }
    }

    /// What the mode actually promises, for the line under the selector. A
    /// person choosing between five words deserves to know that two of them
    /// encrypt without checking who answered.
    pub fn explanation(self) -> &'static str {
        match self {
            Self::Disable => crate::i18n::t("tls.never_encrypted"),
            Self::Prefer => crate::i18n::t("tls.encrypted_when_the_server_offers_it_the"),
            Self::Require => crate::i18n::t("tls.always_encrypted_the_certificate_is_not_checked"),
            Self::VerifyCa => crate::i18n::t("tls.the_certificate_must_be_signed_by_a"),
            Self::VerifyFull => crate::i18n::t("tls.the_certificate_must_be_signed_by_a_2"),
        }
    }

    /// An empty value is the default rather than an error: that is what a URL
    /// with no `sslmode` at all means, and both spellings should land in the
    /// same place.
    pub fn parse(value: &str) -> Result<Self, String> {
        match value.trim().to_ascii_lowercase().as_str() {
            "" => Ok(Self::default()),
            "disable" => Ok(Self::Disable),
            "prefer" => Ok(Self::Prefer),
            "require" => Ok(Self::Require),
            "verify-ca" => Ok(Self::VerifyCa),
            "verify-full" => Ok(Self::VerifyFull),
            // libpq tries plaintext first and TLS only if that fails. The
            // driver has no way to express that order, and treating it as
            // `prefer` would reverse it — quietly preferring the opposite
            // thing to the one that was asked for.
            "allow" => Err(
                "sslmode=allow is not supported: the driver cannot try plaintext before TLS."
                    .to_string(),
            ),
            other => Err(format!("sslmode={other} is not an SSL mode.")),
        }
    }

    /// What goes in the connection string. The driver decides only whether to
    /// negotiate and whether a refusal is fatal; everything above that is
    /// decided by the verifier this module builds.
    pub fn driver_mode(self) -> &'static str {
        match self {
            Self::Disable => "disable",
            Self::Prefer => "prefer",
            Self::Require | Self::VerifyCa | Self::VerifyFull => "require",
        }
    }

    /// Whether a root certificate is consulted at all, and so whether naming
    /// one can change the outcome of a connection.
    pub fn checks_certificate(self) -> bool {
        matches!(self, Self::VerifyCa | Self::VerifyFull)
    }
}

/// Name ring as the provider rustls hands to whoever asks for its default,
/// which the MySQL and Redis drivers do, so each calls this before it dials. rustls picks one itself only while
/// exactly one is compiled in, and panics otherwise; the AWS SDK brings
/// aws-lc-rs in for its own HTTPS (see Cargo.toml), so there are two.
pub fn install_provider() {
    // Refused only when one is installed already, which is this one.
    let _ = rustls::crypto::ring::default_provider().install_default();
}

/// The connector for a mode, or `None` for `disable`, which never negotiates.
///
/// Built per connection rather than once: the roots depend on the profile's own
/// certificate file, and a profile pointing at a private CA must not be able to
/// widen what another profile trusts.
///
/// `client_certificate` and `client_key` are libpq's `sslcert` and `sslkey`:
/// both or neither, presented whenever the server asks for one.
pub fn connector(
    mode: SslMode,
    root_certificate: Option<&str>,
    client_certificate: Option<&str>,
    client_key: Option<&str>,
) -> Result<Option<MakeRustlsConnect>, String> {
    if mode == SslMode::Disable {
        // Refused rather than dropped: a server that requires the certificate
        // would otherwise see a login without one and say only that it failed.
        if client_certificate.is_some() || client_key.is_some() {
            return Err("A client certificate needs an sslmode other than disable.".to_string());
        }
        return Ok(None);
    }
    let identity = client_identity(client_certificate, client_key)?;

    // `ring`, matching the provider already in the tree. rustls defaults to
    // `aws-lc-rs`, which would drag in a second crypto library with a C and
    // assembly build — see the pin in Cargo.toml.
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let versions = ClientConfig::builder_with_provider(provider.clone())
        .with_safe_default_protocol_versions()
        .map_err(|error| format!("Could not configure TLS: {error}"))?;

    let verifying = match mode {
        // The one mode that needs nothing written for it, and deliberately the
        // only one that does not go through `dangerous()`.
        SslMode::VerifyFull => versions.with_root_certificates(roots(root_certificate)?),
        SslMode::VerifyCa => versions
            .dangerous()
            .with_custom_certificate_verifier(Arc::new(TrustChainOnly {
                roots: roots(root_certificate)?,
                provider,
            })),
        // libpq's `prefer` and `require` encrypt without asking who answered.
        SslMode::Prefer | SslMode::Require => versions
            .dangerous()
            .with_custom_certificate_verifier(Arc::new(TrustAnyServer { provider })),
        SslMode::Disable => unreachable!("returned above"),
    };
    let config = match identity {
        Some((chain, key)) => verifying
            .with_client_auth_cert(chain, key)
            .map_err(|error| format!("The client certificate cannot be used: {error}"))?,
        None => verifying.with_no_client_auth(),
    };

    Ok(Some(MakeRustlsConnect::new(config)))
}

/// The certificate chain and private key a client presents, read from their
/// PEM files.
///
/// ponytail: PEM only, and the key unencrypted. libpq also reads a DER key and
/// decrypts one with `sslpassword`; either needs the key converted first.
fn client_identity(
    certificate: Option<&str>,
    key: Option<&str>,
) -> Result<Option<(Vec<CertificateDer<'static>>, PrivateKeyDer<'static>)>, String> {
    let (certificate, key) = match (certificate, key) {
        (None, None) => return Ok(None),
        (Some(certificate), Some(key)) => (certificate, key),
        (Some(_), None) => return Err("A client certificate needs its private key.".to_string()),
        (None, Some(_)) => return Err("A client key needs its certificate.".to_string()),
    };
    let open = |path: &str| {
        std::fs::File::open(crate::store::home_expanded(path))
            .map(std::io::BufReader::new)
            .map_err(|error| format!("Could not read {path}: {error}"))
    };
    let chain = rustls_pemfile::certs(&mut open(certificate)?)
        .collect::<Result<Vec<_>, _>>()
        .map_err(|error| format!("Could not read {certificate}: {error}"))?;
    if chain.is_empty() {
        return Err(format!("{certificate} holds no certificates."));
    }
    let private_key = rustls_pemfile::private_key(&mut open(key)?)
        .map_err(|error| format!("Could not read {key}: {error}"))?
        .ok_or_else(|| format!("{key} holds no unencrypted private key."))?;
    Ok(Some((chain, private_key)))
}

/// The roots a certificate is checked against.
fn roots(root_certificate: Option<&str>) -> Result<RootCertStore, String> {
    let mut store = RootCertStore::empty();
    for certificate in root_certificates(root_certificate)? {
        // Each was added once already, to prove it usable.
        let _ = store.add(certificate);
    }
    Ok(store)
}

/// The certificates a verifying connection trusts, for a client that takes
/// them as bytes rather than a store.
///
/// A named file *replaces* the platform's trust store rather than adding to it,
/// which is what libpq's `sslrootcert` does and the only reading that makes a
/// cloud provider's bundle mean anything: the point of pinning RDS's authority
/// is that nothing else is accepted.
pub fn root_certificates(
    root_certificate: Option<&str>,
) -> Result<Vec<CertificateDer<'static>>, String> {
    let mut store = RootCertStore::empty();
    let mut kept = Vec::new();

    let Some(path) = root_certificate else {
        let loaded = rustls_native_certs::load_native_certs();
        for certificate in loaded.certs {
            // A single unparsable certificate in the platform store is not a
            // reason to refuse every connection; an empty store is.
            if store.add(certificate.clone()).is_ok() {
                kept.push(certificate);
            }
        }
        if store.is_empty() {
            return Err(match loaded.errors.first() {
                Some(error) => format!("Could not read the system certificates: {error}"),
                None => "The system holds no certificate authorities.".to_string(),
            });
        }
        return Ok(kept);
    };

    let file = std::fs::File::open(crate::store::home_expanded(path))
        .map_err(|error| format!("Could not read {path}: {error}"))?;
    let mut reader = std::io::BufReader::new(file);
    for certificate in rustls_pemfile::certs(&mut reader) {
        let certificate = certificate.map_err(|error| format!("Could not read {path}: {error}"))?;
        store
            .add(certificate.clone())
            .map_err(|error| format!("{path} does not hold a usable certificate: {error}"))?;
        kept.push(certificate);
    }
    if store.is_empty() {
        return Err(format!("{path} holds no certificates."));
    }
    Ok(kept)
}

/// libpq's `prefer` and `require`: encryption, and no question about who is on
/// the other end.
///
/// Every certificate check here is deliberately a no-op. The handshake
/// signature is still verified, because that is what makes the key exchange
/// work at all — it says the peer holds the key in the certificate it sent, not
/// that the certificate is anybody in particular.
#[derive(Debug)]
struct TrustAnyServer {
    provider: Arc<CryptoProvider>,
}

impl ServerCertVerifier for TrustAnyServer {
    fn verify_server_cert(
        &self,
        _: &CertificateDer<'_>,
        _: &[CertificateDer<'_>],
        _: &ServerName<'_>,
        _: &[u8],
        _: UnixTime,
    ) -> Result<ServerCertVerified, Error> {
        Ok(ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        certificate: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, Error> {
        verify_tls12_signature(
            message,
            certificate,
            dss,
            &self.provider.signature_verification_algorithms,
        )
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        certificate: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, Error> {
        verify_tls13_signature(
            message,
            certificate,
            dss,
            &self.provider.signature_verification_algorithms,
        )
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.provider
            .signature_verification_algorithms
            .supported_schemes()
    }
}

/// libpq's `verify-ca`: the chain must reach a root dbdelve trusts, but the name
/// on the certificate is not compared to the host that was dialled.
///
/// Useful where one authority issues for a fleet and the host names are not
/// stable — and weaker than it looks, because anything that authority ever
/// signed will pass. `verify-full` is the one that says *this* server.
#[derive(Debug)]
struct TrustChainOnly {
    roots: RootCertStore,
    provider: Arc<CryptoProvider>,
}

impl ServerCertVerifier for TrustChainOnly {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        intermediates: &[CertificateDer<'_>],
        _: &ServerName<'_>,
        _: &[u8],
        now: UnixTime,
    ) -> Result<ServerCertVerified, Error> {
        let certificate = ParsedCertificate::try_from(end_entity)?;
        // The whole difference from `verify-full` is the call that is not here:
        // `rustls::client::verify_server_name`.
        verify_server_cert_signed_by_trust_anchor(
            &certificate,
            &self.roots,
            intermediates,
            now,
            self.provider.signature_verification_algorithms.all,
        )?;
        Ok(ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        certificate: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, Error> {
        verify_tls12_signature(
            message,
            certificate,
            dss,
            &self.provider.signature_verification_algorithms,
        )
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        certificate: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, Error> {
        verify_tls13_signature(
            message,
            certificate,
            dss,
            &self.provider.signature_verification_algorithms,
        )
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.provider
            .signature_verification_algorithms
            .supported_schemes()
    }
}

#[cfg(test)]
mod tests {
    /// What the MySQL and Redis drivers call. With ring and aws-lc-rs both
    /// compiled in, it panics unless a default has been named.
    #[test]
    fn rustls_has_a_default_provider_once_one_is_installed() {
        super::install_provider();
        let _ = rustls::ClientConfig::builder();
    }

    use super::*;

    #[test]
    fn every_mode_round_trips_through_the_spelling_it_is_stored_as() {
        for mode in SslMode::ALL {
            assert_eq!(SslMode::parse(mode.as_str()), Ok(mode), "{mode:?}");
        }
    }

    #[test]
    fn an_absent_sslmode_is_the_libpq_default_rather_than_an_error() {
        assert_eq!(SslMode::parse(""), Ok(SslMode::Prefer));
        assert_eq!(SslMode::parse("  "), Ok(SslMode::Prefer));
        assert_eq!(SslMode::parse("VERIFY-FULL"), Ok(SslMode::VerifyFull));
    }

    #[test]
    fn a_mode_dbdelve_cannot_honour_is_refused_by_name() {
        // Never silently downgraded to `prefer`: `allow` asks for plaintext
        // first, which is the opposite order.
        assert!(SslMode::parse("allow").is_err());
        assert!(SslMode::parse("verify").is_err());
    }

    #[test]
    fn the_driver_only_ever_sees_the_three_rungs_it_has() {
        // Everything above `require` is this module's job. Handing the driver
        // "verify-full" would fail its own parser as an invalid connection
        // string, naming neither the option nor the reason.
        for mode in SslMode::ALL {
            assert!(
                ["disable", "prefer", "require"].contains(&mode.driver_mode()),
                "{mode:?} sends {}",
                mode.driver_mode()
            );
        }
        assert_eq!(SslMode::VerifyFull.driver_mode(), "require");
        assert_eq!(SslMode::VerifyCa.driver_mode(), "require");
    }

    #[test]
    fn only_the_verifying_modes_consult_a_root_certificate() {
        assert!(!SslMode::Disable.checks_certificate());
        assert!(!SslMode::Prefer.checks_certificate());
        assert!(!SslMode::Require.checks_certificate());
        assert!(SslMode::VerifyCa.checks_certificate());
        assert!(SslMode::VerifyFull.checks_certificate());
    }

    #[test]
    fn disable_builds_no_connector_and_every_other_mode_builds_one() {
        assert!(
            connector(SslMode::Disable, None, None, None)
                .unwrap()
                .is_none()
        );
        // These two never read a trust store, so they cannot fail on a machine
        // that has none.
        assert!(
            connector(SslMode::Prefer, None, None, None)
                .unwrap()
                .is_some()
        );
        assert!(
            connector(SslMode::Require, None, None, None)
                .unwrap()
                .is_some()
        );
    }

    #[test]
    fn a_client_certificate_is_presented_only_with_its_own_key() {
        const CERTIFICATE: &str = "-----BEGIN CERTIFICATE-----
MIIBVzCB/qADAgECAhQrT44QBy87Bbe1WR3cR2nJLEr2rTAKBggqhkjOPQQDAjAR
MQ8wDQYDVQQDDAZjbGllbnQwIBcNMjYxMjA4MTAzNTU5WhgPMjEyNjExMTQxMDM1
NTlaMBExDzANBgNVBAMMBmNsaWVudDBZMBMGByqGSM49AgEGCCqGSM49AwEHA0IA
BDqINV/CFHEQrTNRLM2MW0Yk02pbVblUO9AzrRT/AV8bIAA6fOoMGnA8cDhgk5Ld
hD7I5KMAIgKTJZHYOXyIGjejMjAwMB0GA1UdDgQWBBQ4jxY5jxvzfWtheImfSsoo
46M+AzAPBgNVHRMBAf8EBTADAQH/MAoGCCqGSM49BAMCA0gAMEUCIQCaZDs8nsOx
iXomBQV+oYFrKN70uu0PRbqHVWhkyOgKJAIgUfEHq4TqRSckQwwGE8bjWvhNu0iR
BDphksAHuYhbqMw=
-----END CERTIFICATE-----
";
        const KEY: &str = "-----BEGIN PRIVATE KEY-----
MIGHAgEAMBMGByqGSM49AgEGCCqGSM49AwEHBG0wawIBAQQgGoHPygQJihQ5VFbJ
W7YzmS1j0f60UfOtiFy59RyPs5ehRANCAAQ6iDVfwhRxEK0zUSzNjFtGJNNqW1W5
VDvQM60U/wFfGyAAOnzqDBpwPHA4YJOS3YQ+yOSjACICkyWR2Dl8iBo3
-----END PRIVATE KEY-----
";
        const OTHER_KEY: &str = "-----BEGIN PRIVATE KEY-----
MIGHAgEAMBMGByqGSM49AgEGCCqGSM49AwEHBG0wawIBAQQg6SAlSTuyZLyl1wMQ
ps1wQMi3YQe2tKdPjhoMHNIyrdChRANCAASGhwdJD+Sn4H3Q7wTtijWCSao7+KsM
793yy9hxrvyDWMxwdGItWiX/X7emdq4LZrCr8NWFUGQgXVSMH1YJyDj/
-----END PRIVATE KEY-----
";
        let file = |name: &str, contents: &str| {
            let path =
                std::env::temp_dir().join(format!("dbdelve-tls-{}-{name}.pem", std::process::id()));
            std::fs::write(&path, contents).unwrap();
            path.to_string_lossy().into_owned()
        };
        let certificate = file("client", CERTIFICATE);
        let presented = |key: &str| {
            connector(SslMode::Require, None, Some(&certificate), Some(key)).map(|c| c.is_some())
        };
        assert_eq!(presented(&file("key", KEY)), Ok(true));
        assert!(
            presented(&file("other-key", OTHER_KEY))
                .is_err_and(|error| error.contains("cannot be used"))
        );
    }

    #[test]
    fn a_client_certificate_comes_with_its_key_and_never_goes_unsent() {
        let half = |certificate, key| connector(SslMode::Require, None, certificate, key).err();
        assert!(half(Some("/c.pem"), None).unwrap().contains("private key"));
        assert!(half(None, Some("/k.pem")).unwrap().contains("certificate"));
        assert!(
            connector(SslMode::Disable, None, Some("/c.pem"), Some("/k.pem"))
                .is_err_and(|error| error.contains("disable"))
        );
    }

    #[test]
    fn a_named_root_certificate_that_is_not_there_is_an_error_not_a_fallback() {
        // Falling back to the platform store would trust a wider set than the
        // profile asked for, which is the one thing pinning a CA is meant to
        // prevent.
        let missing = connector(SslMode::VerifyFull, Some("/nonexistent/ca.pem"), None, None);
        assert!(missing.is_err());
        assert!(connector(SslMode::VerifyCa, Some("/nonexistent/ca.pem"), None, None).is_err());
    }
}
