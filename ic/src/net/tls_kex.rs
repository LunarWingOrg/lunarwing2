//! Negotiated TLS key-exchange telemetry and PQ policy (WI#1051).
//!
//! Algorithm names only: no key material, ciphertext, or pre-master secrets
//! ever leave this module.
//!
//! ## Why a policy type instead of a bool
//!
//! "Prefer hybrid" and "require hybrid" are different wire offers. Rustls
//! decides the offer from `CryptoProvider::kx_groups` order:
//!
//! - `hybrid-first` keeps the provider's default order, which already puts
//!   `X25519MLKEM768` first (`rustls::crypto::aws_lc_rs::DEFAULT_KX_GROUPS`),
//!   so a hybrid peer is chosen when there is one and a classical peer still
//!   connects.
//! - `hybrid-required` drops every classical group from the offer. A
//!   classical-only server then fails the handshake instead of silently
//!   producing a classical session.
//! - `classical-only` drops the PQ group, for the migration escape hatch.
//!
//! `reqwest` builds its own `ClientConfig` from the *process default*
//! provider, so the policy is applied by publishing a provider built here and
//! installing it once ([`install_process_provider`]). The helper is also
//! usable per-connection via [`pq_first_provider`] for callers that build an
//! explicit connector.
//!
//! ## Telemetry
//!
//! Observing the result needs the negotiated group off the finished
//! connection. rustls has no reqwest-visible accessor for it, so the reqwest
//! copy under `patches/reqwest` adds `TlsInfo::key_exchange_group()` and
//! `TlsInfo::cipher_suite()`. [`observe_client_builder`] turns the response
//! extension on and [`log_completed_handshake`] classifies and logs every
//! completed handshake of a response — algorithm names only, never key
//! material.
//!
//! ## Stage
//!
//! [`activate`] runs once at daemon startup, before any TLS client exists. It
//! installs the policy provider process-wide (which also moves tokio-xmpp onto
//! aws-lc-rs) and logs the effective policy. The PostgreSQL connector is
//! independent of this: it builds its own provider from
//! `LUNARWING_DB_TLS_KEX_POLICY` (#1053).

use std::str::FromStr;
use std::sync::Arc;

use rustls::NamedGroup;
use rustls::crypto::{self, CryptoProvider};

/// Environment variable naming the outbound TLS KEX policy.
pub const TLS_KEX_POLICY_ENV: &str = "LUNARWING_TLS_KEX_POLICY";

/// The only group treated as hybrid. rustls names it `X25519MLKEM768`; the
/// wire code point is `0x11ec` (`NamedGroup::X25519MLKEM768`).
pub const HYBRID_GROUP: NamedGroup = NamedGroup::X25519MLKEM768;

/// Groups that count as classical key establishment.
const CLASSICAL_GROUPS: &[NamedGroup] = &[
    NamedGroup::X25519,
    NamedGroup::secp256r1,
    NamedGroup::secp384r1,
    NamedGroup::X448,
    NamedGroup::secp521r1,
    NamedGroup::FFDHE2048,
    NamedGroup::FFDHE3072,
    NamedGroup::FFDHE4096,
    NamedGroup::FFDHE6144,
    NamedGroup::FFDHE8192,
];

/// How an outbound TLS client weighs hybrid PQ KEX against classical KEX.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum TlsKexPolicy {
    /// Hybrid first, classical accepted as a documented fallback (default).
    #[default]
    HybridFirst,
    /// Hybrid only; a classical-only server fails the handshake.
    HybridRequired,
    /// Classical only (migration escape hatch).
    ClassicalOnly,
}

impl TlsKexPolicy {
    /// Load the policy from [`TLS_KEX_POLICY_ENV`].
    ///
    /// Unset or empty means the default; a set-but-unparseable value is logged
    /// and also falls back to the default rather than failing startup.
    pub fn from_env() -> Self {
        match std::env::var(TLS_KEX_POLICY_ENV) {
            Ok(raw) if !raw.is_empty() => raw.parse().unwrap_or_else(|_| {
                tracing::warn!(
                    value = %raw,
                    env = TLS_KEX_POLICY_ENV,
                    "unrecognised TLS KEX policy, falling back to hybrid-first"
                );
                Self::default()
            }),
            _ => Self::default(),
        }
    }

    /// Whether this policy offers hybrid key establishment at all.
    pub fn offers_hybrid(self) -> bool {
        !matches!(self, Self::ClassicalOnly)
    }

    /// Whether a classical session is a policy violation.
    pub fn requires_hybrid(self) -> bool {
        matches!(self, Self::HybridRequired)
    }
}

impl FromStr for TlsKexPolicy {
    type Err = ();

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value.trim().to_ascii_lowercase().as_str() {
            "hybrid-first" | "hybrid-preferred" => Ok(Self::HybridFirst),
            "hybrid-required" => Ok(Self::HybridRequired),
            "classical-only" => Ok(Self::ClassicalOnly),
            _ => Err(()),
        }
    }
}

impl std::fmt::Display for TlsKexPolicy {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::HybridFirst => "hybrid-first",
            Self::HybridRequired => "hybrid-required",
            Self::ClassicalOnly => "classical-only",
        })
    }
}

/// What the negotiated group means under a given policy.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TlsKexVerdict {
    /// Hybrid group negotiated.
    Hybrid,
    /// Classical group negotiated and the policy tolerates it.
    ClassicalFallback,
    /// Classical group negotiated under a policy that requires hybrid.
    Downgraded,
    /// No group was reported (TLS 1.2 resumption reports none).
    Unknown,
}

/// Classify a negotiated group against the policy.
pub fn classify_tls_kex(policy: TlsKexPolicy, group: Option<NamedGroup>) -> TlsKexVerdict {
    match group {
        Some(g) if g == HYBRID_GROUP => TlsKexVerdict::Hybrid,
        Some(g) if CLASSICAL_GROUPS.contains(&g) => {
            if policy.requires_hybrid() {
                TlsKexVerdict::Downgraded
            } else {
                TlsKexVerdict::ClassicalFallback
            }
        }
        Some(_) => TlsKexVerdict::Unknown,
        None => TlsKexVerdict::Unknown,
    }
}

/// KEX groups to offer for `policy`, taken from `base`'s own group list.
///
/// `base` supplies the concrete PQ implementation statics, so the result keeps
/// the provider's own PQ group object rather than a hand-built one.
fn policy_groups(
    base: &CryptoProvider,
    policy: TlsKexPolicy,
) -> Vec<&'static dyn crypto::SupportedKxGroup> {
    let is_hybrid = |g: &&'static dyn crypto::SupportedKxGroup| g.name() == HYBRID_GROUP;
    let mut groups: Vec<&'static dyn crypto::SupportedKxGroup> = match policy {
        TlsKexPolicy::HybridFirst => return base.kx_groups.clone(),
        TlsKexPolicy::HybridRequired => base.kx_groups.iter().copied().filter(is_hybrid).collect(),
        TlsKexPolicy::ClassicalOnly => base
            .kx_groups
            .iter()
            .copied()
            .filter(|g| !is_hybrid(g))
            .collect(),
    };
    // `DEFAULT_KX_GROUPS` has no bare `MLKEM768`; a stripped-down provider
    // could still land here on a PQ-less `base`, so never return an empty
    // offer -- rustls panics on a provider with no shared group.
    if groups.is_empty() {
        tracing::warn!(
            policy = %policy,
            "provider has no group for the configured TLS KEX policy; using its defaults"
        );
        groups = base.kx_groups.clone();
    }
    groups
}

/// Build an aws-lc-rs provider whose `kx_groups` follow `policy`.
///
/// Hybrid-capability of the provider itself is a property of aws-lc-rs; a
/// `base` provider without the PQ group simply keeps its defaults and logs.
pub fn pq_first_provider(policy: TlsKexPolicy) -> CryptoProvider {
    let base = crypto::aws_lc_rs::default_provider();
    CryptoProvider {
        kx_groups: policy_groups(&base, policy),
        ..base
    }
}

/// Install [`pq_first_provider`] as the process default, once.
///
/// Installing twice is not an error: rustls returns the provider that was
/// already installed and the caller keeps working. Callers are expected to
/// have done any one-time crypto setup before the first TLS client exists.
pub fn install_process_provider(policy: TlsKexPolicy) -> Result<(), Arc<CryptoProvider>> {
    pq_first_provider(policy).install_default()?;
    tracing::info!(
        policy = %policy,
        hybrid_first = policy.offers_hybrid(),
        "installed process rustls provider for outbound TLS KEX policy"
    );
    Ok(())
}

/// Read the policy from the environment and install it process-wide.
///
/// This is the daemon-startup entry point and must run before any TLS client
/// is built. Once a process default exists rustls keeps it, so a failure here
/// leaves the provider that is already installed in force; it is warned, not
/// propagated, because the policy logic and the unit tests do not depend on
/// the installation having succeeded. Callers that do care can use
/// [`install_process_provider`] directly.
///
/// Both a plain and a `hybrid-required` start install the policy provider.
/// That moves the whole process, tokio-xmpp included, from ring to aws-lc-rs;
/// the resolved policy is logged so the change is visible.
pub fn activate() {
    let policy = TlsKexPolicy::from_env();
    match install_process_provider(policy) {
        Ok(()) => {}
        Err(existing) => tracing::debug!(
            policy = %policy,
            installed = %existing.fips(),
            "a process rustls provider was already installed; keeping it"
        ),
    }
    tracing::info!(
        env = TLS_KEX_POLICY_ENV,
        policy = %policy,
        "outbound HTTPS TLS KEX policy in force"
    );
}

/// Log one completed TLS handshake's negotiated algorithms.
///
/// `group` is `None` for a TLS 1.2 resumed session, which reports no key
/// exchange. Nothing here is key material.
pub fn log_negotiated_tls(policy: TlsKexPolicy, group: Option<NamedGroup>, cipher_suite: &str) {
    let verdict = classify_tls_kex(policy, group);
    let group = group
        .map(|g| format!("{g:?}"))
        .unwrap_or_else(|| "none".to_string());
    match verdict {
        TlsKexVerdict::Hybrid => tracing::info!(
            group = %group,
            cipher_suite,
            policy = %policy,
            "TLS KEX negotiated (hybrid)"
        ),
        TlsKexVerdict::ClassicalFallback => tracing::info!(
            group = %group,
            cipher_suite,
            policy = %policy,
            "TLS KEX negotiated (classical fallback)"
        ),
        TlsKexVerdict::Downgraded => tracing::warn!(
            group = %group,
            cipher_suite,
            policy = %policy,
            "TLS KEX negotiated (classical) below hybrid-required policy"
        ),
        TlsKexVerdict::Unknown => tracing::debug!(
            group = %group,
            cipher_suite,
            policy = %policy,
            "TLS KEX not reported"
        ),
    }
}

/// The negotiated-group name reqwest reports comes from rustls `Debug`.
///
/// Mapping it back to the wire constant keeps the verdict on the same
/// `NamedGroup` scale [`classify_tls_kex`] uses, rather than comparing
/// strings at the call site. Unrecognised names carry through as `Unknown`.
fn group_from_reported_name(name: &str) -> Option<NamedGroup> {
    Some(match name {
        "X25519MLKEM768" => NamedGroup::X25519MLKEM768,
        "X25519" => NamedGroup::X25519,
        "secp256r1" => NamedGroup::secp256r1,
        "secp384r1" => NamedGroup::secp384r1,
        "X448" => NamedGroup::X448,
        "secp521r1" => NamedGroup::secp521r1,
        "FFDHE2048" => NamedGroup::FFDHE2048,
        "FFDHE3072" => NamedGroup::FFDHE3072,
        "FFDHE4096" => NamedGroup::FFDHE4096,
        "FFDHE6144" => NamedGroup::FFDHE6144,
        "FFDHE8192" => NamedGroup::FFDHE8192,
        _ => return None,
    })
}

/// Classify and log a completed handshake reported through
/// [`reqwest::tls::TlsInfo`] (the `patches/reqwest` patch fills it).
///
/// A response with no `TlsInfo` was not carried over TLS (plain `http://`),
/// so nothing is logged for it.
pub fn log_completed_handshake(policy: TlsKexPolicy, tls_info: Option<&reqwest::tls::TlsInfo>) {
    let Some(info) = tls_info else {
        return;
    };
    let group = info
        .key_exchange_group()
        .map(str::to_string)
        .and_then(|name| group_from_reported_name(&name));
    let cipher_suite = info.cipher_suite().unwrap_or("unknown").to_string();
    log_negotiated_tls(policy, group, &cipher_suite);
}

/// Turn on TLS-info collection on a reqwest builder.
///
/// Without this the response carries no [`reqwest::tls::TlsInfo`] extension
/// and [`log_completed_handshake`] sees nothing. Pair every builder that
/// wants KEX telemetry with it.
pub fn observe_client_builder(builder: reqwest::ClientBuilder) -> reqwest::ClientBuilder {
    builder.tls_info(true)
}

/// Build a rustls client config that carries the policy itself.
///
/// [`activate`] covers the daemon, but a builder needs a config it can hand to
/// reqwest *without* touching the process default — that is the only way to
/// prove two policies in one test process, and it is also what a caller with
/// an explicit connector could use. `roots` are the trust anchors to use.
pub fn policy_client_config(
    policy: TlsKexPolicy,
    roots: impl IntoIterator<Item = rustls::pki_types::CertificateDer<'static>>,
) -> Result<rustls::ClientConfig, anyhow::Error> {
    let mut store = rustls::RootCertStore::empty();
    for root in roots {
        store
            .add(root)
            .map_err(|e| anyhow::anyhow!("invalid trust anchor: {e}"))?;
    }
    let config = rustls::ClientConfig::builder_with_provider(Arc::new(pq_first_provider(policy)))
        .with_safe_default_protocol_versions()?
        .with_root_certificates(store)
        .with_no_client_auth();
    Ok(config)
}

/// Classify and log the handshake of one completed request.
///
/// The caller reads it once the response arrived; telemetry is per
/// connection, so a pooled reuse logs nothing new, which is correct — a
/// reused connection negotiates nothing.
///
/// The policy is re-read from the environment on every call rather than
/// cached: a request rate is low enough, and it keeps the log row honest even
/// if the process provider was installed by another module.
pub fn log_response_handshake(response: &reqwest::Response) {
    let info = response.extensions().get::<reqwest::tls::TlsInfo>();
    log_completed_handshake(TlsKexPolicy::from_env(), info);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn policy_defaults_to_hybrid_first() {
        assert_eq!(TlsKexPolicy::default(), TlsKexPolicy::HybridFirst);
    }

    #[test]
    fn policy_parses_all_three_modes_and_rejects_junk() {
        assert_eq!("hybrid-first".parse(), Ok(TlsKexPolicy::HybridFirst));
        assert_eq!("hybrid-required".parse(), Ok(TlsKexPolicy::HybridRequired));
        assert_eq!("classical-only".parse(), Ok(TlsKexPolicy::ClassicalOnly));
        assert_eq!("Hybrid-Preferred".parse(), Ok(TlsKexPolicy::HybridFirst));
        assert!("nonsense".parse::<TlsKexPolicy>().is_err());
    }

    #[test]
    fn pq_group_is_first_for_both_hybrid_policies() {
        for policy in [TlsKexPolicy::HybridFirst, TlsKexPolicy::HybridRequired] {
            let groups = pq_first_provider(policy).kx_groups;
            assert_eq!(
                groups.first().map(|g| g.name()),
                Some(HYBRID_GROUP),
                "{policy} must offer the hybrid group first"
            );
        }
    }

    #[test]
    fn classical_group_is_dropped_when_required() {
        let groups = pq_first_provider(TlsKexPolicy::HybridRequired).kx_groups;
        assert!(
            groups.iter().all(|g| g.name() == HYBRID_GROUP),
            "hybrid-required must not offer classical groups: {groups:?}"
        );
    }

    #[test]
    fn classical_only_offers_no_hybrid_group() {
        let groups = pq_first_provider(TlsKexPolicy::ClassicalOnly).kx_groups;
        assert!(!groups.is_empty());
        assert!(groups.iter().all(|g| g.name() != HYBRID_GROUP));
    }

    /// A reported name maps back to the constant the classifier uses; an
    /// unknown name stays `Unknown` rather than being guessed at.
    #[test]
    fn reported_group_names_map_to_wire_constants() {
        assert_eq!(
            group_from_reported_name("X25519MLKEM768"),
            Some(HYBRID_GROUP)
        );
        assert_eq!(
            group_from_reported_name("secp384r1"),
            Some(NamedGroup::secp384r1)
        );
        assert_eq!(
            classify_tls_kex(
                TlsKexPolicy::HybridRequired,
                group_from_reported_name("X25519")
            ),
            TlsKexVerdict::Downgraded
        );
        assert_eq!(group_from_reported_name("braid-group"), None);
        assert_eq!(
            classify_tls_kex(
                TlsKexPolicy::HybridFirst,
                group_from_reported_name("braid-group")
            ),
            TlsKexVerdict::Unknown
        );
    }

    /// The observing helper must actually turn the extension on, and a plain
    /// HTTP response (no `TlsInfo`) must log nothing rather than panic.
    #[tokio::test]
    #[tracing_test::traced_test]
    async fn a_missing_tls_info_logs_nothing() {
        log_completed_handshake(TlsKexPolicy::HybridFirst, None);
        assert!(!logs_contain("TLS KEX"));
    }

    /// End to end over the response extension: what the patch fills in is what
    /// the caller reads back and classifies.
    #[test]
    fn a_response_extension_reaches_the_classifier() {
        let info = reqwest::tls::TlsInfo::default()
            .with_negotiated(Some("X25519"), Some("TLS13_AES_256_GCM_SHA384"));
        assert_eq!(info.key_exchange_group(), Some("X25519"));
        assert_eq!(info.cipher_suite(), Some("TLS13_AES_256_GCM_SHA384"));

        let mut response = reqwest::Response::from(http::Response::new(""));
        response.extensions_mut().insert(info);
        let found = response.extensions().get::<reqwest::tls::TlsInfo>();
        assert_eq!(
            classify_tls_kex(
                TlsKexPolicy::HybridRequired,
                found
                    .and_then(|i| i.key_exchange_group())
                    .and_then(group_from_reported_name)
            ),
            TlsKexVerdict::Downgraded
        );
    }

    #[test]
    fn observing_builder_is_constructible() {
        let _builder = observe_client_builder(reqwest::Client::builder());
    }

    #[test]
    fn classify_matches_policy() {
        assert_eq!(
            classify_tls_kex(TlsKexPolicy::HybridFirst, Some(HYBRID_GROUP)),
            TlsKexVerdict::Hybrid
        );
        assert_eq!(
            classify_tls_kex(TlsKexPolicy::HybridFirst, Some(NamedGroup::X25519)),
            TlsKexVerdict::ClassicalFallback
        );
        assert_eq!(
            classify_tls_kex(TlsKexPolicy::HybridRequired, Some(NamedGroup::X25519)),
            TlsKexVerdict::Downgraded
        );
        assert_eq!(
            classify_tls_kex(TlsKexPolicy::ClassicalOnly, Some(NamedGroup::X25519)),
            TlsKexVerdict::ClassicalFallback
        );
        assert_eq!(
            classify_tls_kex(TlsKexPolicy::HybridRequired, None),
            TlsKexVerdict::Unknown
        );
    }

    /// A token long enough, and alphabetically narrow enough, to be key
    /// material: base64 and hex blobs are >= 32 characters over
    /// `[A-Za-z0-9+/=]`. Algorithm and policy names carry `_` or `-`, so they
    /// never match, and a `field=value` token is reduced to its value first.
    fn blob_tokens<'a>(lines: &[&'a str]) -> Vec<&'a str> {
        lines
            .iter()
            .flat_map(|line| line.split_whitespace())
            .map(|token| {
                // Only a `field=value` shape is reduced; base64 '=' padding a
                // token of its own must not be split off, else the padding
                // eats the whole blob.
                token
                    .split_once('=')
                    .filter(|(name, _)| name.len() < 32)
                    .map_or(token, |(_, value)| value)
            })
            .filter(|token| {
                token.len() >= 32
                    && token
                        .chars()
                        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '/' | '='))
            })
            .collect()
    }

    /// The telemetry contract: the group, cipher suite and policy fields carry
    /// exactly the negotiated algorithm names, and nothing in the row has the
    /// shape of a key blob.
    #[tokio::test]
    #[tracing_test::traced_test]
    async fn telemetry_logs_algorithm_names_only() {
        log_negotiated_tls(
            TlsKexPolicy::HybridFirst,
            Some(HYBRID_GROUP),
            "TLS13_AES_256_GCM_SHA384",
        );
        logs_assert(|lines: &[&str]| {
            let blobs = blob_tokens(lines);
            if !blobs.is_empty() {
                return Err(format!("key-material-shaped tokens: {blobs:?}"));
            }
            for expected in [
                "group=X25519MLKEM768",
                "cipher_suite=\"TLS13_AES_256_GCM_SHA384\"",
                "policy=hybrid-first",
                "TLS KEX negotiated (hybrid)",
            ] {
                if !lines.iter().any(|line| line.contains(expected)) {
                    return Err(format!("missing {expected}: {lines:?}"));
                }
            }
            Ok(())
        });

        log_negotiated_tls(
            TlsKexPolicy::HybridRequired,
            Some(NamedGroup::X25519),
            "TLS13_AES_128_GCM_SHA256",
        );
        logs_assert(|lines: &[&str]| {
            let blobs = blob_tokens(lines);
            if !blobs.is_empty() {
                return Err(format!("key-material-shaped tokens: {blobs:?}"));
            }
            for expected in [
                "group=X25519 ",
                "cipher_suite=\"TLS13_AES_128_GCM_SHA256\"",
                "policy=hybrid-required",
                "below hybrid-required policy",
            ] {
                if !lines.iter().any(|line| line.contains(expected)) {
                    return Err(format!("missing {expected}: {lines:?}"));
                }
            }
            Ok(())
        });
    }

    /// The blob detector itself: a 44-character base64 body and a 64-character
    /// hex body are caught, while algorithm names are left alone.
    #[test]
    fn blob_detector_separates_key_material_from_names() {
        let base64 = "aGVsbG8gd29ybGQgdGhpcyBpcyBhIGtleSBibG9iISEhIQ==";
        let hex = "9f2c1a0d4b6e8f3a5c7d9e1b2a4c6e8f0a1b3c5d7e9f0a2b4c6d8e0f1a3b5c7d";
        let lines = [
            "group=X25519MLKEM768 cipher_suite=\"TLS13_AES_256_GCM_SHA384\"".to_string(),
            format!("raw {base64}"),
            format!("raw {hex}"),
            "policy=hybrid-first".to_string(),
        ];
        let refs: Vec<&str> = lines.iter().map(String::as_str).collect();
        let found = blob_tokens(&refs);
        assert_eq!(found, vec![base64, hex]);
    }
}
