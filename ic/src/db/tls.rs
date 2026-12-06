//! TLS connector factory for PostgreSQL connections.
//!
//! Builds a [`deadpool_postgres::Pool`] with the appropriate TLS connector
//! based on the configured [`SslMode`].  Uses `rustls` with system root
//! certificates — the same TLS stack that `reqwest` already uses for HTTP.
//!
//! The crypto provider is `aws-lc-rs` (see [`crate::db::tls_kex`]), not ring,
//! so PostgreSQL connections can offer hybrid post-quantum KEX
//! (`X25519MLKEM768`). `LUNARWING_DB_TLS_KEX_POLICY` narrows or widens that
//! offer; `hybrid-required` fails the handshake against a classical-only
//! server instead of silently downgrading.

use std::sync::Arc;

use deadpool_postgres::{Pool, Runtime};
use thiserror::Error;
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio_postgres::NoTls;
use tokio_postgres::tls::{ChannelBinding, TlsConnect, TlsStream};
use tokio_rustls::TlsConnector;

use crate::config::SslMode;
use crate::db::tls_kex::DbTlsKexPolicy;

#[derive(Debug, Error)]
pub enum CreatePoolError {
    #[error("{0}")]
    Pool(#[from] deadpool_postgres::CreatePoolError),
    #[error("postgres TLS configuration failed: {0}")]
    TlsConfig(#[from] rustls::Error),
}

/// Build a rustls `ClientConfig` with the policy's provider, the platform's
/// root certificate store, and any additional trusted roots.
///
/// `extra_roots` is for self-contained live tests with a throwaway
/// self-signed server certificate; production passes an empty slice.
pub fn client_config_with_extra_roots_for_tests(
    policy: DbTlsKexPolicy,
    extra_roots: &[rustls::pki_types::CertificateDer<'static>],
) -> Result<rustls::ClientConfig, rustls::Error> {
    client_config_with_extra_roots(policy, extra_roots)
}

fn client_config_with_extra_roots(
    policy: DbTlsKexPolicy,
    extra_roots: &[rustls::pki_types::CertificateDer<'static>],
) -> Result<rustls::ClientConfig, rustls::Error> {
    let mut root_store = rustls::RootCertStore::empty();
    let native = rustls_native_certs::load_native_certs();
    for e in &native.errors {
        tracing::warn!("error loading system root certs: {e}");
    }
    for cert in native.certs {
        if let Err(e) = root_store.add(cert) {
            tracing::warn!("skipping invalid system root cert: {e}");
        }
    }
    for cert in extra_roots {
        // Caller-provided test root; any error is a caller bug, not a server
        // problem, so propagate rather than silently trusting nothing.
        root_store
            .add(cert.clone())
            .map_err(|e| rustls::Error::General(e.to_string()))?;
    }
    if root_store.is_empty() {
        tracing::error!("no system root certificates found -- TLS connections will fail");
    }
    let config = rustls::ClientConfig::builder_with_provider(policy.provider())
        .with_safe_default_protocol_versions()?
        .with_root_certificates(root_store)
        .with_no_client_auth();
    tracing::info!(
        policy = %policy,
        "PostgreSQL TLS client configured"
    );
    Ok(config)
}

/// `MakeTlsConnect` wrapper that records the negotiated KEX group once the
/// handshake completes.
///
/// `tokio_postgres_rustls::MakeRustlsConnect` closes over its own stream type,
/// so it cannot be wrapped without reimplementing it. This mirrors its
/// (small) surface: build a `TlsConnector`, then return the handshake future.
#[derive(Clone)]
pub struct MakeObservedRustlsConnect {
    config: Arc<rustls::ClientConfig>,
    policy: DbTlsKexPolicy,
}

impl MakeObservedRustlsConnect {
    fn new(config: rustls::ClientConfig, policy: DbTlsKexPolicy) -> Self {
        Self {
            config: Arc::new(config),
            policy,
        }
    }

    /// Production-shaped connector for tests that drive it directly.
    pub fn for_tests(config: rustls::ClientConfig, policy: DbTlsKexPolicy) -> Self {
        Self::new(config, policy)
    }
}

/// Per-connection connector handed to `tokio-postgres`.
pub struct ObservedRustlsConnect {
    connector: TlsConnector,
    hostname: String,
    policy: DbTlsKexPolicy,
}

impl<S> tokio_postgres::tls::MakeTlsConnect<S> for MakeObservedRustlsConnect
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    type Stream = ObservedTlsStream<S>;
    type TlsConnect = ObservedRustlsConnect;
    type Error = std::convert::Infallible;

    fn make_tls_connect(&mut self, hostname: &str) -> Result<Self::TlsConnect, Self::Error> {
        Ok(ObservedRustlsConnect {
            connector: TlsConnector::from(Arc::clone(&self.config)),
            hostname: hostname.to_owned(),
            policy: self.policy,
        })
    }
}

/// Handshake future that records the negotiated group on success.
pub enum ObservedConnectFuture<S> {
    /// A real handshake in flight. Boxed: `Connect<S>` is ~1 KiB while the
    /// error variant carries no data.
    Connecting {
        inner: Box<tokio_rustls::Connect<S>>,
        policy: DbTlsKexPolicy,
    },
    /// The hostname was not a valid TLS server name.
    InvalidServerName,
}

impl<S> std::future::Future for ObservedConnectFuture<S>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    type Output = std::io::Result<ObservedTlsStream<S>>;

    fn poll(
        self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Self::Output> {
        // `ObservedConnectFuture` is the outer struct; the pinned inner future
        // is safe to project because the other field is Copy and not
        // address-sensitive.
        let this = self.get_mut();
        match this {
            Self::InvalidServerName => std::task::Poll::Ready(Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "invalid TLS server name",
            ))),
            Self::Connecting { inner, policy } => {
                let policy = *policy;
                std::pin::Pin::new(inner.as_mut()).poll(cx).map(|result| {
                    result.map(|stream| {
                        let group = stream.get_ref().1.negotiated_key_exchange_group();
                        crate::db::tls_kex::record_negotiated(
                            policy,
                            group.map(|group| group.name()),
                        );
                        ObservedTlsStream(stream)
                    })
                })
            }
        }
    }
}

impl<S> TlsConnect<S> for ObservedRustlsConnect
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    type Stream = ObservedTlsStream<S>;
    type Error = std::io::Error;
    type Future = ObservedConnectFuture<S>;

    fn connect(self, stream: S) -> Self::Future {
        match rustls::pki_types::ServerName::try_from(self.hostname) {
            Ok(hostname) => ObservedConnectFuture::Connecting {
                inner: Box::new(self.connector.connect(hostname, stream)),
                policy: self.policy,
            },
            Err(_) => ObservedConnectFuture::InvalidServerName,
        }
    }
}

/// TLS stream wrapper that exposes the same surface `tokio-postgres` needs,
/// plus channel binding identical to `tokio-postgres-rustls`.
pub struct ObservedTlsStream<S>(tokio_rustls::client::TlsStream<S>);

impl<S> TlsStream for ObservedTlsStream<S>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    fn channel_binding(&self) -> ChannelBinding {
        let (_, session) = self.0.get_ref();
        match session.peer_certificates() {
            Some(certs) if !certs.is_empty() => {
                let Some(digest) = tokio_postgres_rustls_channel_binding(certs[0].as_ref()) else {
                    return ChannelBinding::none();
                };
                ChannelBinding::tls_server_end_point(digest)
            }
            _ => ChannelBinding::none(),
        }
    }
}

/// `tls-server-end-point` digest for a peer certificate (RFC 5929).
///
/// Mirrors `tokio-postgres-rustls 0.14`: SHA-1 is upgraded to SHA-256 per
/// RFC 5929 §4.1, and algorithms without a defined digest (Ed25519 and other
/// pure signature schemes) yield channel binding none.
fn tokio_postgres_rustls_channel_binding(cert_der: &[u8]) -> Option<Vec<u8>> {
    use sha2::{Digest, Sha256, Sha384, Sha512};
    use x509_cert::der::oid::ObjectIdentifier;
    use x509_cert::der::oid::db::rfc5912::{
        ECDSA_WITH_SHA_256, ECDSA_WITH_SHA_384, ID_SHA_1, ID_SHA_256, ID_SHA_384, ID_SHA_512,
        SHA_1_WITH_RSA_ENCRYPTION, SHA_256_WITH_RSA_ENCRYPTION, SHA_384_WITH_RSA_ENCRYPTION,
        SHA_512_WITH_RSA_ENCRYPTION,
    };
    use x509_cert::{Certificate, der::Decode};

    let certificate = Certificate::from_der(cert_der).ok()?;
    let algorithm: ObjectIdentifier = certificate.signature_algorithm.oid;
    let digest = match algorithm {
        ID_SHA_1
        | ID_SHA_256
        | SHA_1_WITH_RSA_ENCRYPTION
        | SHA_256_WITH_RSA_ENCRYPTION
        | ECDSA_WITH_SHA_256 => Sha256::digest(cert_der).to_vec(),
        ID_SHA_384 | SHA_384_WITH_RSA_ENCRYPTION | ECDSA_WITH_SHA_384 => {
            Sha384::digest(cert_der).to_vec()
        }
        ID_SHA_512 | SHA_512_WITH_RSA_ENCRYPTION => Sha512::digest(cert_der).to_vec(),
        _ => return None,
    };
    Some(digest)
}

impl<S> AsyncRead for ObservedTlsStream<S>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    fn poll_read(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        std::pin::Pin::new(&mut self.0).poll_read(cx, buf)
    }
}

impl<S> AsyncWrite for ObservedTlsStream<S>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    fn poll_write(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &[u8],
    ) -> std::task::Poll<std::io::Result<usize>> {
        std::pin::Pin::new(&mut self.0).poll_write(cx, buf)
    }

    fn poll_flush(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        std::pin::Pin::new(&mut self.0).poll_flush(cx)
    }

    fn poll_shutdown(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        std::pin::Pin::new(&mut self.0).poll_shutdown(cx)
    }
}

/// Create a [`deadpool_postgres::Pool`] with the appropriate TLS connector.
///
/// - `Disable` → plain TCP (no TLS)
/// - `Prefer` / `Require` → rustls with system root certificates
///
/// **Note:** `Prefer` and `Require` currently behave identically — both
/// provide a TLS connector and will fail if the server rejects the TLS
/// handshake.  True `prefer` semantics (retry without TLS on failure)
/// would require reconnection logic that tokio-postgres does not provide
/// out of the box.  The three-variant enum is kept for forward-compatibility
/// and familiarity with libpq's `sslmode` parameter.
pub fn create_pool(
    config: &deadpool_postgres::Config,
    ssl_mode: SslMode,
) -> Result<Pool, CreatePoolError> {
    create_pool_with_policy_and_roots(config, ssl_mode, DbTlsKexPolicy::from_env(), &[])
}

/// [`create_pool_with_policy`] plus explicit trusted roots.
///
/// Live tests use this to trust their throwaway self-signed server.
pub fn create_pool_with_policy_and_roots(
    config: &deadpool_postgres::Config,
    ssl_mode: SslMode,
    policy: DbTlsKexPolicy,
    extra_roots: &[rustls::pki_types::CertificateDer<'static>],
) -> Result<Pool, CreatePoolError> {
    create_pool_with_policy_impl(config, ssl_mode, policy, extra_roots)
}

/// [`create_pool`] with an explicit KEX policy instead of the environment.
pub fn create_pool_with_policy(
    config: &deadpool_postgres::Config,
    ssl_mode: SslMode,
    policy: DbTlsKexPolicy,
) -> Result<Pool, CreatePoolError> {
    create_pool_with_policy_impl(config, ssl_mode, policy, &[])
}

fn create_pool_with_policy_impl(
    config: &deadpool_postgres::Config,
    ssl_mode: SslMode,
    policy: DbTlsKexPolicy,
    extra_roots: &[rustls::pki_types::CertificateDer<'static>],
) -> Result<Pool, CreatePoolError> {
    match ssl_mode {
        SslMode::Disable => config
            .create_pool(Some(Runtime::Tokio1), NoTls)
            .map_err(CreatePoolError::from),
        SslMode::Prefer | SslMode::Require => {
            let tls = MakeObservedRustlsConnect::new(
                client_config_with_extra_roots(policy, extra_roots)?,
                policy,
            );
            config
                .create_pool(Some(Runtime::Tokio1), tls)
                .map_err(CreatePoolError::from)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn create_pool_disable_mode() {
        let mut config = deadpool_postgres::Config::new();
        config.url = Some("postgres://localhost/test".to_string());
        // Should succeed — pool is created lazily, no actual connection needed.
        let pool = create_pool(&config, SslMode::Disable);
        assert!(pool.is_ok());
    }

    #[test]
    fn create_pool_prefer_mode() {
        let mut config = deadpool_postgres::Config::new();
        config.url = Some("postgres://localhost/test".to_string());
        let pool = create_pool(&config, SslMode::Prefer);
        assert!(pool.is_ok());
    }

    #[test]
    fn create_pool_require_mode() {
        let mut config = deadpool_postgres::Config::new();
        config.url = Some("postgres://localhost/test".to_string());
        let pool = create_pool(&config, SslMode::Require);
        assert!(pool.is_ok());
    }

    #[test]
    fn client_config_uses_policy_groups() {
        for policy in [
            DbTlsKexPolicy::HybridFirst,
            DbTlsKexPolicy::HybridRequired,
            DbTlsKexPolicy::ClassicalOnly,
        ] {
            let config = client_config_with_extra_roots(policy, &[]).expect("client config builds");
            let provider = config.crypto_provider();
            let groups = policy_groups(policy);
            assert_eq!(provider.kx_groups.len(), groups.len());
            for (a, b) in provider.kx_groups.iter().zip(groups.iter()) {
                assert_eq!(a.name(), b.name());
            }
            let offered: Vec<String> = config
                .crypto_provider()
                .kx_groups
                .iter()
                .map(|group| DbTlsKexPolicy::group_name(group.name()))
                .collect();
            // `hybrid-first` mirrors the rustls default list, which leads
            // with X25519MLKEM768 but does not carry the secp256r1 hybrid;
            // `hybrid-required` adds it. Classical-only carries neither.
            let hybrid = crate::db::tls_kex::hybrid_group_names();
            let expected = match policy {
                DbTlsKexPolicy::ClassicalOnly => [false, false],
                DbTlsKexPolicy::HybridFirst => [true, false],
                DbTlsKexPolicy::HybridRequired => [true, true],
            };
            for (name, expected) in hybrid.iter().zip(expected) {
                assert_eq!(
                    offered.contains(name),
                    expected,
                    "policy {policy} and group {name} disagree"
                );
            }
        }
    }

    fn policy_groups(policy: DbTlsKexPolicy) -> Vec<&'static dyn rustls::crypto::SupportedKxGroup> {
        // `kx_groups` is private to the module; recover the effective list by
        // building the provider, which is the same source `client_config` uses.
        policy.provider().kx_groups.clone()
    }
}
