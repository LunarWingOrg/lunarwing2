#![cfg(all(feature = "postgres", feature = "integration"))]
//! In-memory proof that the PostgreSQL TLS policy steers the wire offer.
//!
//! PostgreSQL 17's `ssl_ecdh_curve` predates TLS 1.3 group lists, so a real
//! server cannot be steered to X25519 or X25519MLKEM768 on every platform.
//! These tests close that gap by handshaking the exact `db::tls` client
//! `ClientConfig` against an in-process rustls server over `tokio::io::duplex`,
//! with a pinned CA so certificate verification really runs:
//!
//! - the server is configured with a hybrid group only: `hybrid-first` and
//!   `hybrid-required` negotiate `X25519MLKEM768`
//! - the server is classical only: `hybrid-first` falls back, `hybrid-required`
//!   fails closed with a handshake failure, `classical-only` connects
//!
//! `tests/db_tls_kex_policy.rs` (integration feature) additionally drives real
//! `initdb` clusters where the platform PostgreSQL can be steered.

use std::sync::Arc;

use lunarwing::db::tls::{MakeObservedRustlsConnect, client_config_with_extra_roots_for_tests};
use lunarwing::db::tls_kex::{DbTlsKexPolicy, clear_observations, observations};
use rustls::crypto::aws_lc_rs::kx_group;
use rustls::crypto::{CryptoProvider, SupportedKxGroup};

/// Throwaway CA, `localhost` leaf, and matching EC key (valid to 2036).
const CA_PEM: &str = include_str!("fixtures/db_tls_kex_ca.pem");
const LEAF_PEM: &str = include_str!("fixtures/db_tls_kex_leaf.pem");
const LEAF_KEY_PEM: &str = include_str!("fixtures/db_tls_kex_leaf.key");

const HYBRID_GROUP: rustls::NamedGroup = rustls::NamedGroup::X25519MLKEM768;

fn certs(pem: &str) -> Vec<rustls::pki_types::CertificateDer<'static>> {
    rustls_pemfile::certs(&mut std::io::BufReader::new(pem.as_bytes()))
        .collect::<Result<Vec<_>, _>>()
        .expect("fixture certificate parses")
}

fn private_key() -> rustls::pki_types::PrivateKeyDer<'static> {
    rustls_pemfile::private_key(&mut std::io::BufReader::new(LEAF_KEY_PEM.as_bytes()))
        .expect("fixture key parses")
        .expect("fixture key present")
}

/// Server provider that offers exactly `groups`.
fn server_provider(groups: Vec<&'static dyn SupportedKxGroup>) -> Arc<CryptoProvider> {
    let mut provider = rustls::crypto::aws_lc_rs::default_provider();
    provider.kx_groups = groups;
    Arc::new(provider)
}

fn server_config(groups: Vec<&'static dyn SupportedKxGroup>) -> rustls::ServerConfig {
    rustls::ServerConfig::builder_with_provider(server_provider(groups))
        .with_safe_default_protocol_versions()
        .expect("server protocol versions")
        .with_no_client_auth()
        .with_single_cert(certs(LEAF_PEM), private_key())
        .expect("server certificate installs")
}

/// Last group the connector recorded for `policy`, as a `NamedGroup`.
///
/// The observation sink is process-wide and tests run in parallel, so the
/// search is filtered by policy and takes the newest match.
fn negotiated_from_observations(policy: DbTlsKexPolicy) -> rustls::NamedGroup {
    let observed = observations();
    let name = observed
        .iter()
        .rev()
        .find(|observation| observation.policy == policy)
        .and_then(|observation| observation.group.clone())
        .expect("connector recorded a negotiated group");
    match name.as_str() {
        "X25519MLKEM768" => rustls::NamedGroup::X25519MLKEM768,
        "secp256r1MLKEM768" => rustls::NamedGroup::secp256r1MLKEM768,
        "X25519" => rustls::NamedGroup::X25519,
        "secp256r1" => rustls::NamedGroup::secp256r1,
        "secp384r1" => rustls::NamedGroup::secp384r1,
        other => panic!("unexpected negotiated group {other}"),
    }
}

/// Run one handshake against `server`; return the group the connector
/// recorded, or the client-side failure text.
async fn handshake_group(
    policy: DbTlsKexPolicy,
    server: rustls::ServerConfig,
) -> Result<rustls::NamedGroup, String> {
    clear_observations();
    let client_config =
        client_config_with_extra_roots_for_tests(policy, &certs(CA_PEM)).expect("client config");
    // Drive the real connector so the recorded observation and log path run.
    let mut connector = MakeObservedRustlsConnect::for_tests(client_config, policy);
    let tls_connect =
        tokio_postgres::tls::MakeTlsConnect::<tokio::io::DuplexStream>::make_tls_connect(
            &mut connector,
            "localhost",
        )
        .expect("connector builds");

    let (client_io, server_io) = tokio::io::duplex(16 * 1024);
    let acceptor = tokio_rustls::TlsAcceptor::from(Arc::new(server));
    let server_task = tokio::spawn(async move {
        // The server side either completes or sees the client's alert; both
        // are expected in the fail-closed case.
        let _ = acceptor.accept(server_io).await;
    });

    let result = tokio_postgres::tls::TlsConnect::connect(tls_connect, client_io).await;
    let outcome = match &result {
        Ok(_) => Ok(negotiated_from_observations(policy)),
        Err(error) => Err(error.to_string()),
    };
    drop(result);
    let _ = server_task.await;
    outcome
}

/// The connector itself (not raw rustls) must record the negotiated group,
/// because that is what feeds the WI#1051 inventory log line.
#[tokio::test]
async fn connector_records_negotiated_group() {
    clear_observations();
    let server = server_config(vec![kx_group::X25519MLKEM768]);
    let group = handshake_group(DbTlsKexPolicy::HybridFirst, server)
        .await
        .expect("handshake succeeds");
    assert_eq!(group, HYBRID_GROUP);
    let last = observations()
        .into_iter()
        .rev()
        .find(|observation| observation.policy == DbTlsKexPolicy::HybridFirst)
        .expect("one handshake, one observation");
    assert_eq!(last.group.as_deref(), Some("X25519MLKEM768"));
}

#[tokio::test]
async fn hybrid_first_negotiates_hybrid_against_hybrid_server() {
    let server = server_config(vec![kx_group::X25519MLKEM768]);
    let group = handshake_group(DbTlsKexPolicy::HybridFirst, server)
        .await
        .expect("hybrid-first connects to a hybrid server");
    assert_eq!(group, HYBRID_GROUP);
}

#[tokio::test]
async fn hybrid_required_negotiates_hybrid_against_hybrid_server() {
    let server = server_config(vec![kx_group::X25519MLKEM768]);
    let group = handshake_group(DbTlsKexPolicy::HybridRequired, server)
        .await
        .expect("hybrid-required connects to a hybrid server");
    assert_eq!(group, HYBRID_GROUP);
}

#[tokio::test]
async fn hybrid_first_falls_back_against_classical_server() {
    let server = server_config(vec![kx_group::X25519, kx_group::SECP256R1]);
    let group = handshake_group(DbTlsKexPolicy::HybridFirst, server)
        .await
        .expect("hybrid-first falls back to a classical server");
    assert_ne!(group, HYBRID_GROUP);
}

#[tokio::test]
async fn classical_only_connects_to_classical_server() {
    let server = server_config(vec![kx_group::X25519, kx_group::SECP256R1]);
    let group = handshake_group(DbTlsKexPolicy::ClassicalOnly, server)
        .await
        .expect("classical-only connects to a classical server");
    assert_ne!(group, HYBRID_GROUP);
}

#[tokio::test]
async fn hybrid_required_fails_closed_against_classical_server() {
    let server = server_config(vec![kx_group::X25519, kx_group::SECP256R1]);
    let error = match handshake_group(DbTlsKexPolicy::HybridRequired, server).await {
        Ok(group) => panic!("hybrid-required accepted a classical group: {group:?}"),
        Err(error) => error,
    };
    assert!(
        error.contains("handshake") || error.contains("alert"),
        "expected a handshake failure, got: {error}"
    );
}
