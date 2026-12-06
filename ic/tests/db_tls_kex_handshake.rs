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

#![cfg(feature = "postgres")]

use std::sync::Arc;

use lunarwing::db::tls::client_config_with_extra_roots_for_tests;
use lunarwing::db::tls_kex::DbTlsKexPolicy;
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

/// Run one handshake against `server`; return the group the client
/// negotiated, or the client-side failure text.
async fn handshake_group(
    policy: DbTlsKexPolicy,
    server: rustls::ServerConfig,
) -> Result<rustls::NamedGroup, String> {
    let client_config =
        client_config_with_extra_roots_for_tests(policy, &certs(CA_PEM)).expect("client config");
    let client = tokio_rustls::TlsConnector::from(Arc::new(client_config));

    let (client_io, server_io) = tokio::io::duplex(16 * 1024);
    let acceptor = tokio_rustls::TlsAcceptor::from(Arc::new(server));
    let server_task = tokio::spawn(async move {
        // The server side either completes or sees the client's alert; both
        // are expected in the fail-closed case.
        let _ = acceptor.accept(server_io).await;
    });

    let name = rustls::pki_types::ServerName::try_from("localhost").expect("server name");
    let result = client.connect(name, client_io).await;
    let outcome = match &result {
        Ok(tls) => tls
            .get_ref()
            .1
            .negotiated_key_exchange_group()
            .map(|group| group.name())
            .ok_or_else(|| "handshake completed without a key-exchange group".to_string()),
        Err(error) => Err(error.to_string()),
    };
    drop(result);
    let _ = server_task.await;
    outcome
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
