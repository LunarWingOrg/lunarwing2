//! PostgreSQL TLS key-exchange policy (WI#1053).
//!
//! The previous `db::tls` connector pinned `rustls::crypto::ring`, which has
//! no post-quantum key exchange. This module builds the connector's provider
//! from [`rustls::crypto::aws_lc_rs::default_provider`] and decides which
//! groups that provider may offer, so a rustls upgrade cannot silently reorder
//! the wire offer.
//!
//! `LUNARWING_DB_TLS_KEX_POLICY` selects one of three policies:
//!
//! - `hybrid-first` (default): `X25519MLKEM768` first, classical groups after.
//! - `hybrid-required`: only [`Self::HybridRequired`] groups. A server without
//!   hybrid support fails the handshake instead of silently downgrading.
//! - `classical-only`: no hybrid group is offered (migration escape hatch).
//!
//! rustls 0.23.48 documents its `prefer-post-quantum` feature as obsolete: the
//! aws-lc-rs default group list already leads with `X25519MLKEM768`. Enabling
//! that feature flag cannot express `hybrid-required` or `classical-only`, so
//! the provider's `kx_groups` list is set explicitly here instead. The
//! `hybrid-first` list pads itself out of the rustls `DEFAULT_KX_GROUPS`
//! constant — not a typed-in copy — and a unit test pins the first entry to the
//! constant's hybrid group, so a future upstream reorder cannot go unnoticed.
//!
//! Strong-typing note: [`rustls::msgs::enums::NamedGroup::as_str`] is crate
//! private. [`DbTlsKexPolicy::group_name`] therefore formats the `NamedGroup`
//! `Debug` (the enum's discriminant name) for the negotiated-group log line.

use std::fmt;
use std::str::FromStr;
use std::sync::Arc;
use std::sync::Mutex;

use rustls::crypto::aws_lc_rs::DEFAULT_KX_GROUPS as RUSTLS_DEFAULT_KX_GROUPS;
use rustls::crypto::aws_lc_rs::kx_group;
use rustls::crypto::{CryptoProvider, SupportedKxGroup};

/// Environment variable naming the PostgreSQL TLS KEX policy.
pub const DB_TLS_KEX_POLICY_ENV: &str = "LUNARWING_DB_TLS_KEX_POLICY";

/// Debug names of the two hybrid groups the policy knows about.
pub fn hybrid_group_names() -> [String; 2] {
    [
        DbTlsKexPolicy::group_name(kx_group::X25519MLKEM768.name()),
        DbTlsKexPolicy::group_name(kx_group::SECP256R1MLKEM768.name()),
    ]
}

/// How the PostgreSQL TLS client weighs hybrid KEX against classical KEX.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum DbTlsKexPolicy {
    /// Offer hybrid first, classical groups as documented fallback.
    #[default]
    HybridFirst,
    /// Offer hybrid groups only; no classical offer is possible.
    HybridRequired,
    /// Offer classical groups only (migration escape hatch).
    ClassicalOnly,
}

impl DbTlsKexPolicy {
    /// Load from `LUNARWING_DB_TLS_KEX_POLICY`.
    ///
    /// Unset, empty, or unparseable means [`Self::HybridFirst`]; an
    /// unparseable value is warned but never aborts startup — same contract as
    /// `LUNARWING_SSH_KEX_POLICY` (WI#1052).
    pub fn from_env() -> Self {
        match std::env::var(DB_TLS_KEX_POLICY_ENV) {
            Ok(raw) if !raw.is_empty() => match raw.parse() {
                Ok(policy) => policy,
                Err(()) => {
                    tracing::warn!(
                        env = DB_TLS_KEX_POLICY_ENV,
                        value = %raw,
                        "unknown PostgreSQL TLS KEX policy; using hybrid-first"
                    );
                    Self::HybridFirst
                }
            },
            _ => Self::HybridFirst,
        }
    }

    /// Canonical name, as accepted by [`FromStr`].
    pub fn as_str(self) -> &'static str {
        match self {
            Self::HybridFirst => "hybrid-first",
            Self::HybridRequired => "hybrid-required",
            Self::ClassicalOnly => "classical-only",
        }
    }

    /// Whether this policy accepts a classical-only session.
    pub fn accepts_classical(self) -> bool {
        !matches!(self, Self::HybridRequired)
    }

    /// Whether `group` is a post-quantum hybrid group.
    ///
    /// Matching by `NamedGroup` constant (not a string literal) so a rustls
    /// rename is a compile error, not a silent telemetry gap.
    pub fn is_hybrid_group(group: rustls::NamedGroup) -> bool {
        matches!(
            group,
            rustls::NamedGroup::X25519MLKEM768 | rustls::NamedGroup::secp256r1MLKEM768
        )
    }

    /// Human-readable name of a negotiated group.
    pub fn group_name(group: rustls::NamedGroup) -> String {
        format!("{group:?}")
    }

    /// Build the aws-lc-rs provider this policy should use.
    ///
    /// Starts from the aws-lc-rs default provider, so cipher suites,
    /// signature verification, secure random and key provider stay exactly
    /// upstream's choice; only the KEX group list is replaced.
    pub fn provider(self) -> Arc<CryptoProvider> {
        let mut provider = rustls::crypto::aws_lc_rs::default_provider();
        provider.kx_groups = self.kx_groups();
        Arc::new(provider)
    }

    /// Groups to offer, in wire preference order.
    fn kx_groups(self) -> Vec<&'static dyn SupportedKxGroup> {
        let mut groups: Vec<&'static dyn SupportedKxGroup> = RUSTLS_DEFAULT_KX_GROUPS
            .iter()
            .copied()
            .filter(|group| self.offers(Self::is_hybrid_group(group.name())))
            .collect();
        if matches!(self, Self::HybridRequired) {
            // Hybrid-only policy is strict about both hybrid variants;
            // DEFAULT_KX_GROUPS only advertises X25519MLKEM768, so offer
            // the secp256r1 hybrid explicitly as well.
            groups.push(kx_group::SECP256R1MLKEM768);
        }
        groups
    }

    /// Does this policy offer groups of the given kind?
    fn offers(self, hybrid: bool) -> bool {
        match self {
            Self::HybridFirst => true,
            Self::HybridRequired => hybrid,
            Self::ClassicalOnly => !hybrid,
        }
    }

    /// Log the group negotiated after a successful handshake.
    ///
    /// Algorithm names only — never key material, cipher bytes, or handshake
    /// secrets. Called from the connector on each new TLS stream; the verbatim
    /// group name lets the WI#1051 inventory diff classical vs hybrid on wire.
    pub fn log_negotiated(self, group: Option<rustls::NamedGroup>) {
        if let Some(group) = group {
            let name = Self::group_name(group);
            if Self::is_hybrid_group(group) {
                tracing::info!(
                    policy = %self,
                    group = %name,
                    "PostgreSQL TLS negotiated hybrid key exchange"
                );
            } else {
                tracing::info!(
                    policy = %self,
                    group = %name,
                    "PostgreSQL TLS negotiated classical key exchange"
                );
            }
        } else {
            tracing::info!(
                policy = %self,
                "PostgreSQL TLS negotiated no observable key-exchange group"
            );
        }
    }
}

impl fmt::Display for DbTlsKexPolicy {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for DbTlsKexPolicy {
    type Err = ();

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value.trim() {
            "hybrid-first" => Ok(Self::HybridFirst),
            "hybrid-required" => Ok(Self::HybridRequired),
            "classical-only" => Ok(Self::ClassicalOnly),
            _ => Err(()),
        }
    }
}

/// Observed negotiated-KEX fact for one completed handshake. Recorded through
/// a process-wide sink so the pool's object type does not need a probe handle.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TlsHandshakeObservation {
    /// Policy that was in force.
    pub policy: DbTlsKexPolicy,
    /// Negotiated group name, or `None` when the stack gave no observation.
    pub group: Option<String>,
}

type ObservationSink = Arc<Mutex<Vec<TlsHandshakeObservation>>>;

fn observation_sink() -> &'static ObservationSink {
    // Algorithm names only; bounded per-process by test scope.
    static SINK: std::sync::OnceLock<ObservationSink> = std::sync::OnceLock::new();
    SINK.get_or_init(|| Arc::new(Mutex::new(Vec::new())))
}

/// Record one negotiation (test-facing; the connector calls this for every
/// stream it wraps, same as `log_negotiated`).
pub fn record_negotiated(policy: DbTlsKexPolicy, group: Option<rustls::NamedGroup>) {
    policy.log_negotiated(group);
    if let Ok(mut observations) = observation_sink().lock() {
        observations.push(TlsHandshakeObservation {
            policy,
            group: group.map(DbTlsKexPolicy::group_name),
        });
    }
}

/// Drop all recorded observations. Test-only; live code should not call this.
#[cfg(any(test, feature = "integration"))]
pub fn clear_observations() {
    if let Ok(mut observations) = observation_sink().lock() {
        observations.clear();
    }
}

/// Take the recorded observations. Test-only.
#[cfg(any(test, feature = "integration"))]
pub fn observations() -> Vec<TlsHandshakeObservation> {
    observation_sink()
        .lock()
        .map(|observations| observations.clone())
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_is_hybrid_first() {
        assert_eq!(DbTlsKexPolicy::default(), DbTlsKexPolicy::HybridFirst);
    }

    #[test]
    fn parses_documented_names_only() {
        assert_eq!(
            "hybrid-first".parse::<DbTlsKexPolicy>(),
            Ok(DbTlsKexPolicy::HybridFirst)
        );
        assert_eq!(
            " hybrid-required ".parse::<DbTlsKexPolicy>(),
            Ok(DbTlsKexPolicy::HybridRequired)
        );
        assert_eq!(
            "classical-only".parse::<DbTlsKexPolicy>(),
            Ok(DbTlsKexPolicy::ClassicalOnly)
        );
        assert!("nonsense".parse::<DbTlsKexPolicy>().is_err());
        assert!("hybrid-required-extra".parse::<DbTlsKexPolicy>().is_err());
    }

    #[test]
    fn display_round_trips_to_parse() {
        for policy in [
            DbTlsKexPolicy::HybridFirst,
            DbTlsKexPolicy::HybridRequired,
            DbTlsKexPolicy::ClassicalOnly,
        ] {
            assert_eq!(policy.to_string().parse::<DbTlsKexPolicy>(), Ok(policy));
        }
    }

    #[test]
    fn hybrid_first_leads_with_upstream_hybrid_group() {
        let groups = DbTlsKexPolicy::HybridFirst.kx_groups();
        assert_eq!(groups.len(), RUSTLS_DEFAULT_KX_GROUPS.len());
        // Pinned against the constant, not a typed-in literal: rustls could
        // reorder DEFAULT_KX_GROUPS and the policy would move — this assertion
        // fails the moment that reorder drops hybrid from the first position.
        assert_eq!(groups[0].name(), RUSTLS_DEFAULT_KX_GROUPS[0].name());
        assert!(DbTlsKexPolicy::is_hybrid_group(groups[0].name()));
        assert_eq!(groups[0].name(), rustls::NamedGroup::X25519MLKEM768);
    }

    #[test]
    fn hybrid_first_offers_classical_fallbacks() {
        let groups = DbTlsKexPolicy::HybridFirst.kx_groups();
        assert!(
            groups
                .iter()
                .any(|g| g.name() == rustls::NamedGroup::X25519)
        );
        assert!(
            groups
                .iter()
                .any(|g| g.name() == rustls::NamedGroup::secp256r1)
        );
    }

    #[test]
    fn hybrid_required_offers_only_hybrid() {
        let groups = DbTlsKexPolicy::HybridRequired.kx_groups();
        assert!(!groups.is_empty());
        for group in &groups {
            assert!(DbTlsKexPolicy::is_hybrid_group(group.name()));
        }
        assert!(
            groups
                .iter()
                .any(|g| g.name() == rustls::NamedGroup::X25519MLKEM768)
        );
        assert!(
            groups
                .iter()
                .any(|g| g.name() == rustls::NamedGroup::secp256r1MLKEM768)
        );
        assert!(
            !groups
                .iter()
                .any(|g| g.name() == rustls::NamedGroup::X25519)
        );
    }

    #[test]
    fn classical_only_never_offers_hybrid() {
        let groups = DbTlsKexPolicy::ClassicalOnly.kx_groups();
        for group in &groups {
            assert!(!DbTlsKexPolicy::is_hybrid_group(group.name()));
        }
        assert!(
            groups
                .iter()
                .any(|g| g.name() == rustls::NamedGroup::X25519)
        );
        assert_eq!(
            groups.first().map(|g| g.name()).map(|g| format!("{g:?}")),
            Some("secp384r1".to_string())
        );
    }

    #[test]
    fn provider_carries_only_policy_groups() {
        for policy in [
            DbTlsKexPolicy::HybridFirst,
            DbTlsKexPolicy::HybridRequired,
            DbTlsKexPolicy::ClassicalOnly,
        ] {
            let provider = policy.provider();
            let from_kx_groups = policy.kx_groups();
            assert_eq!(provider.kx_groups.len(), from_kx_groups.len());
            for (a, b) in provider.kx_groups.iter().zip(from_kx_groups.iter()) {
                assert_eq!(a.name(), b.name());
            }
        }
    }

    #[test]
    fn hybrid_required_never_accepts_classical() {
        assert!(DbTlsKexPolicy::HybridFirst.accepts_classical());
        assert!(DbTlsKexPolicy::ClassicalOnly.accepts_classical());
        assert!(!DbTlsKexPolicy::HybridRequired.accepts_classical());
    }

    #[test]
    fn hybrid_group_names_come_from_provider_constants() {
        let names = hybrid_group_names();
        // Debug format is the enum discriminant string (rustls enum_builder).
        assert_eq!(names[0], "X25519MLKEM768");
        assert_eq!(names[1], "secp256r1MLKEM768");
        assert_eq!(
            DbTlsKexPolicy::group_name(rustls::NamedGroup::X25519),
            "X25519"
        );
    }

    #[test]
    fn observations_record_policy_and_group_name_only() {
        clear_observations();
        record_negotiated(
            DbTlsKexPolicy::HybridFirst,
            Some(rustls::NamedGroup::X25519MLKEM768),
        );
        record_negotiated(
            DbTlsKexPolicy::ClassicalOnly,
            Some(rustls::NamedGroup::X25519),
        );
        let observations = observations();
        assert_eq!(observations.len(), 2);
        assert_eq!(observations[0].policy, DbTlsKexPolicy::HybridFirst);
        assert_eq!(observations[0].group.as_deref(), Some("X25519MLKEM768"));
        assert_eq!(observations[1].group.as_deref(), Some("X25519"));
        for observation in observations {
            let recorded = format!("{observation:?}");
            // Algorithm names only — no shared-secret bytes anywhere.
            assert!(!recorded.contains("secret"));
            assert!(!recorded.to_lowercase().contains("pre_master"));
        }
        clear_observations();
    }
}
