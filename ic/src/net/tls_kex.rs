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
//! installing it once ([`install_process_provider`]).
//!
//! ## Wiring
//!
//! [`activate`] is called once from `main` before any client exists. It reads
//! [`TLS_KEX_POLICY_ENV`], installs the provider process-wide, and returns a
//! [`TlsKexStartup`] report, so a set-but-inert value is impossible. `main`
//! logs that report *after* the tracing subscriber exists: at `activate` time
//! there is no subscriber yet, and anything logged there would be dropped
//! (WI#1092). The resolved policy is cached once ([`active_policy`]) so
//! per-response telemetry never re-reads the environment and a typo is
//! reported once at startup rather than on every outbound response.
//!
//! ## Provider conflicts (WI#1090)
//!
//! The install is one-shot: a provider installed earlier in the process wins.
//! The WI#1090 assessment found nothing in the shipped daemon that does that:
//! the only first-party `install_default` call is in [`activate`], `main` runs
//! no TLS code before it, and no dependency installs a provider at load time.
//! With both `ring` and `aws_lc_rs` enabled, rustls also refuses to infer a
//! default from crate features (it panics instead of installing), so a missed
//! ordering cannot silently lock in another provider.
//!
//! If a different offer *is* already installed, the outcome is deliberate:
//!
//! - the variable is set to a recognised policy and the installed offer
//!   differs: a **startup error**. The operator asked for a policy that cannot
//!   take effect, and running with it inert is exactly what this control
//!   exists to prevent. The error names the variable and how to recover,
//!   because a daemon that refuses to start must explain itself.
//! - the variable is unset, empty, or unparseable: the same conflict **warns**
//!   and startup continues. Nothing valid was configured, so there is no
//!   set-but-inert value, and the log says the default is not in force instead
//!   of claiming it is.
//!
//! A repeat activation with the same KEX offer is harmless and counts as the
//! policy being in force.
//!
//! The process switch moves tokio-xmpp off ring too (inventory row 5); that is
//! deliberate — row 5 has no per-connection provider override, and ring has no
//! PQ groups, so leaving it behind would keep a classical lane. `russh` is
//! unaffected (it uses ring directly). PostgreSQL TLS keeps its own
//! `LUNARWING_DB_TLS_KEX_POLICY` / #1053 and is not touched here.
//!
//! Telemetry is per client, not per process: [`observed_client_builder`] turns
//! on reqwest's TLS-info extension and [`send_observed`] classifies and logs
//! the negotiated group and cipher suite from the response. Daemon-owned
//! reqwest clients use [`observed_client_builder`] or [`observed_client`];
//! rig's reqwest response boundary forwards its TLS-info to the same logger
//! before converting to lazy bodies. A pooled connection reuse logs nothing
//! new, which is correct because a reuse negotiates nothing.

use std::str::FromStr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};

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
    /// Unset or empty means the default; an unparseable value also falls back
    /// to the default. This resolver is silent on purpose: it runs on
    /// per-response telemetry paths, and a warning here would repeat for the
    /// life of the process. A typo is reported once at startup by
    /// [`log_startup`] from the report [`activate`] returns (WI#1092).
    pub fn from_env() -> Self {
        let raw = std::env::var(TLS_KEX_POLICY_ENV).ok();
        parsed_policy(raw.as_deref()).unwrap_or_default()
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
/// already installed and the caller keeps working. This is the raw installer;
/// it does not reconcile a preinstalled provider against `policy`. The daemon
/// startup path is [`activate`], which owns that decision (WI#1090).
pub fn install_process_provider(policy: TlsKexPolicy) -> Result<(), Arc<CryptoProvider>> {
    pq_first_provider(policy).install_default()?;
    tracing::info!(
        policy = %policy,
        hybrid_first = policy.offers_hybrid(),
        "installed process rustls provider for outbound TLS KEX policy"
    );
    Ok(())
}

/// How a provider already installed process-wide relates to the desired one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ProviderConflict {
    /// Same KEX groups in the same order: the policy is in force.
    SameOffer,
    /// A different offer, and the operator configured a policy.
    ConfiguredPolicy,
    /// A different offer, and no policy was configured.
    DefaultPolicy,
}

/// Classify an installed provider against the one the policy would install.
///
/// Only the KEX offer is compared, because that is the policy's whole surface:
/// cipher suites and signature algorithms are not policy inputs, so a provider
/// that offers the same group names in the same order satisfies the policy.
fn provider_conflict(
    installed: &CryptoProvider,
    desired: &CryptoProvider,
    policy_configured: bool,
) -> ProviderConflict {
    let same_offer = installed
        .kx_groups
        .iter()
        .map(|g| g.name())
        .eq(desired.kx_groups.iter().map(|g| g.name()));
    match (same_offer, policy_configured) {
        (true, _) => ProviderConflict::SameOffer,
        (false, true) => ProviderConflict::ConfiguredPolicy,
        (false, false) => ProviderConflict::DefaultPolicy,
    }
}

/// Parse `raw` as a policy, treating unset and empty as no value.
fn parsed_policy(raw: Option<&str>) -> Option<TlsKexPolicy> {
    raw.filter(|value| !value.is_empty())
        .and_then(|value| value.parse().ok())
}

/// Whether `raw` is an explicitly configured, recognised policy.
///
/// Empty and unparseable values are not configured: [`TlsKexStartup::resolve`]
/// reports an unparseable value as a typo and falls back to the default, so
/// such a value must not make an unrelated provider conflict fatal (#1073
/// box 3).
fn policy_is_configured(raw: Option<&str>) -> bool {
    parsed_policy(raw).is_some()
}

/// What startup resolved for the outbound TLS KEX policy.
///
/// [`activate`] runs before the process has a tracing subscriber, so anything
/// it logged would be dropped. Instead it returns this report and the caller
/// emits it with [`log_startup`] once a subscriber exists (WI#1092).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TlsKexStartup {
    /// The policy in force (or the default when no policy was configured).
    pub policy: TlsKexPolicy,
    /// The raw value when it was set but unparseable, i.e. a typo.
    pub unrecognised: Option<String>,
    /// Whether the operator configured a recognised policy.
    pub configured: bool,
    /// A preinstalled provider offer differs from the policy's offer and
    /// startup tolerated it because no policy was configured, so the default
    /// policy is *not* in force.
    pub default_not_in_force: bool,
}

impl TlsKexStartup {
    /// Resolve the startup report from a raw environment value.
    ///
    /// Pure: no process state and no logging, so the typo can be reported
    /// exactly once by [`log_startup`] and never per response.
    pub fn resolve(raw: Option<&str>) -> Self {
        let parsed = parsed_policy(raw);
        Self {
            policy: parsed.unwrap_or_default(),
            unrecognised: raw
                .filter(|value| !value.is_empty() && parsed.is_none())
                .map(str::to_owned),
            configured: policy_is_configured(raw),
            default_not_in_force: false,
        }
    }
}

/// The policy resolved at startup.
///
/// Per-response telemetry uses this instead of re-reading the environment: the
/// value cannot change after startup without a restart, and re-reading it
/// would repeat the startup typo warning on every outbound response. When
/// [`activate`] has not run (tests, embedders), this falls back to a silent
/// environment parse.
pub fn active_policy() -> TlsKexPolicy {
    *ACTIVE_POLICY.get_or_init(TlsKexPolicy::from_env)
}

static ACTIVE_POLICY: OnceLock<TlsKexPolicy> = OnceLock::new();

/// The startup report retained by [`activate`] for later emission.
static STARTUP_REPORT: OnceLock<TlsKexStartup> = OnceLock::new();

/// Set once [`log_recorded_startup`] has emitted the report, so a second
/// subscriber install (daemon after CLI, or a re-init) cannot duplicate it.
static STARTUP_REPORT_LOGGED: AtomicBool = AtomicBool::new(false);

/// The tolerated outcome of a provider that was already installed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ProviderOutcome {
    /// The desired offer is in force.
    InForce,
    /// A different offer stays installed; no policy was configured, so this
    /// is a warning at startup rather than an error.
    DefaultNotInForce,
}

/// Reconcile a preinstalled provider against the desired offer.
///
/// A recognised, configured policy that cannot be satisfied is an error: the
/// operator asked for a policy that would be inert. With no policy configured
/// the same conflict is tolerated and reported, because there is no configured
/// value to be inert (WI#1090).
fn reconcile_provider(
    installed: &CryptoProvider,
    desired: &CryptoProvider,
    policy: TlsKexPolicy,
    configured: bool,
) -> anyhow::Result<ProviderOutcome> {
    match provider_conflict(installed, desired, configured) {
        ProviderConflict::SameOffer => Ok(ProviderOutcome::InForce),
        ProviderConflict::DefaultPolicy => Ok(ProviderOutcome::DefaultNotInForce),
        ProviderConflict::ConfiguredPolicy => Err(anyhow::anyhow!(
            "{TLS_KEX_POLICY_ENV}={policy} cannot take effect: another rustls crypto \
             provider was already installed process-wide, so the requested outbound TLS \
             KEX policy would be inert. Refusing to start with a configured policy that \
             is not in force; unset {TLS_KEX_POLICY_ENV} to start with the provider that \
             is already installed."
        )),
    }
}

/// Read the policy from the environment and install it process-wide.
///
/// The daemon-startup entry point; must run before any TLS client is built.
/// A repeat activation with the same KEX offer is harmless, but a *recognised*
/// policy that a preinstalled provider cannot satisfy is a startup error:
/// silently keeping it would leave a set-but-inert value. With no policy
/// configured (or an unparseable one), the same conflict is tolerated and
/// startup continues.
///
/// Returns a [`TlsKexStartup`] report instead of logging: no tracing
/// subscriber exists yet at this point, so the daemon entry point must call
/// [`log_startup`] with it once one is installed (WI#1092).
pub fn activate() -> anyhow::Result<TlsKexStartup> {
    let raw = std::env::var(TLS_KEX_POLICY_ENV).ok();
    let mut startup = TlsKexStartup::resolve(raw.as_deref());
    let policy = startup.policy;
    let provider = pq_first_provider(policy);
    register_environment_rig_tls_observer();
    // First resolution wins: per-response telemetry must see the same policy
    // startup decided on.
    let _ = ACTIVE_POLICY.set(policy);
    if let Err(installed) = provider.clone().install_default() {
        let outcome = reconcile_provider(&installed, &provider, policy, startup.configured)?;
        startup.default_not_in_force = outcome == ProviderOutcome::DefaultNotInForce;
    }
    // Retained for whichever subscriber install happens first: the daemon's,
    // a CLI subcommand's, or the worker's (WI#1092).
    let _ = STARTUP_REPORT.set(startup.clone());
    Ok(startup)
}

/// Emit the startup policy decision.
///
/// Must run after a tracing subscriber is installed; [`activate`] runs before
/// one exists, so its report is logged here instead (WI#1092). A typo and a
/// tolerated provider conflict each warn once, and a configured policy says it
/// is in force so an operator can confirm the policy took effect.
pub fn log_startup(startup: &TlsKexStartup) {
    if let Some(raw) = startup.unrecognised.as_deref() {
        tracing::warn!(
            value = %raw,
            env = TLS_KEX_POLICY_ENV,
            "unrecognised TLS KEX policy, falling back to hybrid-first"
        );
    }
    if startup.default_not_in_force {
        tracing::warn!(
            env = TLS_KEX_POLICY_ENV,
            policy = %startup.policy,
            "outbound HTTPS TLS KEX default policy not in force: another rustls crypto \
             provider was already installed process-wide; set {TLS_KEX_POLICY_ENV} to \
             make a policy conflict a startup error"
        );
        return;
    }
    if startup.configured {
        tracing::info!(
            env = TLS_KEX_POLICY_ENV,
            policy = %startup.policy,
            "outbound HTTPS TLS KEX policy in force"
        );
    } else {
        tracing::info!(
            env = TLS_KEX_POLICY_ENV,
            policy = %startup.policy,
            "outbound HTTPS TLS KEX policy not configured; default in force"
        );
    }
}

/// Emit the startup report [`activate`] retained, exactly once.
///
/// Call this immediately after installing a tracing subscriber. The daemon,
/// CLI subcommands, and worker paths each install their own subscriber, and
/// whichever runs first reports the policy; later calls are no-ops. Without
/// this the daemon's startup decision would be invisible: `activate` runs
/// before any subscriber exists (WI#1092). A process that never ran
/// [`activate`] logs nothing.
pub fn log_recorded_startup() {
    let Some(startup) = STARTUP_REPORT.get() else {
        return;
    };
    log_startup_once(startup, &STARTUP_REPORT_LOGGED);
}

/// [`log_startup`] guarded by a once-flag.
///
/// Separate from [`log_recorded_startup`] so the no-duplicate guarantee is
/// testable against a local flag without touching process state.
fn log_startup_once(startup: &TlsKexStartup, logged: &AtomicBool) {
    if logged.swap(true, Ordering::Relaxed) {
        return;
    }
    log_startup(startup);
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

/// Map a group name reported by reqwest (rustls `Debug`) back to [`NamedGroup`].
///
/// Keeping the verdict on the same scale as [`classify_tls_kex`] avoids string
/// comparison at the call site; an unrecognised name carries through as
/// `Unknown` rather than as a false hybrid.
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
/// [`reqwest::tls::TlsInfo`] (`patches/reqwest` fills it).
///
/// A response without `TlsInfo` was not carried over TLS (`http://`), so
/// nothing is logged. The policy is the startup-resolved one ([`active_policy`]),
/// cached so a typo is reported once at startup rather than per response.
pub fn log_completed_handshake(policy: TlsKexPolicy, tls_info: Option<&reqwest::tls::TlsInfo>) {
    let Some(info) = tls_info else {
        return;
    };
    log_completed_tls_algorithms(policy, info.key_exchange_group(), info.cipher_suite());
}

/// Build a rustls client config that carries the policy itself.
///
/// [`activate`] covers the daemon, but a builder can also be pinned without
/// touching the process default — that is the only way to prove two policies
/// in one test process. `roots` are the trust anchors to use.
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

/// Turn on TLS-info collection on a reqwest builder.
///
/// Without it the response carries no [`reqwest::tls::TlsInfo`] extension and
/// [`log_response_handshake`] sees nothing. Pair every outbound builder with
/// it, then send through [`send_observed`] once the response arrives.
///
/// `grep observed_client_builder` covers configured clients;
/// `observed_client()` is the shorthand for those without customisation.
pub fn observed_client_builder() -> reqwest::ClientBuilder {
    reqwest::Client::builder().tls_info(true)
}

/// A client with TLS-info collection already on.
///
/// Shorthand for constructors that build no other customisation; a fallible
/// build falls back to the plain default client so construction stays
/// infallible at those sites.
pub fn observed_client() -> reqwest::Client {
    observed_client_builder().build().unwrap_or_else(|e| {
        tracing::warn!(error = %e, "could not build the observed TLS client; using the default");
        reqwest::Client::new()
    })
}

/// Send a request and log the handshake behind the response.
///
/// The client must have been built with [`observed_client_builder`], which is
/// what puts [`reqwest::tls::TlsInfo`] on the response. A `http://` response
/// has none and logs nothing. Errors pass through unchanged so call sites keep
/// their own mapping.
pub async fn send_observed(request: reqwest::RequestBuilder) -> reqwest::Result<reqwest::Response> {
    let response = request.send().await?;
    log_response_handshake(&response);
    Ok(response)
}

/// [`send_observed`] under a caller-supplied policy instead of the process
/// environment.
///
/// Production sends use the environment; this exists for a client pinned to a
/// policy of its own (the policy test builds one per case), so its row names
/// the policy actually in force on that connection rather than the ambient one.
pub async fn send_observed_with_policy(
    policy: TlsKexPolicy,
    request: reqwest::RequestBuilder,
) -> reqwest::Result<reqwest::Response> {
    let response = request.send().await?;
    let info = response.extensions().get::<reqwest::tls::TlsInfo>();
    log_completed_handshake(policy, info);
    Ok(response)
}

/// Classify and log the handshake behind a completed request.
///
/// Call once per response on an observed client. A `http://` response has no
/// `TlsInfo` and logs nothing.
fn log_completed_tls_algorithms(
    policy: TlsKexPolicy,
    group: Option<&str>,
    cipher_suite: Option<&str>,
) {
    let group = group.and_then(group_from_reported_name);
    log_negotiated_tls(policy, group, cipher_suite.unwrap_or("unknown"));
}

pub fn log_response_handshake(response: &reqwest::Response) {
    let info = response.extensions().get::<reqwest::tls::TlsInfo>();
    log_completed_handshake(active_policy(), info);
}

#[doc(hidden)]
fn register_environment_rig_tls_observer() {
    rig_core::http_client::set_tls_info_observer(|group, cipher_suite| {
        log_completed_tls_algorithms(active_policy(), group, cipher_suite);
    });
}

/// Register the rig HTTP-boundary observer under an explicit policy.
///
/// Production uses [`activate`]. Tests and embedders with their own provider
/// can use the same observer without mutating the process environment.
#[doc(hidden)]
pub fn observe_rig_tls_with_policy(policy: TlsKexPolicy) {
    rig_core::http_client::set_tls_info_observer(move |group, cipher_suite| {
        log_completed_tls_algorithms(policy, group, cipher_suite);
    });
}

#[doc(hidden)]
pub fn observe_rig_environment_tls() {
    register_environment_rig_tls_observer();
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

    #[test]
    fn only_a_recognised_value_counts_as_a_configured_policy() {
        assert!(policy_is_configured(Some("hybrid-first")));
        assert!(policy_is_configured(Some("hybrid-required")));
        assert!(policy_is_configured(Some("classical-only")));
        assert!(policy_is_configured(Some(" Hybrid-Preferred ")));
        assert!(!policy_is_configured(None));
        assert!(!policy_is_configured(Some("")));
        assert!(!policy_is_configured(Some("nonsense")));
    }

    #[test]
    fn an_identical_kex_offer_counts_as_the_policy_being_in_force() {
        let installed = pq_first_provider(TlsKexPolicy::HybridFirst);
        let desired = pq_first_provider(TlsKexPolicy::HybridFirst);
        for configured in [false, true] {
            assert_eq!(
                provider_conflict(&installed, &desired, configured),
                ProviderConflict::SameOffer,
                "an identical offer must never fail startup (configured={configured})"
            );
        }
    }

    #[test]
    fn a_configured_policy_conflict_is_a_startup_error() {
        let installed = pq_first_provider(TlsKexPolicy::HybridFirst);
        let desired = pq_first_provider(TlsKexPolicy::HybridRequired);
        assert_eq!(
            provider_conflict(&installed, &desired, true),
            ProviderConflict::ConfiguredPolicy
        );
    }

    #[test]
    fn an_unconfigured_policy_conflict_only_warns() {
        let installed = pq_first_provider(TlsKexPolicy::HybridFirst);
        let desired = pq_first_provider(TlsKexPolicy::ClassicalOnly);
        assert_eq!(
            provider_conflict(&installed, &desired, false),
            ProviderConflict::DefaultPolicy
        );
    }

    /// The same groups in a different order are a different offer.
    #[test]
    fn kex_offer_order_matters_to_the_conflict_check() {
        let mut installed = pq_first_provider(TlsKexPolicy::HybridFirst);
        installed.kx_groups.reverse();
        let desired = pq_first_provider(TlsKexPolicy::HybridFirst);
        assert_eq!(
            provider_conflict(&installed, &desired, false),
            ProviderConflict::DefaultPolicy
        );
    }

    #[test]
    fn reported_group_names_map_back_to_named_groups() {
        assert_eq!(
            group_from_reported_name("X25519MLKEM768"),
            Some(HYBRID_GROUP)
        );
        assert_eq!(group_from_reported_name("X25519"), Some(NamedGroup::X25519));
        assert_eq!(
            group_from_reported_name("secp384r1"),
            Some(NamedGroup::secp384r1)
        );
        assert_eq!(group_from_reported_name("not-a-group"), None);
    }

    /// A reported name that maps to nothing must not be mistaken for hybrid.
    #[test]
    fn unrecognised_reported_group_is_unknown_under_every_policy() {
        let group = group_from_reported_name("not-a-group");
        for policy in [
            TlsKexPolicy::HybridFirst,
            TlsKexPolicy::HybridRequired,
            TlsKexPolicy::ClassicalOnly,
        ] {
            assert_eq!(classify_tls_kex(policy, group), TlsKexVerdict::Unknown);
        }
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

    fn blob_tokens<'a>(lines: &[&'a str]) -> Vec<&'a str> {
        lines
            .iter()
            .flat_map(|line| line.split_whitespace())
            .map(|token| {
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

    #[test]
    fn a_missing_tls_info_logs_nothing_under_the_observation_contract() {
        let mut response = reqwest::Response::from(http::Response::new(""));
        log_response_handshake(&response);
        let info = response.extensions_mut().remove::<reqwest::tls::TlsInfo>();
        log_completed_handshake(TlsKexPolicy::HybridFirst, info.as_ref());
    }

    #[test]
    fn a_response_extension_reaches_the_classifier() {
        let info = reqwest::tls::TlsInfo::default()
            .with_negotiated(Some("X25519"), Some("TLS13_AES_256_GCM_SHA384"));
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

    /// The telemetry contract: algorithm names only; base64 and hex blobs are
    /// rejected even when they contain no '+' or '/'.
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

    #[test]
    fn blob_detector_separates_key_material_from_names() {
        let base64 = "AAECAwQFBgcICQoLDA0ODxAREhMUFRYXGBkaGxwdHh8=";
        let hex = "000102030405060708090a0b0c0d0e0f101112131415161718191a1b1c1d1e1f";
        let lines = [
            "group=X25519MLKEM768 cipher_suite=\"TLS13_AES_256_GCM_SHA384\"".to_string(),
            format!("raw {base64}"),
            format!("raw {hex}"),
            "policy=hybrid-first".to_string(),
        ];
        let refs: Vec<&str> = lines.iter().map(String::as_str).collect();
        assert_eq!(blob_tokens(&refs), vec![base64, hex]);
    }

    #[test]
    fn startup_resolution_distinguishes_typos_configured_and_default_values() {
        let unset = TlsKexStartup::resolve(None);
        assert_eq!(unset.policy, TlsKexPolicy::HybridFirst);
        assert_eq!(unset.unrecognised, None);
        assert!(!unset.configured);

        let empty = TlsKexStartup::resolve(Some(""));
        assert_eq!(empty.policy, TlsKexPolicy::HybridFirst);
        assert_eq!(empty.unrecognised, None);
        assert!(!empty.configured);

        let configured = TlsKexStartup::resolve(Some(" Hybrid-Preferred "));
        assert_eq!(configured.policy, TlsKexPolicy::HybridFirst);
        assert_eq!(configured.unrecognised, None);
        assert!(configured.configured);

        let typo = TlsKexStartup::resolve(Some("hybrid-require"));
        assert_eq!(typo.policy, TlsKexPolicy::HybridFirst);
        assert_eq!(typo.unrecognised.as_deref(), Some("hybrid-require"));
        assert!(!typo.configured);
    }

    /// WI#1092: resolution runs on per-response paths, so it must be silent;
    /// the typo is reported once at startup instead.
    #[test]
    #[tracing_test::traced_test]
    fn resolving_a_typo_logs_nothing_so_startup_can_report_it_once() {
        let startup = TlsKexStartup::resolve(Some("hybrid-require"));
        assert_eq!(startup.unrecognised.as_deref(), Some("hybrid-require"));
        logs_assert(|lines: &[&str]| {
            if lines.is_empty() {
                Ok(())
            } else {
                Err(format!("resolution must be silent: {lines:?}"))
            }
        });
    }

    /// WI#1092 acceptance: a typo'd policy produces exactly one visible warn.
    #[test]
    #[tracing_test::traced_test]
    fn startup_reports_a_typo_exactly_once_with_the_offending_value() {
        let startup = TlsKexStartup::resolve(Some("hybrid-require"));
        log_startup(&startup);
        logs_assert(|lines: &[&str]| {
            let warnings = lines
                .iter()
                .filter(|line| line.contains("unrecognised TLS KEX policy"))
                .count();
            if warnings != 1 {
                return Err(format!(
                    "expected exactly one typo warning, got {warnings}: {lines:?}"
                ));
            }
            if !lines
                .iter()
                .any(|line| line.contains("value=hybrid-require"))
            {
                return Err(format!("typo warning must name the value: {lines:?}"));
            }
            Ok(())
        });
    }

    /// WI#1092 acceptance: a correctly configured policy says so at startup.
    #[test]
    #[tracing_test::traced_test]
    fn startup_reports_a_configured_policy_in_force() {
        let startup = TlsKexStartup::resolve(Some("hybrid-required"));
        log_startup(&startup);
        logs_assert(|lines: &[&str]| {
            let in_force = lines
                .iter()
                .any(|line| line.contains("policy in force") && line.contains("hybrid-required"));
            if in_force {
                Ok(())
            } else {
                Err(format!("missing the in-force line: {lines:?}"))
            }
        });
    }

    /// WI#1092 acceptance: a tolerated provider conflict warns and must not
    /// claim the default policy is in force.
    #[test]
    #[tracing_test::traced_test]
    fn startup_warns_when_the_default_policy_is_not_in_force() {
        let mut startup = TlsKexStartup::resolve(None);
        startup.default_not_in_force = true;
        log_startup(&startup);
        logs_assert(|lines: &[&str]| {
            if !lines
                .iter()
                .any(|line| line.contains("default policy not in force"))
            {
                return Err(format!("missing the conflict warning: {lines:?}"));
            }
            if lines.iter().any(|line| line.contains("default in force")) {
                return Err(format!(
                    "must not claim the default policy is in force: {lines:?}"
                ));
            }
            Ok(())
        });
    }

    /// WI#1092 acceptance: the fatal configured-policy conflict still refuses
    /// startup and names the variable and recovery.
    #[test]
    fn a_configured_policy_conflict_refuses_startup_with_an_explanation() {
        let installed = pq_first_provider(TlsKexPolicy::HybridFirst);
        let desired = pq_first_provider(TlsKexPolicy::HybridRequired);
        let err = reconcile_provider(&installed, &desired, TlsKexPolicy::HybridRequired, true)
            .expect_err("a configured policy that cannot take effect must refuse startup");
        let message = format!("{err:#}");
        for expected in [TLS_KEX_POLICY_ENV, "cannot take effect", "hybrid-required"] {
            assert!(
                message.contains(expected),
                "startup error must mention {expected}: {message}"
            );
        }
    }

    #[test]
    fn an_unconfigured_policy_conflict_is_tolerated_and_reported() {
        let installed = pq_first_provider(TlsKexPolicy::ClassicalOnly);
        let desired = pq_first_provider(TlsKexPolicy::HybridFirst);
        let outcome = reconcile_provider(&installed, &desired, TlsKexPolicy::HybridFirst, false)
            .expect("no configured policy means the conflict is not fatal");
        assert_eq!(outcome, ProviderOutcome::DefaultNotInForce);
    }

    #[test]
    fn an_identical_provider_offer_counts_as_in_force() {
        let installed = pq_first_provider(TlsKexPolicy::HybridRequired);
        let desired = pq_first_provider(TlsKexPolicy::HybridRequired);
        let outcome = reconcile_provider(&installed, &desired, TlsKexPolicy::HybridRequired, true)
            .expect("an identical offer must never fail startup");
        assert_eq!(outcome, ProviderOutcome::InForce);
    }

    /// WI#1092 acceptance: a CLI path that installs a subscriber and then the
    /// daemon path installing another must not emit the policy decision twice.
    #[test]
    #[tracing_test::traced_test]
    fn the_recorded_startup_report_is_emitted_only_once() {
        let startup = TlsKexStartup::resolve(Some("hybrid-require"));
        let logged = AtomicBool::new(false);
        log_startup_once(&startup, &logged);
        log_startup_once(&startup, &logged);
        logs_assert(|lines: &[&str]| {
            let warnings = lines
                .iter()
                .filter(|line| line.contains("unrecognised TLS KEX policy"))
                .count();
            if warnings == 1 {
                Ok(())
            } else {
                Err(format!(
                    "the startup decision must be reported once, got {warnings}: {lines:?}"
                ))
            }
        });
    }

    /// A process that never ran [`activate`] (unit tests, embedders) must not
    /// log a policy decision from an empty report slot.
    #[test]
    #[tracing_test::traced_test]
    fn a_recorded_startup_report_that_was_never_set_logs_nothing() {
        assert!(
            STARTUP_REPORT.get().is_none(),
            "another test in this binary ran activate(); this test needs a process \
             that never activated the policy"
        );
        log_recorded_startup();
        logs_assert(|lines: &[&str]| {
            if lines.is_empty() {
                Ok(())
            } else {
                Err(format!("no startup report exists to log: {lines:?}"))
            }
        });
    }
}
