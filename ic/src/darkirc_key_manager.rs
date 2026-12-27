//! Tenant-scoped DarkIRC configuration ownership, legacy-contact adoption,
//! Stage A public key exchange, Stage B local activation, and Stage C peer
//! verification.
//!
//! Public artifacts contain only attested public keys and exchange bindings.
//! Local private keys remain in mode-0600 pending records until activation,
//! cancellation, or expiry. Rotation and revocation are not implemented here.
//!
//! Stage A's terminal `Installed` record is durable, secret-bearing state that
//! Stage B retires after health-gated activation. It is therefore not
//! unsettled transaction state: migration, baseline rewrite, and adoption
//! accept a pending directory that holds nothing else, while export never
//! carries it (only contacts and the ledger are exported).

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::path::{Component, Path, PathBuf};
use std::thread;
use std::time::{Duration, Instant};

#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;

use cap_fs_ext::{DirExt, FollowSymlinks, MetadataExt, OpenOptionsFollowExt, OpenOptionsSyncExt};
use cap_std::ambient_authority;
use cap_std::fs::{Dir, OpenOptions, OpenOptionsExt, Permissions};
use hmac::{Hmac, Mac};
use rand::RngCore;
use secrecy::{ExposeSecret, SecretString};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use thiserror::Error;
use toml::{Table, Value};
use uuid::Uuid;
use zeroize::{Zeroize, Zeroizing};

const KEY_EXCHANGE_DIR: &str = "key-exchange";
const CANDIDATES_DIR: &str = "key-exchange/candidates";
const TRANSACTIONS_DIR: &str = "key-exchange/transactions";
const PENDING_DIR: &str = "key-exchange/pending";
const ROLLBACK_DIR: &str = "key-exchange/rollback";
const LEDGER_FILE: &str = "key-exchange/ledger.json";
const CONFIG_FILE: &str = "darkirc_config.toml";
const LEDGER_SCHEMA: &str = "lunarwing.darkirc-ledger/v1";
pub const MIGRATION_FILE: &str = "key-exchange/darkirc-contacts-v1.json";
const STAGED_MIGRATION_FILE: &str = "key-exchange/darkirc-contacts-v1.staged.json";
const MIGRATION_FILE_NEXT: &str = "key-exchange/darkirc-contacts-v1.json.next";
const STAGED_MIGRATION_FILE_NEXT: &str = "key-exchange/darkirc-contacts-v1.staged.json.next";
pub const MIGRATION_SCHEMA: &str = "darkirc-contacts-v1";
pub const EXCHANGE_SCHEMA: &str = "lunarwing.darkirc.exchange.v1";
pub const EXCHANGE_SCHEMA_VERSION: &str = "1";
pub const MAX_PENDING_BYTES: usize = 64 * 1024;
pub const MAX_PENDING_EXCHANGES: usize = 128;
pub const MAX_PENDING_TOTAL_BYTES: usize = 4 * 1024 * 1024;
const MAX_RETAINED_EXCHANGES: usize = MAX_PENDING_EXCHANGES + MAX_MIGRATION_CONTACTS;
const MAX_RETAINED_TOTAL_BYTES: usize =
    MAX_PENDING_TOTAL_BYTES + MAX_MIGRATION_CONTACTS * MAX_PENDING_BYTES;
pub const ACTIVATION_WINDOW_SECONDS: i64 = 24 * 60 * 60;
pub const EXTENSION_WINDOW_SECONDS: i64 = 7 * 24 * 60 * 60;
pub const DEFAULT_OFFER_TTL_SECONDS: i64 = 30 * 60;
pub const MAX_CLOCK_SKEW_SECONDS: i64 = 5 * 60;
/// How long a recorded Stage C verification intent waits for the caller's
/// round-trip attestation. Past it the intent may only be retired, never
/// promoted, so an unanswered round trip can never become a late `PeerVerified`.
pub const VERIFICATION_WINDOW_SECONDS: i64 = 7 * 24 * 60 * 60;
/// Upper bound on one round-trip attestation, so an oversized transcript cannot
/// be carried into the journal.
const MAX_ROUNDTRIP_ATTESTATION_BYTES: usize = 8 * 1024;
/// Domain separator binding a round-trip attestation to this exchange's own
/// transcript and peer fingerprint. An attestation produced for another
/// exchange, another peer, or an earlier generation cannot satisfy this one.
pub const ROUNDTRIP_DOMAIN_SEPARATOR: &str = "lunarwing.darkirc.roundtrip.v1";
const INITIAL_EXCHANGE_GENERATION: u64 = 1;

/// Ledger contact states that permit migration (export, upgrade, baseline
/// rewrite, and adoption all gate on this).
///
/// `validate_ledger` accepts exactly the writable names below and the export
/// preflight in `ic/scripts/export-tenant.sh` carries this list. The two were
/// hand-maintained copies that drifted in both directions — the shell refused
/// `Installed` while Rust accepted it, and the shell admitted four Stage B–D
/// states Rust rejects. Keep one source and let the shell test read it.
///
/// Stage B added `LocallyActivated`: a contact whose local activation passed
/// the strict health gate carries no unfinished Stage B decision. It does not
/// prove the peer installed matching keys — that stays Stage C's `PeerVerified`.
///
/// Stage C added `PeerVerified`: a contact whose bidirectional encrypted-DM
/// round trip was attested against this tenant's own transcript and full peer
/// fingerprint carries no unfinished Stage C decision either. It says nothing
/// about rotation or revocation, which stay Stage D.
const SETTLED_LEDGER_CONTACT_STATES: [&str; 5] = [
    "legacy-active",
    "legacy-noncompliant",
    "Installed",
    "LocallyActivated",
    "PeerVerified",
];

/// How a ledger contact state relates to migration.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum LedgerStateClass {
    /// An implemented path writes it and it carries no unfinished decision.
    Settled,
    /// An implemented path writes it, but it carries an unfinished decision.
    Deferred,
    /// Reserved for a later stage; a ledger claiming one is unreadable.
    Unwritable,
    /// An exchange still in flight; it never reaches a ledger contact.
    InFlight,
}

/// Classify an exchange state for ledger and migration purposes.
///
/// The match is deliberately exhaustive with no wildcard arm: a new
/// `ExchangeState` variant must be classified here or this stops compiling,
/// rather than silently deciding for itself whether a bundle may carry it.
const fn classify_ledger_state(state: ExchangeState) -> LedgerStateClass {
    match state {
        ExchangeState::Prepared | ExchangeState::PeerReceived | ExchangeState::Confirmed => {
            LedgerStateClass::InFlight
        }
        ExchangeState::Installed => LedgerStateClass::Settled,
        // Local activation passed this tenant's own strict health gate, so the
        // contact carries no unfinished Stage B decision. It proves nothing
        // about the peer — that is Stage C's `PeerVerified`.
        ExchangeState::LocallyActivated => LedgerStateClass::Settled,
        // Stage C: the bidirectional round trip was attested against this
        // tenant's own transcript and full peer fingerprint, so the contact
        // carries no unfinished verification decision. It proves nothing about
        // rotation or revocation, which stay Stage D.
        ExchangeState::PeerVerified => LedgerStateClass::Settled,
        // A rollback blocks migration until retry, cancellation or expiry.
        ExchangeState::RolledBack => LedgerStateClass::Deferred,
        // An overdue or refused verification is an unfinished Stage C decision
        // the operator must retire, so it never travels in a bundle.
        ExchangeState::VerificationOverdue | ExchangeState::VerificationFailed => {
            LedgerStateClass::Deferred
        }
        ExchangeState::Expired | ExchangeState::Cancelled | ExchangeState::Revoked => {
            LedgerStateClass::Unwritable
        }
    }
}

/// Every exchange state, for tests that must cover the whole vocabulary.
///
/// BIO-2: this list used to stand alone, and a list standing alone cannot
/// notice a new variant. Adding `ExchangeState::Rotating` together with its
/// renderer, parser and classifier arms left every vocabulary test green while
/// never exercising the new state — the exact hole the Stage C/D state names
/// would fall into. [`exchange_state_slot`] is the compile guard that closes
/// it: it matches the enum with no wildcard arm, so a new variant stops
/// compiling here until this list grows to cover it.
#[cfg(test)]
const ALL_EXCHANGE_STATES: [ExchangeState; 12] = [
    ExchangeState::Prepared,
    ExchangeState::PeerReceived,
    ExchangeState::Confirmed,
    ExchangeState::Installed,
    ExchangeState::LocallyActivated,
    ExchangeState::PeerVerified,
    ExchangeState::VerificationOverdue,
    ExchangeState::VerificationFailed,
    ExchangeState::RolledBack,
    ExchangeState::Expired,
    ExchangeState::Cancelled,
    ExchangeState::Revoked,
];

/// The coverage slot each exchange state occupies in [`ALL_EXCHANGE_STATES`].
///
/// BIO-2: this match has no wildcard arm on purpose. `as_str`,
/// `parse_exchange_state` and `classify_ledger_state` are already exhaustive,
/// so a new variant cannot arrive unclassified — but nothing forced the
/// *coverage list* to grow with them. Because this function must name every
/// variant to compile, a new variant fails the build here until the list above
/// is extended to the same length, which is what keeps the vocabulary tests
/// covering the whole enum rather than a snapshot of it.
#[cfg(test)]
const fn exchange_state_slot(state: ExchangeState) -> usize {
    match state {
        ExchangeState::Prepared => 0,
        ExchangeState::PeerReceived => 1,
        ExchangeState::Confirmed => 2,
        ExchangeState::Installed => 3,
        ExchangeState::LocallyActivated => 4,
        ExchangeState::PeerVerified => 5,
        ExchangeState::VerificationOverdue => 6,
        ExchangeState::VerificationFailed => 7,
        ExchangeState::RolledBack => 8,
        ExchangeState::Expired => 9,
        ExchangeState::Cancelled => 10,
        ExchangeState::Revoked => 11,
    }
}

/// Ledger contact states that predate the exchange and carry no exchange ID.
const LEGACY_LEDGER_CONTACT_STATES: [&str; 2] = ["legacy-active", "legacy-noncompliant"];

/// Parse a ledger state name back into the enum it was rendered from.
fn parse_exchange_state(value: &str) -> Option<ExchangeState> {
    match value {
        "Prepared" => Some(ExchangeState::Prepared),
        "PeerReceived" => Some(ExchangeState::PeerReceived),
        "Confirmed" => Some(ExchangeState::Confirmed),
        "Installed" => Some(ExchangeState::Installed),
        "LocallyActivated" => Some(ExchangeState::LocallyActivated),
        "PeerVerified" => Some(ExchangeState::PeerVerified),
        "VerificationOverdue" => Some(ExchangeState::VerificationOverdue),
        "VerificationFailed" => Some(ExchangeState::VerificationFailed),
        "RolledBack" => Some(ExchangeState::RolledBack),
        "Expired" => Some(ExchangeState::Expired),
        "Cancelled" => Some(ExchangeState::Cancelled),
        "Revoked" => Some(ExchangeState::Revoked),
        _ => None,
    }
}

/// Whether an implemented path can write this ledger contact state.
fn ledger_contact_state_is_writable(state: &str) -> bool {
    if LEGACY_LEDGER_CONTACT_STATES.contains(&state) {
        return true;
    }
    parse_exchange_state(state).is_some_and(|parsed| {
        matches!(
            classify_ledger_state(parsed),
            LedgerStateClass::Settled | LedgerStateClass::Deferred
        )
    })
}

/// Whether a ledger contact state permits migration.
///
/// A state is migration-permitting only when an implemented path can write it
/// and the record it describes carries no unfinished Stage B–D decision. Every
/// state reserved for a later stage fails closed here, which is what keeps an
/// export bundle from carrying an unconfirmed activation, verification,
/// rollback, or revocation.
fn ledger_contact_state_permits_migration(state: &str) -> bool {
    SETTLED_LEDGER_CONTACT_STATES.contains(&state)
}

/// Whether this contact owns a recorded Stage B activation intent.
fn contact_has_activation_intent(contact: &LedgerContact) -> bool {
    contact.activation_deadline != 0
        || !contact.rollback_tx_id.is_empty()
        || !contact.rollback_contact_toml_hash.is_empty()
}

/// Whether this contact carries any recorded Stage B or Stage C intent.
///
/// BJY-1: both stages write the same three columns — `Installed` for an
/// activation intent, `LocallyActivated` for a verification intent — so this is
/// the one predicate both entry points use. The state name only says which
/// stage owns an intent, never whether one is outstanding: an activation in
/// flight leaves its contact at `Installed`, which a `LocallyActivated`-scoped
/// scan cannot see. `begin_verification` used to scan with that narrower
/// predicate, so a verification could open a second rollback snapshot alongside
/// a live activation and wedge the first intent's exclusivity check. Sharing
/// this check keeps one outstanding decision per tenant in both orders.
fn contact_has_stage_intent(contact: &LedgerContact) -> bool {
    contact_has_activation_intent(contact)
}

/// Whether this contact carries no unfinished Stage B–D decision.
///
/// `validate_ledger` checks the state name and the shape of these columns;
/// migration checks them again here, because an in-flight Stage B activation
/// keeps a settled state name while recording its bounded rollback snapshot,
/// and a Stage C verification intent keeps the settled `LocallyActivated` name
/// while holding its own.
fn ledger_contact_permits_migration(contact: &LedgerContact) -> bool {
    ledger_contact_state_permits_migration(&contact.state)
        && !contact_has_activation_intent(contact)
        && contact.pending_offer_id.is_empty()
        && !contact.compromised
        && contact.revocation_generation == 0
}

/// Whether every contact in this ledger may travel in a migration bundle.
fn ledger_contacts_permit_migration(ledger: &Ledger) -> bool {
    ledger
        .contacts
        .values()
        .all(ledger_contact_permits_migration)
}

pub const EXCHANGE_V1_DOMAIN_SEPARATOR: &str = "lunarwing.darkirc.exchange.v1";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ExchangeRole {
    InitiatorOffer,
    ResponderResponse,
}

impl ExchangeRole {
    fn as_str(self) -> &'static str {
        match self {
            Self::InitiatorOffer => "initiator_offer",
            Self::ResponderResponse => "responder_response",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ExchangeOperation {
    Initial,
    Rotate,
}

impl ExchangeOperation {
    fn as_str(self) -> &'static str {
        match self {
            Self::Initial => "initial",
            Self::Rotate => "rotate",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ExchangeState {
    Prepared,
    PeerReceived,
    Confirmed,
    Installed,
    LocallyActivated,
    PeerVerified,
    VerificationOverdue,
    /// Stage C: the caller's round-trip attestation was refused outright — it
    /// named another transcript, another peer, or an earlier generation — so the
    /// contact carries an unfinished decision the operator must retire.
    VerificationFailed,
    RolledBack,
    Expired,
    Cancelled,
    Revoked,
}

impl ExchangeState {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Prepared => "Prepared",
            Self::PeerReceived => "PeerReceived",
            Self::Confirmed => "Confirmed",
            Self::Installed => "Installed",
            Self::LocallyActivated => "LocallyActivated",
            Self::PeerVerified => "PeerVerified",
            Self::VerificationOverdue => "VerificationOverdue",
            Self::VerificationFailed => "VerificationFailed",
            Self::RolledBack => "RolledBack",
            Self::Expired => "Expired",
            Self::Cancelled => "Cancelled",
            Self::Revoked => "Revoked",
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct PreparedExchange {
    pub schema: String,
    pub version: String,
    pub artifact_role: String,
    pub offer_id: String,
    pub sender_contact_id: String,
    pub intended_peer_contact_id: Option<String>,
    pub intended_peer_fingerprint: Option<String>,
    pub generator_profile: String,
    pub binary_sha256: String,
    pub key_format: String,
    pub source_revision: String,
    pub public_key: String,
    pub public_fingerprint: String,
    pub generation: u64,
    pub created_at: i64,
    pub expires_at: i64,
    pub label: Option<String>,
    pub previous_fingerprint: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct ResponderExchange {
    pub schema: String,
    pub version: String,
    pub artifact_role: String,
    pub offer_id: String,
    pub in_reply_to: String,
    pub sender_contact_id: String,
    pub intended_peer_contact_id: String,
    pub intended_peer_fingerprint: String,
    pub generator_profile: String,
    pub binary_sha256: String,
    pub key_format: String,
    pub source_revision: String,
    pub public_key: String,
    pub public_fingerprint: String,
    pub generation: u64,
    pub created_at: i64,
    pub expires_at: i64,
    pub label: Option<String>,
    pub previous_fingerprint: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ValidatedPublicArtifact {
    pub role: ExchangeRole,
    pub offer_id: String,
    pub sender_contact_id: String,
    pub intended_peer_contact_id: Option<String>,
    pub intended_peer_fingerprint: Option<PublicFingerprint>,
    pub public_key: String,
    pub public_fingerprint: PublicFingerprint,
    pub generation: u64,
    pub created_at: i64,
    pub expires_at: i64,
    pub canonical: Vec<u8>,
    pub in_reply_to: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SecretExchange {
    pub schema: String,
    pub offer_id: String,
    pub role: String,
    pub operation: String,
    pub contact_id: String,
    pub peer_contact_id: Option<String>,
    pub local_public: String,
    #[serde(serialize_with = "serialize_secret_string")]
    pub local_private: SecretString,
    pub peer_public: Option<String>,
    pub peer_fingerprint: Option<String>,
    pub state: String,
    pub scope_id: String,
    pub contact_name: String,
    pub generation: u64,
    pub created_at: i64,
    pub expires_at: i64,
    pub transcript: Option<String>,
    pub public_artifact: String,
    pub peer_artifact: Option<String>,
}

impl SecretExchange {
    fn offer_expired_at(&self, now: i64) -> bool {
        now >= self.expires_at
    }
}

#[derive(Clone, Debug, Serialize, PartialEq, Eq)]
pub struct ExchangeStatus {
    pub contact_name: String,
    pub contact_id: String,
    pub offer_id: String,
    pub state: String,
    pub peer_fingerprint: String,
    pub created_at: i64,
    pub expires_at: i64,
    pub confirmed_at: Option<i64>,
    pub installed_at: Option<i64>,
    pub activation_deadline: Option<i64>,
}

#[derive(Clone, Debug, Serialize, PartialEq, Eq)]
pub struct PreparedResult {
    pub offer_id: String,
    pub contact_id: String,
    pub role: String,
    pub public_artifact: String,
    pub public_fingerprint: String,
    pub expires_at: i64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RevocationDisposition {
    Routine,
    Compromised,
}
pub const MIGRATION_GENERATOR_PROFILE: &str = "darkfi-a05956d41-chacha-v1";
pub const MIGRATION_KEY_FORMAT: &str = "darkfi-chacha-base58-32";
pub const MIGRATION_SOURCE_REVISION: &str = "a05956d412a091e8b54c1cd4f4264c33b941203d";
pub const MAX_MIGRATION_BYTES: usize = 1024 * 1024;
pub const MAX_MIGRATION_CONTACTS: usize = 1024;
pub const MAX_BASELINE_BYTES: usize = 1024 * 1024;
const MAX_STATE_FILE_BYTES: usize = 1024 * 1024;

#[derive(Debug, Error)]
pub enum KeyManagerError {
    #[error("filesystem operation failed")]
    Io(#[source] io::Error),
    #[error("invalid tenant identifier")]
    InvalidTenant,
    #[error("invalid tenant scope identifier")]
    InvalidScope,
    #[error("invalid contact name")]
    InvalidContact,
    #[error("invalid DarkIRC TOML")]
    InvalidToml,
    #[error("invalid DarkIRC ledger")]
    InvalidLedger,
    #[error("unsupported DarkIRC binary compatibility profile")]
    InvalidCompatibility,
    #[error("tenant scope conflict")]
    ScopeConflict,
    #[error("contact conflict")]
    ContactConflict,
    #[error("DarkIRC contact not found")]
    ContactNotFound,
    #[error("unsupported or malformed public key")]
    InvalidPublicKey,
    #[error("unsafe tenant state path")]
    UnsafePath,
    #[error("unfinished transaction requires recovery")]
    RecoveryRequired,
    #[error("DarkIRC config update is busy")]
    Busy,
    #[error("crash point injected for recovery test")]
    CrashInjected,
    #[error("public exchange artifact is invalid")]
    InvalidExchangeArtifact,
    #[error("exchange fingerprint mismatch")]
    FingerprintMismatch,
    #[error("exchange offer ID conflict")]
    OfferConflict,
    #[error("exchange state transition not allowed")]
    InvalidExchangeState,
    #[error("activation health gate failed")]
    ActivationFailed,
    #[error("verification deadline exceeded")]
    VerificationOverdue,
    #[error("compromised key cannot be restored")]
    CompromisedKey,
    #[error("peer verification round-trip attestation is invalid")]
    InvalidRoundTrip,
    #[error("exchange operation not found")]
    ExchangeNotFound,
    #[error("pending exchange capacity exceeded")]
    PendingLimit,
    #[error(
        "exchange committed but public artifact delivery failed; rerun same operation for offer {offer_id}"
    )]
    ArtifactDeliveryFailed { offer_id: String },
}

impl From<io::Error> for KeyManagerError {
    fn from(error: io::Error) -> Self {
        Self::Io(error)
    }
}

pub type Result<T> = std::result::Result<T, KeyManagerError>;

#[derive(Clone, Debug)]
pub struct TenantPaths {
    darkirc_dir: PathBuf,
    expected_uid: Option<u32>,
    expected_gid: Option<u32>,
}

impl TenantPaths {
    /// Resolve the only production path accepted by the helper.
    pub fn for_tenant(
        tenant: &str,
        expected_uid: Option<u32>,
        expected_gid: Option<u32>,
    ) -> Result<Self> {
        validate_tenant_name(tenant)?;
        if expected_uid.is_none() || expected_gid.is_none() {
            return Err(KeyManagerError::UnsafePath);
        }
        Ok(Self {
            darkirc_dir: PathBuf::from("/home")
                .join(tenant)
                .join("lunarwing/state/darkirc"),
            expected_uid,
            expected_gid,
        })
    }

    /// Test-only and embedding entry point for an already-resolved directory.
    /// The standalone CLI never accepts an arbitrary path from its operator.
    #[cfg(test)]
    fn from_darkirc_dir(path: impl Into<PathBuf>) -> Self {
        Self {
            darkirc_dir: path.into(),
            expected_uid: None,
            expected_gid: None,
        }
    }

    pub fn darkirc_dir(&self) -> &Path {
        &self.darkirc_dir
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CompatibilityAttestation {
    generator_profile: String,
    binary_sha256: String,
    key_format: String,
    source_revision: String,
}

impl CompatibilityAttestation {
    pub fn new(
        generator_profile: &str,
        binary_sha256: &str,
        key_format: &str,
        source_revision: &str,
    ) -> Result<Self> {
        if generator_profile != MIGRATION_GENERATOR_PROFILE
            || key_format != MIGRATION_KEY_FORMAT
            || source_revision != MIGRATION_SOURCE_REVISION
            || !valid_hash(binary_sha256)
        {
            return Err(KeyManagerError::InvalidCompatibility);
        }
        Ok(Self {
            generator_profile: generator_profile.to_owned(),
            binary_sha256: binary_sha256.to_owned(),
            key_format: key_format.to_owned(),
            source_revision: source_revision.to_owned(),
        })
    }

    pub fn binary_sha256(&self) -> &str {
        &self.binary_sha256
    }

    pub fn generator_profile(&self) -> &str {
        &self.generator_profile
    }

    pub fn key_format(&self) -> &str {
        &self.key_format
    }

    pub fn source_revision(&self) -> &str {
        &self.source_revision
    }
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Ledger {
    pub schema: String,
    pub scope_id: String,
    #[serde(default)]
    pub contacts: BTreeMap<String, LedgerContact>,
    /// Durable public replay records for installed, cancelled and expired exchanges.
    #[serde(default)]
    pub consumed_exchange_ids: BTreeMap<String, ExchangeTombstone>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct ExchangeTombstone {
    pub state: String,
    pub contact_name: String,
    pub contact_id: String,
    pub created_at: i64,
    pub expires_at: i64,
    #[serde(default)]
    pub peer_fingerprint: String,
    /// Local public fingerprint permanently reserved by this exchange.
    #[serde(default)]
    pub local_fingerprint: String,
    #[serde(default)]
    pub local_offer_id: String,
    #[serde(default)]
    pub peer_offer_id: String,
    #[serde(default)]
    pub peer_contact_id: String,
    #[serde(default)]
    pub transcript: String,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct LedgerContact {
    pub state: String,
    pub peer_fingerprint: String,
    pub generation: u64,
    /// Stable 128-bit hex contact identifier assigned at exchange time.
    /// Empty for legacy contacts (pre-exchange).
    #[serde(default)]
    pub contact_id: String,
    /// Local public fingerprint (sha256 of decoded local public key).
    /// Empty for legacy contacts.
    #[serde(default)]
    pub local_fingerprint: String,
    /// POSIX timestamp deadline for peer verification after local activation.
    /// 0 means no deadline set.
    #[serde(default)]
    pub activation_deadline: i64,
    /// Transaction ID of the rollback snapshot, if a live rollback exists.
    #[serde(default)]
    pub rollback_tx_id: String,
    /// Hash of the rollback contact TOML, for semantic rollback validation.
    #[serde(default)]
    pub rollback_contact_toml_hash: String,
    /// Pending offer ID, if an exchange is in progress for this contact.
    #[serde(default)]
    pub pending_offer_id: String,
    /// Monotonic compromise marker — once true, rollback is forbidden.
    #[serde(default)]
    pub compromised: bool,
    /// Revocation tombstone generation, if the contact is revoked.
    #[serde(default)]
    pub revocation_generation: u64,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct ContactSummary {
    pub name: String,
    pub peer_fingerprint: String,
    pub state: String,
}

#[derive(Clone, Debug, Serialize, PartialEq, Eq)]
pub struct DoctorIssue {
    pub code: String,
    pub contacts: Vec<String>,
}

#[derive(Clone, Debug, Serialize, PartialEq, Eq)]
pub struct DoctorReport {
    pub contacts: Vec<ContactSummary>,
    pub issues: Vec<DoctorIssue>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct UpdateResult {
    pub transaction_id: Option<String>,
    pub config_hash: String,
    pub ledger_hash: String,
    pub changed: bool,
}

#[derive(Clone, Debug, Serialize, PartialEq, Eq)]
pub struct MigrationValidation {
    pub scope_id: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CrashPoint {
    AfterCandidates,
    AfterJournal,
    AfterLedgerRename,
    AfterLedger,
    AfterConfigRename,
    AfterConfig,
    AfterLedgerCommit,
    AfterActivationStart,
    AfterSuccess,
    AfterRollbackStart,
    AfterRevocationTombstone,
    AfterRevocationRemoval,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum JournalPhase {
    Prepared,
    LedgerCommitted,
    ConfigCommitted,
    ActivationStarted,
    LocallyActivated,
    RollbackStarted,
    RolledBack,
    RevocationTombstoneCommitted,
    RevocationRemovalCommitted,
    PairLocalCoordinator,
}

impl JournalPhase {
    fn as_str(self) -> &'static str {
        match self {
            Self::Prepared => "prepared",
            Self::LedgerCommitted => "ledger_committed",
            Self::ConfigCommitted => "config_committed",
            Self::ActivationStarted => "activation_started",
            Self::LocallyActivated => "locally_activated",
            Self::RollbackStarted => "rollback_started",
            Self::RolledBack => "rolled_back",
            Self::RevocationTombstoneCommitted => "revocation_tombstone_committed",
            Self::RevocationRemovalCommitted => "revocation_removal_committed",
            Self::PairLocalCoordinator => "pair_local_coordinator",
        }
    }

    fn parse(value: &str) -> Result<Self> {
        match value {
            "prepared" => Ok(Self::Prepared),
            "ledger_committed" => Ok(Self::LedgerCommitted),
            "config_committed" => Ok(Self::ConfigCommitted),
            "activation_started" => Ok(Self::ActivationStarted),
            "locally_activated" => Ok(Self::LocallyActivated),
            "rollback_started" => Ok(Self::RollbackStarted),
            "rolled_back" => Ok(Self::RolledBack),
            "revocation_tombstone_committed" => Ok(Self::RevocationTombstoneCommitted),
            "revocation_removal_committed" => Ok(Self::RevocationRemovalCommitted),
            "pair_local_coordinator" => Ok(Self::PairLocalCoordinator),
            _ => Err(KeyManagerError::RecoveryRequired),
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct JournalFile {
    schema: String,
    transaction_id: String,
    operation: String,
    scope_id: String,
    old_config_hash: Option<String>,
    old_ledger_hash: Option<String>,
    new_config_hash: String,
    new_ledger_hash: String,
    config_candidate: String,
    ledger_candidate: String,
    phase: String,
    /// Stable contact ID for exchange-related operations.
    #[serde(default)]
    contact_id: String,
    /// Offer ID bound to this exchange (prepare/respond/complete).
    #[serde(default)]
    offer_id: String,
    /// Peer's contact ID for the exchange.
    #[serde(default)]
    peer_contact_id: String,
    /// SHA-256 transcript hash binding the exchange artifacts.
    #[serde(default)]
    transcript: String,
    /// Locally authorized generation for this operation.
    #[serde(default)]
    generation: u64,
    /// Kind of exchange operation for recovery routing.
    /// One of: exchange-prepare, exchange-respond, exchange-complete,
    /// exchange-cancel, exchange-activation, exchange-rollback,
    /// exchange-verification, rotation-prepare,
    /// rotation-respond, rotation-complete, revocation-tombstone,
    /// revocation-removal, pair-local-coordinator.
    #[serde(default)]
    operation_kind: String,
    /// Hash of the contact TOML captured for semantic rollback.
    #[serde(default)]
    rollback_contact_toml_hash: String,
    /// Peer fingerprint captured at confirmation.
    #[serde(default)]
    confirmed_peer_fingerprint: String,
    /// Transaction ID of the rollback snapshot.
    #[serde(default)]
    rollback_tx_id: String,
    /// Contact name for exchange operations.
    #[serde(default)]
    contact_name: String,
    /// Generation counter of the peer at the time of exchange.
    #[serde(default)]
    peer_generation: u64,
    /// Canonical public peer artifact needed to settle completion recovery.
    #[serde(default)]
    peer_artifact: String,
    /// Stage C: the expected round-trip challenge, bound to this exchange's
    /// transcript, full peer fingerprint, local contact ID and generation.
    #[serde(default)]
    verification_challenge: String,
    /// Stage C: SHA-256 of the round-trip attestation the caller supplied.
    /// Only the digest is journalled, so no round-trip payload reaches disk.
    #[serde(default)]
    verification_proof: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct MigrationManifest {
    schema: String,
    scope_id: String,
    generator_profile: String,
    binary_sha256: String,
    key_format: String,
    source_revision: String,
    #[serde(serialize_with = "serialize_secret_string")]
    contacts_toml: SecretString,
    contacts_hash: String,
    ledger: Ledger,
    ledger_hash: String,
}

fn serialize_secret_string<S>(
    secret: &SecretString,
    serializer: S,
) -> std::result::Result<S::Ok, S::Error>
where
    S: serde::Serializer,
{
    secret.expose_secret().serialize(serializer)
}

impl JournalFile {
    fn phase(&self) -> Result<JournalPhase> {
        JournalPhase::parse(&self.phase)
    }
}

#[derive(Debug)]
struct Workspace {
    paths: TenantPaths,
    dir: Dir,
}

impl Workspace {
    fn open(paths: TenantPaths) -> Result<Self> {
        let workspace = Self::open_read_only(paths)?;
        let parent_lock = reopen_dir(&workspace.dir)?;
        lock_with_timeout(&parent_lock, true)?;
        let _bootstrap_lock = FileLock {
            file: parent_lock,
            parent: None,
        };
        workspace.prepare_directories()?;
        Ok(workspace)
    }

    fn open_read_only(paths: TenantPaths) -> Result<Self> {
        let dir = open_absolute_dir_nofollow(&paths.darkirc_dir)?;
        validate_open_directory(&dir, paths.expected_uid, paths.expected_gid)?;
        Ok(Self { paths, dir })
    }

    fn prepare_directories(&self) -> Result<()> {
        for relative in [
            KEY_EXCHANGE_DIR,
            CANDIDATES_DIR,
            TRANSACTIONS_DIR,
            PENDING_DIR,
            ROLLBACK_DIR,
        ] {
            let mut directory = self.dir.try_clone().map_err(KeyManagerError::Io)?;
            for component in relative.split('/') {
                let next = match directory.open_dir_nofollow(component) {
                    Ok(next) => next,
                    Err(error) if error.kind() == io::ErrorKind::NotFound => {
                        match directory.create_dir(component) {
                            Ok(()) => {
                                directory
                                    .set_permissions(
                                        component,
                                        Permissions::from_std(fs::Permissions::from_mode(0o700)),
                                    )
                                    .map_err(KeyManagerError::Io)?;
                                sync_dir(&directory)?;
                            }
                            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
                            Err(error) => return Err(KeyManagerError::Io(error)),
                        }
                        directory
                            .open_dir_nofollow(component)
                            .map_err(KeyManagerError::Io)?
                    }
                    Err(error) => return Err(KeyManagerError::Io(error)),
                };
                validate_open_directory(&next, self.paths.expected_uid, self.paths.expected_gid)?;
                directory = next;
            }
        }
        Ok(())
    }

    fn exchange_dir(&self) -> Result<Dir> {
        self.open_relative_dir(KEY_EXCHANGE_DIR)
    }

    fn open_relative_dir(&self, relative: &str) -> Result<Dir> {
        let mut directory = self.dir.try_clone().map_err(KeyManagerError::Io)?;
        if relative.is_empty() {
            return Ok(directory);
        }
        for component in relative.split('/') {
            if component.is_empty() || component == "." || component == ".." {
                return Err(KeyManagerError::UnsafePath);
            }
            directory = directory
                .open_dir_nofollow(component)
                .map_err(KeyManagerError::Io)?;
            validate_open_directory(&directory, self.paths.expected_uid, self.paths.expected_gid)?;
        }
        Ok(directory)
    }

    fn optional_directory_is_nonempty(&self, relative: &str) -> Result<Option<bool>> {
        let parent = match self.open_relative_dir(parent_relative(relative)) {
            Ok(directory) => directory,
            Err(KeyManagerError::Io(error)) if error.kind() == io::ErrorKind::NotFound => {
                return Ok(None);
            }
            Err(error) => return Err(error),
        };
        let name = file_name(relative)?;
        let metadata = match parent.symlink_metadata(name) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(KeyManagerError::Io(error)),
        };
        if !metadata.is_dir() {
            return Err(KeyManagerError::UnsafePath);
        }
        let directory = parent
            .open_dir_nofollow(name)
            .map_err(KeyManagerError::Io)?;
        validate_open_directory(&directory, self.paths.expected_uid, self.paths.expected_gid)?;
        let nonempty = directory
            .read_dir(".")
            .map_err(KeyManagerError::Io)?
            .next()
            .transpose()
            .map_err(KeyManagerError::Io)?
            .is_some();
        Ok(Some(nonempty))
    }

    fn lock(&self) -> Result<FileLock> {
        let parent_lock = reopen_dir(&self.dir)?;
        lock_with_timeout(&parent_lock, true)?;
        let exchange = self.exchange_dir()?;
        let mut options = OpenOptions::new();
        options
            .read(true)
            .write(true)
            .create(true)
            .mode(0o600)
            .follow(FollowSymlinks::No)
            .sync(true);
        let cap_file = exchange
            .open_with("update.lock", &options)
            .map_err(KeyManagerError::Io)?;
        let file = cap_file.into_std();
        validate_open_file(
            &file,
            self.paths.expected_uid,
            self.paths.expected_gid,
            0o600,
        )?;
        lock_with_timeout(&file, true)?;
        Ok(FileLock {
            file,
            parent: Some(parent_lock),
        })
    }

    fn read_snapshot(&self) -> Result<Option<FileLock>> {
        let lock = self.read_lock()?;
        // Inspection must never present a partially committed config/ledger
        // pair as a settled snapshot.  The shared lock prevents writers that
        // use this module from changing the state while this check and the
        // subsequent reads run.
        ensure_snapshot_settled(self)?;
        Ok(lock)
    }

    fn read_lock(&self) -> Result<Option<FileLock>> {
        let parent_lock = reopen_dir(&self.dir)?;
        lock_with_timeout(&parent_lock, false)?;
        let exchange = match self.open_relative_dir(KEY_EXCHANGE_DIR) {
            Ok(directory) => directory,
            Err(KeyManagerError::Io(error)) if error.kind() == io::ErrorKind::NotFound => {
                return Ok(Some(FileLock {
                    file: parent_lock,
                    parent: None,
                }));
            }
            Err(error) => return Err(error),
        };
        let mut options = OpenOptions::new();
        options.read(true).follow(FollowSymlinks::No);
        let cap_file = match exchange.open_with("update.lock", &options) {
            Ok(file) => file,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                return Ok(Some(FileLock {
                    file: parent_lock,
                    parent: None,
                }));
            }
            Err(error) => return Err(KeyManagerError::Io(error)),
        };
        let file = cap_file.into_std();
        validate_open_file(
            &file,
            self.paths.expected_uid,
            self.paths.expected_gid,
            0o600,
        )?;
        lock_with_timeout(&file, false)?;
        Ok(Some(FileLock {
            file,
            parent: Some(parent_lock),
        }))
    }

    fn read_optional(&self, relative: &str) -> Result<Option<Zeroizing<Vec<u8>>>> {
        let parent_dir = match self.open_relative_dir(parent_relative(relative)) {
            Ok(directory) => directory,
            Err(KeyManagerError::Io(error)) if error.kind() == io::ErrorKind::NotFound => {
                return Ok(None);
            }
            Err(error) => return Err(error),
        };
        let name = file_name(relative)?;
        let metadata = match parent_dir.symlink_metadata(name) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(KeyManagerError::Io(error)),
        };
        if !metadata.is_file() || metadata.nlink() != 1 {
            return Err(KeyManagerError::UnsafePath);
        }
        let mut options = OpenOptions::new();
        options.read(true).follow(FollowSymlinks::No);
        let mut file = parent_dir
            .open_with(name, &options)
            .map_err(KeyManagerError::Io)?
            .into_std();
        validate_open_file(
            &file,
            self.paths.expected_uid,
            self.paths.expected_gid,
            0o600,
        )?;
        let mut bytes = Zeroizing::new(Vec::with_capacity(MAX_STATE_FILE_BYTES + 1));
        let max_read = u64::try_from(MAX_STATE_FILE_BYTES)
            .map_err(|_| KeyManagerError::InvalidLedger)?
            .saturating_add(1);
        (&mut file)
            .take(max_read)
            .read_to_end(&mut bytes)
            .map_err(KeyManagerError::Io)?;
        if bytes.len() > MAX_STATE_FILE_BYTES {
            return Err(KeyManagerError::InvalidLedger);
        }
        Ok(Some(bytes))
    }

    fn read_required(&self, relative: &str) -> Result<Zeroizing<Vec<u8>>> {
        self.read_optional(relative)?
            .ok_or(KeyManagerError::InvalidLedger)
    }

    fn remove_if_present(&self, relative: &str) -> Result<()> {
        let parent_dir = self.open_relative_dir(parent_relative(relative))?;
        let name = file_name(relative)?;
        match parent_dir.symlink_metadata(name) {
            Ok(metadata) => {
                if !metadata.is_file() || metadata.nlink() != 1 {
                    return Err(KeyManagerError::UnsafePath);
                }
                parent_dir.remove_file(name).map_err(KeyManagerError::Io)?;
                sync_dir(&parent_dir)
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(KeyManagerError::Io(error)),
        }
    }

    fn write_new(&self, relative: &str, bytes: &[u8]) -> Result<()> {
        let parent = parent_relative(relative);
        let parent_dir = self.open_relative_dir(parent)?;
        let name = file_name(relative)?;
        let mut options = OpenOptions::new();
        options
            .write(true)
            .create_new(true)
            .mode(0o600)
            .follow(FollowSymlinks::No)
            .sync(true);
        let mut file = parent_dir
            .open_with(name, &options)
            .map_err(KeyManagerError::Io)?
            .into_std();
        file.write_all(bytes).map_err(KeyManagerError::Io)?;
        file.sync_all().map_err(KeyManagerError::Io)?;
        validate_open_file(
            &file,
            self.paths.expected_uid,
            self.paths.expected_gid,
            0o600,
        )?;
        sync_dir(&parent_dir)?;
        Ok(())
    }

    fn rename(&self, from: &str, to: &str) -> Result<()> {
        let from_parent = parent_relative(from);
        let to_parent = parent_relative(to);
        let from_dir = self.open_relative_dir(from_parent)?;
        let to_dir = self.open_relative_dir(to_parent)?;
        from_dir
            .rename(file_name(from)?, &to_dir, file_name(to)?)
            .map_err(KeyManagerError::Io)?;
        sync_dir(&from_dir)?;
        sync_dir(&to_dir)
    }
}

struct FileLock {
    file: File,
    parent: Option<File>,
}

impl Drop for FileLock {
    fn drop(&mut self) {
        let _ = self.file.unlock();
        if let Some(parent) = &self.parent {
            let _ = parent.unlock();
        }
    }
}

fn lock_with_timeout(file: &File, exclusive: bool) -> Result<()> {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let result = if exclusive {
            file.try_lock()
        } else {
            file.try_lock_shared()
        };
        match result {
            Ok(()) => return Ok(()),
            Err(std::fs::TryLockError::WouldBlock) => {
                if Instant::now() >= deadline {
                    return Err(KeyManagerError::Busy);
                }
                thread::sleep(Duration::from_millis(25));
            }
            Err(std::fs::TryLockError::Error(error)) => return Err(KeyManagerError::Io(error)),
        }
    }
}

fn reopen_dir(directory: &Dir) -> Result<File> {
    let mut options = OpenOptions::new();
    options.read(true).follow(FollowSymlinks::No);
    let file = directory
        .open_with(".", &options)
        .map_err(KeyManagerError::Io)?
        .into_std();
    if !file.metadata().map_err(KeyManagerError::Io)?.is_dir() {
        return Err(KeyManagerError::UnsafePath);
    }
    Ok(file)
}

fn sync_dir(directory: &Dir) -> Result<()> {
    reopen_dir(directory)?
        .sync_all()
        .map_err(KeyManagerError::Io)
}

fn open_absolute_dir_nofollow(path: &Path) -> Result<Dir> {
    if !path.is_absolute() {
        return Err(KeyManagerError::UnsafePath);
    }
    let mut directory =
        Dir::open_ambient_dir("/", ambient_authority()).map_err(KeyManagerError::Io)?;
    for component in path.components() {
        match component {
            Component::RootDir | Component::CurDir => {}
            Component::Normal(name) => {
                directory = directory
                    .open_dir_nofollow(name)
                    .map_err(KeyManagerError::Io)?;
            }
            Component::Prefix(_) | Component::ParentDir => {
                return Err(KeyManagerError::UnsafePath);
            }
        }
    }
    Ok(directory)
}

fn parent_relative(relative: &str) -> &str {
    relative
        .rsplit_once('/')
        .map(|(parent, _)| parent)
        .unwrap_or("")
}

fn file_name(relative: &str) -> Result<&str> {
    let name = relative
        .rsplit_once('/')
        .map(|(_, name)| name)
        .unwrap_or(relative);
    if name.is_empty() || name == "." || name == ".." {
        return Err(KeyManagerError::UnsafePath);
    }
    Ok(name)
}

fn validate_tenant_name(name: &str) -> Result<()> {
    if name.is_empty()
        || name.len() > 64
        || !name
            .bytes()
            .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-')
        || name.starts_with('-')
        || name.ends_with('-')
    {
        return Err(KeyManagerError::InvalidTenant);
    }
    Ok(())
}

fn validate_scope_id(scope_id: &str) -> Result<()> {
    if scope_id.len() != 32
        || scope_id.bytes().all(|byte| byte == b'0')
        || !scope_id
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
    {
        return Err(KeyManagerError::InvalidScope);
    }
    Ok(())
}

fn validate_contact_name(name: &str) -> Result<()> {
    if name.is_empty()
        || name.len() > 128
        || name
            .chars()
            .any(|ch| ch.is_control() || ch == '/' || ch == '\\' || ch == '\n' || ch == '\r')
    {
        return Err(KeyManagerError::InvalidContact);
    }
    Ok(())
}

fn validate_open_directory(
    directory: &Dir,
    expected_uid: Option<u32>,
    expected_gid: Option<u32>,
) -> Result<()> {
    let metadata = directory.dir_metadata().map_err(KeyManagerError::Io)?;
    if !metadata.is_dir() {
        return Err(KeyManagerError::UnsafePath);
    }
    #[cfg(unix)]
    {
        use cap_std::fs::MetadataExt as CapMetadataExt;
        if CapMetadataExt::mode(&metadata) & 0o7777 != 0o700
            || expected_uid.is_some_and(|uid| CapMetadataExt::uid(&metadata) != uid)
            || expected_gid.is_some_and(|gid| CapMetadataExt::gid(&metadata) != gid)
        {
            return Err(KeyManagerError::UnsafePath);
        }
    }
    Ok(())
}

fn validate_open_file(
    file: &File,
    expected_uid: Option<u32>,
    expected_gid: Option<u32>,
    mode: u32,
) -> Result<()> {
    let metadata = file.metadata().map_err(KeyManagerError::Io)?;
    if !metadata.is_file() || metadata.nlink() != 1 {
        return Err(KeyManagerError::UnsafePath);
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if metadata.mode() & 0o7777 != mode
            || expected_uid.is_some_and(|uid| metadata.uid() != uid)
            || expected_gid.is_some_and(|gid| metadata.gid() != gid)
        {
            return Err(KeyManagerError::UnsafePath);
        }
    }
    Ok(())
}

struct SensitiveToml {
    table: Table,
}

impl Drop for SensitiveToml {
    fn drop(&mut self) {
        zeroize_table(&mut self.table);
    }
}

fn zeroize_table(table: &mut Table) {
    let values = std::mem::take(table);
    for (mut key, mut value) in values {
        key.zeroize();
        zeroize_value(&mut value);
    }
}

fn zeroize_value(value: &mut Value) {
    match value {
        Value::String(value) => value.zeroize(),
        Value::Array(values) => {
            for value in values {
                zeroize_value(value);
            }
        }
        Value::Table(table) => zeroize_table(table),
        Value::Integer(_) | Value::Float(_) | Value::Boolean(_) | Value::Datetime(_) => {}
    }
}

fn parse_document(bytes: &[u8]) -> Result<SensitiveToml> {
    let text = std::str::from_utf8(bytes).map_err(|_| KeyManagerError::InvalidToml)?;
    let table = toml::from_str::<Table>(text).map_err(|_| KeyManagerError::InvalidToml)?;
    Ok(SensitiveToml { table })
}

fn serialize_table(table: &Table) -> Result<Zeroizing<Vec<u8>>> {
    let rendered = toml::to_string(table).map_err(|_| KeyManagerError::InvalidToml)?;
    Ok(Zeroizing::new(rendered.into_bytes()))
}

fn merge_missing(existing: Table, generated: &mut Table) {
    for (key, mut old_value) in existing {
        match generated.get_mut(&key) {
            Some(Value::Table(new_table)) => match old_value {
                Value::Table(old_table) => merge_missing(old_table, new_table),
                mut other => zeroize_value(&mut other),
            },
            Some(_) => zeroize_value(&mut old_value),
            None => {
                generated.insert(key, old_value);
            }
        }
    }
}

fn render_contact_preserving(
    existing: Option<&[u8]>,
    baseline: &[u8],
) -> Result<Zeroizing<Vec<u8>>> {
    let mut generated = parse_document(baseline)?;
    if let Some(existing_bytes) = existing {
        let mut old = parse_document(existing_bytes)?;
        let contacts = old.table.remove("contact");
        let old_table = std::mem::take(&mut old.table);
        merge_missing(old_table, &mut generated.table);
        if let Some(contacts) = contacts {
            generated.table.insert("contact".to_owned(), contacts);
        }
    }
    validate_document(&generated.table)?;
    let rendered = serialize_table(&generated.table)?;
    let check = parse_document(&rendered)?;
    validate_document(&check.table)?;
    validate_contact_uniqueness(&rendered)?;
    Ok(rendered)
}

fn validate_document(document: &Table) -> Result<()> {
    let Some(contact_item) = document.get("contact") else {
        return Ok(());
    };
    let contacts = contact_item
        .as_table()
        .ok_or(KeyManagerError::InvalidToml)?;
    let mut normalized = HashSet::new();
    for (name, contact_item) in contacts {
        validate_contact_name(name)?;
        if !normalized.insert(name.to_lowercase()) {
            return Err(KeyManagerError::InvalidContact);
        }
        let contact = contact_item
            .as_table()
            .ok_or(KeyManagerError::InvalidToml)?;
        require_contact_string(contact, "dm_chacha_public")?;
        require_contact_string(contact, "my_dm_chacha_secret")?;
    }
    Ok(())
}

fn require_contact_string<'a>(contact: &'a Table, field: &str) -> Result<&'a str> {
    contact
        .get(field)
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
        .ok_or(KeyManagerError::InvalidToml)
}

fn sha256(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    format!("sha256:{digest:x}")
}

fn public_fingerprint(encoded: &str) -> Result<String> {
    let decoded = bs58::decode(encoded)
        .into_vec()
        .map_err(|_| KeyManagerError::InvalidPublicKey)?;
    if decoded.len() != 32
        || decoded.iter().all(|byte| *byte == 0)
        || bs58::encode(&decoded).into_string() != encoded
    {
        return Err(KeyManagerError::InvalidPublicKey);
    }
    Ok(sha256(&decoded))
}

#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct PublicFingerprint(String);

impl PublicFingerprint {
    pub fn parse(value: &str) -> Result<Self> {
        if !valid_hash(value) {
            return Err(KeyManagerError::InvalidPublicKey);
        }
        Ok(Self(value.to_owned()))
    }

    pub fn from_encoded_public_key(encoded: &str) -> Result<Self> {
        Ok(Self(public_fingerprint(encoded)?))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

fn private_key_bytes(encoded: &str) -> Result<Zeroizing<Vec<u8>>> {
    let decoded = Zeroizing::new(
        bs58::decode(encoded)
            .into_vec()
            .map_err(|_| KeyManagerError::InvalidToml)?,
    );
    let canonical = Zeroizing::new(bs58::encode(decoded.as_slice()).into_string());
    if decoded.len() != 32 || decoded.iter().all(|byte| *byte == 0) || canonical.as_str() != encoded
    {
        return Err(KeyManagerError::InvalidToml);
    }
    Ok(decoded)
}

#[derive(Debug)]
struct ParsedContact {
    summary: ContactSummary,
    private_equality_tag: [u8; 32],
}

fn collect_contacts(config: &[u8], equality_key: &[u8; 32]) -> Result<Vec<ParsedContact>> {
    let document = parse_document(config)?;
    validate_document(&document.table)?;
    let Some(contact_item) = document.table.get("contact") else {
        return Ok(Vec::new());
    };
    let contacts = contact_item
        .as_table()
        .ok_or(KeyManagerError::InvalidToml)?;
    let mut parsed = Vec::with_capacity(contacts.len());
    for (name, item) in contacts.iter() {
        let contact = item.as_table().ok_or(KeyManagerError::InvalidToml)?;
        let peer_public = require_contact_string(contact, "dm_chacha_public")?;
        let private = require_contact_string(contact, "my_dm_chacha_secret")?;
        let private = private_key_bytes(private)?;
        let mut mac = Hmac::<Sha256>::new_from_slice(equality_key)
            .map_err(|_| KeyManagerError::InvalidToml)?;
        mac.update(&private);
        let private_equality_tag: [u8; 32] = mac.finalize().into_bytes().into();
        parsed.push(ParsedContact {
            summary: ContactSummary {
                name: name.to_owned(),
                peer_fingerprint: public_fingerprint(peer_public)?,
                state: "legacy-unmanaged".to_owned(),
            },
            private_equality_tag,
        });
    }
    Ok(parsed)
}

fn duplicate_peer_fingerprints(contacts: &[ParsedContact]) -> HashSet<String> {
    let mut seen = HashSet::new();
    let mut duplicates = HashSet::new();
    for contact in contacts {
        if !seen.insert(contact.summary.peer_fingerprint.clone()) {
            duplicates.insert(contact.summary.peer_fingerprint.clone());
        }
    }
    duplicates
}

fn validate_contact_uniqueness(config: &[u8]) -> Result<()> {
    let equality_key = private_equality_key();
    let contacts = collect_contacts(config, &equality_key)?;
    if !reused_private_tags(&contacts).is_empty()
        || !duplicate_peer_fingerprints(&contacts).is_empty()
    {
        return Err(KeyManagerError::ContactConflict);
    }
    Ok(())
}

pub fn inspect_contacts(
    paths: &TenantPaths,
    expected_scope_id: Option<&str>,
) -> Result<Vec<ContactSummary>> {
    if let Some(scope_id) = expected_scope_id {
        validate_scope_id(scope_id)?;
    }
    let workspace = Workspace::open_read_only(paths.clone())?;
    let _snapshot = workspace.read_snapshot()?;
    let config = workspace
        .read_optional(CONFIG_FILE)?
        .ok_or(KeyManagerError::InvalidToml)?;
    let equality_key = private_equality_key();
    let mut contacts = collect_contacts(&config, &equality_key)?;
    let ledger = match workspace.read_optional(LEDGER_FILE)? {
        Some(bytes) => {
            let scope_id = expected_scope_id.ok_or(KeyManagerError::ScopeConflict)?;
            Some(parse_ledger(&bytes, scope_id)?)
        }
        None => None,
    };
    if let Some(ledger) = ledger {
        for contact in &mut contacts {
            let Some(entry) = ledger.contacts.get(&contact.summary.name) else {
                continue;
            };
            if entry.peer_fingerprint != contact.summary.peer_fingerprint {
                return Err(KeyManagerError::ContactConflict);
            }
            contact.summary.state.clone_from(&entry.state);
        }
    }
    Ok(contacts
        .into_iter()
        .map(|contact| contact.summary)
        .collect())
}

pub fn doctor_contacts(
    paths: &TenantPaths,
    expected_scope_id: Option<&str>,
) -> Result<DoctorReport> {
    if let Some(scope_id) = expected_scope_id {
        validate_scope_id(scope_id)?;
    }
    let workspace = Workspace::open_read_only(paths.clone())?;
    let _snapshot = workspace.read_snapshot()?;
    let config = workspace
        .read_optional(CONFIG_FILE)?
        .ok_or(KeyManagerError::InvalidToml)?;
    let equality_key = private_equality_key();
    let parsed = collect_contacts(&config, &equality_key)?;
    let mut contacts = parsed
        .iter()
        .map(|contact| contact.summary.clone())
        .collect::<Vec<_>>();
    let mut issues = Vec::new();

    let ledger = match workspace.read_optional(LEDGER_FILE)? {
        Some(bytes) => {
            let scope_id = expected_scope_id.ok_or(KeyManagerError::ScopeConflict)?;
            Some(parse_ledger(&bytes, scope_id)?)
        }
        None => None,
    };
    if let Some(ledger) = &ledger {
        for contact in &mut contacts {
            match ledger.contacts.get(&contact.name) {
                Some(entry) if entry.peer_fingerprint == contact.peer_fingerprint => {
                    contact.state.clone_from(&entry.state);
                }
                Some(_) => issues.push(DoctorIssue {
                    code: "ledger-fingerprint-mismatch".to_owned(),
                    contacts: vec![contact.name.clone()],
                }),
                None => issues.push(DoctorIssue {
                    code: "ledger-entry-missing".to_owned(),
                    contacts: vec![contact.name.clone()],
                }),
            }
        }
        let config_names = contacts
            .iter()
            .map(|contact| contact.name.as_str())
            .collect::<HashSet<_>>();
        for name in ledger.contacts.keys() {
            if !config_names.contains(name.as_str()) {
                issues.push(DoctorIssue {
                    code: "ledger-entry-orphan".to_owned(),
                    contacts: vec![name.clone()],
                });
            }
        }
    } else if !contacts.is_empty() {
        issues.push(DoctorIssue {
            code: "ledger-missing".to_owned(),
            contacts: contacts
                .iter()
                .map(|contact| contact.name.clone())
                .collect(),
        });
    }

    if !reused_private_tags(&parsed).is_empty() {
        issues.push(DoctorIssue {
            code: "private-key-reuse".to_owned(),
            contacts: parsed
                .iter()
                .map(|contact| contact.summary.name.clone())
                .collect(),
        });
    }
    if !duplicate_peer_fingerprints(&parsed).is_empty() {
        issues.push(DoctorIssue {
            code: "peer-key-reuse".to_owned(),
            contacts: parsed
                .iter()
                .map(|contact| contact.summary.name.clone())
                .collect(),
        });
    }

    let document = parse_document(&config)?;
    if let Some(Value::Table(contact_table)) = document.table.get("contact") {
        for (name, value) in contact_table {
            let Some(contact) = value.as_table() else {
                continue;
            };
            let unknown = contact
                .keys()
                .filter(|field| *field != "dm_chacha_public" && *field != "my_dm_chacha_secret")
                .cloned()
                .collect::<Vec<_>>();
            if !unknown.is_empty() {
                issues.push(DoctorIssue {
                    code: "unknown-contact-fields".to_owned(),
                    contacts: vec![format!("{name}:{}", unknown.join(","))],
                });
            }
        }
    }

    for relative in [CANDIDATES_DIR, TRANSACTIONS_DIR, PENDING_DIR, ROLLBACK_DIR] {
        if workspace.optional_directory_is_nonempty(relative)? == Some(true) {
            issues.push(DoctorIssue {
                code: "transactional-state-present".to_owned(),
                contacts: vec![relative.to_owned()],
            });
        }
    }
    issues.sort_by(|left, right| left.code.cmp(&right.code));
    Ok(DoctorReport { contacts, issues })
}

fn empty_ledger(scope_id: &str) -> Ledger {
    Ledger {
        schema: LEDGER_SCHEMA.to_owned(),
        scope_id: scope_id.to_owned(),
        contacts: BTreeMap::new(),
        consumed_exchange_ids: BTreeMap::new(),
    }
}

fn parse_ledger(bytes: &[u8], scope_id: &str) -> Result<Ledger> {
    let ledger = parse_ledger_unscoped(bytes)?;
    if ledger.scope_id != scope_id {
        return Err(KeyManagerError::ScopeConflict);
    }
    Ok(ledger)
}

fn parse_ledger_unscoped(bytes: &[u8]) -> Result<Ledger> {
    let ledger: Ledger =
        serde_json::from_slice(bytes).map_err(|_| KeyManagerError::InvalidLedger)?;
    validate_ledger(&ledger)?;
    Ok(ledger)
}

// Structural validation: what a ledger must satisfy to be readable at all.
//
// Stage B writes `LocallyActivated` and `RolledBack`, and an in-flight
// activation keeps the `Installed` name while recording its bounded rollback
// snapshot, so the stage-owned columns can no longer be required empty here.
// Whether a contact may travel in a migration bundle is a separate question
// answered by `ledger_contact_permits_migration`, which still requires both a
// settled state name and empty stage columns.
fn validate_ledger_contact_structure(contact: &LedgerContact) -> Result<()> {
    if !ledger_contact_state_is_writable(contact.state.as_str())
        || !valid_hash(&contact.peer_fingerprint)
        || contact.activation_deadline < 0
        || contact.rollback_tx_id.is_empty() != contact.rollback_contact_toml_hash.is_empty()
        || (!contact.rollback_tx_id.is_empty()
            && (validate_transaction_id(&contact.rollback_tx_id).is_err()
                || !valid_hash(&contact.rollback_contact_toml_hash)))
        // No implemented path writes these three columns, so a ledger claiming
        // one stays unreadable rather than merely unexportable.
        || !contact.pending_offer_id.is_empty()
        || contact.compromised
        || contact.revocation_generation != 0
    {
        return Err(KeyManagerError::InvalidLedger);
    }
    Ok(())
}

fn validate_ledger(ledger: &Ledger) -> Result<()> {
    if ledger.schema != LEDGER_SCHEMA || validate_scope_id(&ledger.scope_id).is_err() {
        return Err(KeyManagerError::InvalidLedger);
    }
    let mut contact_ids = HashSet::new();
    let mut local_fingerprints = HashSet::new();
    let mut peer_fingerprints = HashSet::new();
    for (name, contact) in &ledger.contacts {
        validate_contact_name(name).map_err(|_| KeyManagerError::InvalidLedger)?;
        validate_ledger_contact_structure(contact)?;
        if contact.state.starts_with("legacy-") {
            if contact.generation != 0
                || !contact.contact_id.is_empty()
                || !contact.local_fingerprint.is_empty()
            {
                return Err(KeyManagerError::InvalidLedger);
            }
        } else if contact.generation == 0
            || validate_offer_id(&contact.contact_id).is_err()
            || !valid_hash(&contact.local_fingerprint)
            || !contact_ids.insert(contact.contact_id.clone())
            || !local_fingerprints.insert(contact.local_fingerprint.clone())
        {
            return Err(KeyManagerError::InvalidLedger);
        }
        if !peer_fingerprints.insert(contact.peer_fingerprint.clone()) {
            return Err(KeyManagerError::InvalidLedger);
        }
    }
    for (exchange_id, tombstone) in &ledger.consumed_exchange_ids {
        validate_offer_id(exchange_id).map_err(|_| KeyManagerError::InvalidLedger)?;
        validate_offer_id(&tombstone.contact_id).map_err(|_| KeyManagerError::InvalidLedger)?;
        validate_contact_name(&tombstone.contact_name)
            .map_err(|_| KeyManagerError::InvalidLedger)?;
        if !matches!(
            tombstone.state.as_str(),
            "Cancelled" | "Expired" | "Installed"
        ) || tombstone.expires_at <= tombstone.created_at
            || (tombstone.state == "Installed" && !valid_hash(&tombstone.peer_fingerprint))
            || (!tombstone.peer_fingerprint.is_empty() && !valid_hash(&tombstone.peer_fingerprint))
            || (!tombstone.local_fingerprint.is_empty()
                && !valid_hash(&tombstone.local_fingerprint))
            || (!tombstone.local_offer_id.is_empty()
                && validate_offer_id(&tombstone.local_offer_id).is_err())
            || (!tombstone.peer_offer_id.is_empty()
                && validate_offer_id(&tombstone.peer_offer_id).is_err())
            || (!tombstone.peer_contact_id.is_empty()
                && validate_offer_id(&tombstone.peer_contact_id).is_err())
            || (!tombstone.transcript.is_empty() && !valid_hash(&tombstone.transcript))
        {
            return Err(KeyManagerError::InvalidLedger);
        }
    }
    Ok(())
}

fn ledger_bytes(ledger: &Ledger) -> Result<Vec<u8>> {
    let mut bytes =
        serde_json::to_vec_pretty(ledger).map_err(|_| KeyManagerError::InvalidLedger)?;
    bytes.push(b'\n');
    Ok(bytes)
}

fn validate_state_directory(workspace: &Workspace, relative: &str) -> Result<()> {
    match workspace.open_relative_dir(relative) {
        Ok(directory) => {
            let mut entries = directory.read_dir(".").map_err(KeyManagerError::Io)?;
            if entries
                .next()
                .transpose()
                .map_err(KeyManagerError::Io)?
                .is_some()
            {
                return Err(KeyManagerError::RecoveryRequired);
            }
            Ok(())
        }
        Err(KeyManagerError::Io(error)) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error),
    }
}

fn ensure_migration_settled(workspace: &Workspace) -> Result<()> {
    ensure_snapshot_settled(workspace)?;
    ensure_pending_directory_settled(workspace)?;
    ensure_ledger_contacts_settled(workspace)?;
    Ok(())
}

// An in-flight Stage B activation keeps the `Installed` state name while its
// bounded rollback snapshot is retained, so the state name alone no longer
// proves the contact is settled. Fail closed for the whole transition window,
// not just for the states it writes.
fn ensure_ledger_contacts_settled(workspace: &Workspace) -> Result<()> {
    let Some(bytes) = workspace.read_optional(LEDGER_FILE)? else {
        return Ok(());
    };
    let ledger = parse_ledger_unscoped(&bytes)?;
    if ledger_contacts_permit_migration(&ledger) {
        return Ok(());
    }
    Err(KeyManagerError::RecoveryRequired)
}

// A pending directory holding only records whose Stage A exchange already
// reached its terminal state is settled migration state. Such a record is
// never exported (export carries contacts_toml + the ledger, never
// key-exchange/pending) and the source keeps its own copy, so a completed
// Stage A exchange must not wedge upgrade, export, baseline rewrite, or
// adoption. Everything else in the directory — a live exchange, a record that
// merely claims `Installed`, an unreadable or oversized file, a ledger that no
// longer reserves the exchange — keeps the pre-existing RecoveryRequired gate.
fn ensure_pending_directory_settled(workspace: &Workspace) -> Result<()> {
    let names = match workspace.open_relative_dir(PENDING_DIR) {
        Ok(_) => secure_directory_files(workspace, PENDING_DIR)?,
        Err(KeyManagerError::Io(error)) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error),
    };
    if names.is_empty() {
        return Ok(());
    }
    let scope_id = pending_scope_id(workspace)?;
    let Some(ledger_bytes) = workspace.read_optional(LEDGER_FILE)? else {
        return Err(KeyManagerError::RecoveryRequired);
    };
    let ledger = parse_ledger(&ledger_bytes, &scope_id)?;
    for name in names {
        let offer_id = name
            .strip_suffix(".json")
            .ok_or(KeyManagerError::RecoveryRequired)?;
        let secret = read_pending_secret(workspace, offer_id, &scope_id)
            .map_err(|_| KeyManagerError::RecoveryRequired)?;
        if !installed_pending_record_is_settled(workspace, &secret, &ledger)? {
            return Err(KeyManagerError::RecoveryRequired);
        }
    }
    Ok(())
}

// An `Installed` record is settled only when its durable reservation and the
// active config both prove the exchange reached its terminal state.
fn installed_pending_record_is_settled(
    workspace: &Workspace,
    secret: &SecretExchange,
    ledger: &Ledger,
) -> Result<bool> {
    if secret.state != ExchangeState::Installed.as_str()
        || !installed_reservation_matches(secret, ledger)?
    {
        return Ok(false);
    }
    let Some(peer) = validate_pending_peer(secret)? else {
        return Ok(false);
    };
    installed_contact_matches(workspace, secret, &peer, ledger)
}

// Stage A writes the scope id into every pending record, so a readable record
// is the authoritative source for it. Falling back to the ledger keeps the
// settled path working for a tree whose ledger is the only scope carrier.
fn pending_scope_id(workspace: &Workspace) -> Result<String> {
    if let Some(bytes) = workspace.read_optional(LEDGER_FILE)?
        && let Ok(ledger) = parse_ledger_unscoped(&bytes)
    {
        return Ok(ledger.scope_id);
    }
    let name = secure_directory_files(workspace, PENDING_DIR)?
        .into_iter()
        .next()
        .ok_or(KeyManagerError::RecoveryRequired)?;
    let offer_id = name
        .strip_suffix(".json")
        .ok_or(KeyManagerError::RecoveryRequired)?;
    let path = format!("{PENDING_DIR}/{offer_id}.json");
    let bytes = workspace.read_required(&path)?;
    let secret: SecretExchange =
        serde_json::from_slice(&bytes).map_err(|_| KeyManagerError::InvalidExchangeArtifact)?;
    validate_scope_id(&secret.scope_id).map_err(|_| KeyManagerError::RecoveryRequired)?;
    Ok(secret.scope_id)
}

fn ensure_snapshot_settled(workspace: &Workspace) -> Result<()> {
    for relative in [CANDIDATES_DIR, TRANSACTIONS_DIR, ROLLBACK_DIR] {
        validate_state_directory(workspace, relative)?;
    }
    for relative in [
        STAGED_MIGRATION_FILE,
        MIGRATION_FILE_NEXT,
        STAGED_MIGRATION_FILE_NEXT,
    ] {
        if workspace.read_optional(relative)?.is_some() {
            return Err(KeyManagerError::RecoveryRequired);
        }
    }
    Ok(())
}

fn ensure_migration_directories_settled(workspace: &Workspace) -> Result<()> {
    for relative in [CANDIDATES_DIR, TRANSACTIONS_DIR, PENDING_DIR, ROLLBACK_DIR] {
        validate_state_directory(workspace, relative)?;
    }
    Ok(())
}

fn contacts_toml(config: &[u8]) -> Result<SecretString> {
    let mut document = parse_document(config)?;
    validate_document(&document.table)?;
    let mut contact_document = SensitiveToml {
        table: Table::new(),
    };
    if let Some(contact) = document.table.remove("contact") {
        contact_document.table.insert("contact".to_owned(), contact);
    }
    let rendered =
        toml::to_string(&contact_document.table).map_err(|_| KeyManagerError::InvalidToml)?;
    let parsed = parse_document(rendered.as_bytes())?;
    validate_document(&parsed.table)?;
    enforce_migration_contact_limit(&parsed.table)?;
    let equality_key = [0_u8; 32];
    collect_contacts(rendered.as_bytes(), &equality_key)?;
    Ok(rendered.into())
}

fn validate_manifest_ledger(
    config: &[u8],
    ledger: &Ledger,
    require_legacy_state: bool,
) -> Result<()> {
    validate_ledger(ledger)?;
    let contacts = collect_contacts(config, &[0_u8; 32])?;
    if ledger.contacts.len() != contacts.len() {
        return Err(KeyManagerError::ContactConflict);
    }
    for contact in contacts {
        let Some(entry) = ledger.contacts.get(&contact.summary.name) else {
            return Err(KeyManagerError::ContactConflict);
        };
        if entry.peer_fingerprint != contact.summary.peer_fingerprint {
            return Err(KeyManagerError::ContactConflict);
        }
        if require_legacy_state
            && !matches!(
                entry.state.as_str(),
                "legacy-active" | "legacy-noncompliant"
            )
        {
            return Err(KeyManagerError::ContactConflict);
        }
    }
    Ok(())
}

// A rollback reverts exactly one contact against the configuration as it
// stands when the decision is made, so every other contact must still agree
// with the ledger. BJC-1: restoring a whole-file snapshot silently dropped an
// intervening install while its ledger entry stayed settled.
//
// The invariant runs in both directions: every configured contact must have a
// ledger entry with a matching peer fingerprint, and every ledger contact must
// still be configured unless it is a rolled-back one, which a failed
// activation removes from the active config by design.
fn contacts_agree_with_ledger(config: &[u8], ledger: &Ledger) -> Result<()> {
    let contacts = collect_contacts(config, &[0_u8; 32])?;
    for contact in &contacts {
        let Some(entry) = ledger.contacts.get(&contact.summary.name) else {
            return Err(KeyManagerError::ContactConflict);
        };
        if entry.peer_fingerprint != contact.summary.peer_fingerprint {
            return Err(KeyManagerError::ContactConflict);
        }
    }
    for (name, entry) in &ledger.contacts {
        if entry.state == ExchangeState::RolledBack.as_str() {
            continue;
        }
        if !contacts.iter().any(|contact| contact.summary.name == *name) {
            return Err(KeyManagerError::ContactConflict);
        }
    }
    Ok(())
}

// Baseline regeneration must not make explicit adoption a prerequisite for
// every future patch.  A ledger entry is authoritative once present, while a
// contact absent from the ledger is still a legacy contact awaiting adoption.
fn validate_baseline_ledger(config: &[u8], ledger: &Ledger) -> Result<()> {
    validate_ledger(ledger)?;
    let contacts = collect_contacts(config, &[0_u8; 32])?;
    let by_name = contacts
        .into_iter()
        .map(|contact| (contact.summary.name, contact.summary.peer_fingerprint))
        .collect::<HashMap<_, _>>();
    for (name, entry) in &ledger.contacts {
        let Some(fingerprint) = by_name.get(name) else {
            return Err(KeyManagerError::ContactConflict);
        };
        if fingerprint != &entry.peer_fingerprint {
            return Err(KeyManagerError::ContactConflict);
        }
    }
    Ok(())
}

fn parse_migration_contacts(value: &str) -> Result<SensitiveToml> {
    let document = parse_document(value.as_bytes()).map_err(|_| KeyManagerError::InvalidLedger)?;
    if document.table.iter().any(|(key, _)| key != "contact") {
        return Err(KeyManagerError::InvalidLedger);
    }
    validate_document(&document.table).map_err(|_| KeyManagerError::InvalidLedger)?;
    enforce_migration_contact_limit(&document.table).map_err(|_| KeyManagerError::InvalidLedger)?;
    let equality_key = [0_u8; 32];
    collect_contacts(value.as_bytes(), &equality_key)
        .map_err(|_| KeyManagerError::InvalidLedger)?;
    validate_contact_uniqueness(value.as_bytes()).map_err(|_| KeyManagerError::InvalidLedger)?;
    Ok(document)
}

fn enforce_migration_contact_limit(document: &Table) -> Result<()> {
    let count = document
        .get("contact")
        .and_then(Value::as_table)
        .map_or(0, Table::len);
    if count > MAX_MIGRATION_CONTACTS {
        return Err(KeyManagerError::InvalidLedger);
    }
    Ok(())
}

fn migration_bytes(manifest: &MigrationManifest) -> Result<Zeroizing<Vec<u8>>> {
    let mut bytes =
        serde_json::to_vec_pretty(manifest).map_err(|_| KeyManagerError::InvalidLedger)?;
    bytes.push(b'\n');
    if bytes.len() > MAX_MIGRATION_BYTES {
        bytes.zeroize();
        return Err(KeyManagerError::InvalidLedger);
    }
    Ok(Zeroizing::new(bytes))
}

fn parse_migration_manifest(
    bytes: &[u8],
    attestation: &CompatibilityAttestation,
) -> Result<MigrationManifest> {
    if bytes.len() > MAX_MIGRATION_BYTES {
        return Err(KeyManagerError::InvalidLedger);
    }
    let manifest: MigrationManifest =
        serde_json::from_slice(bytes).map_err(|_| KeyManagerError::InvalidLedger)?;
    if manifest.schema != MIGRATION_SCHEMA {
        return Err(KeyManagerError::InvalidLedger);
    }
    let manifest_attestation = CompatibilityAttestation::new(
        &manifest.generator_profile,
        &manifest.binary_sha256,
        &manifest.key_format,
        &manifest.source_revision,
    )?;
    if &manifest_attestation != attestation {
        return Err(KeyManagerError::InvalidCompatibility);
    }
    validate_scope_id(&manifest.scope_id).map_err(|_| KeyManagerError::InvalidLedger)?;
    let contacts_toml = manifest.contacts_toml.expose_secret();
    let _contacts = parse_migration_contacts(contacts_toml)?;
    if sha256(contacts_toml.as_bytes()) != manifest.contacts_hash {
        return Err(KeyManagerError::InvalidLedger);
    }
    let ledger_bytes = ledger_bytes(&manifest.ledger)?;
    if sha256(&ledger_bytes) != manifest.ledger_hash {
        return Err(KeyManagerError::InvalidLedger);
    }
    validate_ledger(&manifest.ledger).map_err(|_| KeyManagerError::InvalidLedger)?;
    if manifest.ledger.scope_id != manifest.scope_id {
        return Err(KeyManagerError::InvalidLedger);
    }
    // BJC-4: the incoming side must apply the same settlement rule the
    // outgoing side does. A readable ledger is not a settled one — an in-flight
    // activation keeps the `Installed` name while its rollback snapshot is
    // retained — so a manifest carrying such a contact must be refused here
    // rather than imported and left to fail later.
    if !ledger_contacts_permit_migration(&manifest.ledger) {
        return Err(KeyManagerError::InvalidLedger);
    }
    validate_manifest_ledger(contacts_toml.as_bytes(), &manifest.ledger, false)
        .map_err(|_| KeyManagerError::InvalidLedger)?;
    Ok(manifest)
}

fn parse_migration_manifest_unbound(bytes: &[u8]) -> Result<MigrationManifest> {
    if bytes.len() > MAX_MIGRATION_BYTES {
        return Err(KeyManagerError::InvalidLedger);
    }
    let raw: MigrationManifest =
        serde_json::from_slice(bytes).map_err(|_| KeyManagerError::InvalidLedger)?;
    let attestation = CompatibilityAttestation::new(
        &raw.generator_profile,
        &raw.binary_sha256,
        &raw.key_format,
        &raw.source_revision,
    )?;
    parse_migration_manifest(bytes, &attestation)
}

pub fn validate_migration(
    bytes: &[u8],
    attestation: &CompatibilityAttestation,
) -> Result<MigrationValidation> {
    let manifest = parse_migration_manifest(bytes, attestation)?;
    Ok(MigrationValidation {
        scope_id: manifest.scope_id,
    })
}

pub fn validate_migration_unbound(bytes: &[u8]) -> Result<MigrationValidation> {
    let manifest = parse_migration_manifest_unbound(bytes)?;
    Ok(MigrationValidation {
        scope_id: manifest.scope_id,
    })
}

fn replace_file(workspace: &Workspace, path: &str, bytes: &[u8]) -> Result<()> {
    let candidate = format!("{path}.next");
    workspace.remove_if_present(&candidate)?;
    workspace.write_new(&candidate, bytes)?;
    workspace.rename(&candidate, path)
}

pub fn read_ledger(paths: &TenantPaths, scope_id: &str) -> Result<Ledger> {
    validate_scope_id(scope_id)?;
    let workspace = Workspace::open_read_only(paths.clone())?;
    let _snapshot = workspace.read_snapshot()?;
    let bytes = workspace
        .read_optional(LEDGER_FILE)?
        .ok_or(KeyManagerError::InvalidLedger)?;
    parse_ledger(&bytes, scope_id)
}

pub fn export_migration(
    paths: &TenantPaths,
    scope_id: &str,
    attestation: &CompatibilityAttestation,
) -> Result<()> {
    validate_scope_id(scope_id)?;
    let workspace = Workspace::open(paths.clone())?;
    let _lock = workspace.lock()?;
    ensure_migration_settled(&workspace)?;
    recover_locked(&workspace, scope_id)?;

    let config = workspace
        .read_optional(CONFIG_FILE)?
        .ok_or(KeyManagerError::InvalidToml)?;
    let ledger = workspace
        .read_optional(LEDGER_FILE)?
        .ok_or(KeyManagerError::InvalidLedger)?;
    let ledger = parse_ledger(&ledger, scope_id)?;
    let contacts = contacts_toml(&config)?;
    validate_manifest_ledger(contacts.expose_secret().as_bytes(), &ledger, false)?;
    let ledger = ledger_bytes(&ledger)?;
    let manifest = MigrationManifest {
        schema: MIGRATION_SCHEMA.to_owned(),
        scope_id: scope_id.to_owned(),
        generator_profile: attestation.generator_profile.clone(),
        binary_sha256: attestation.binary_sha256.clone(),
        key_format: attestation.key_format.clone(),
        source_revision: attestation.source_revision.clone(),
        contacts_hash: sha256(contacts.expose_secret().as_bytes()),
        contacts_toml: contacts,
        ledger: serde_json::from_slice(&ledger).map_err(|_| KeyManagerError::InvalidLedger)?,
        ledger_hash: sha256(&ledger),
    };
    let bytes = migration_bytes(&manifest)?;
    if let Some(existing) = workspace.read_optional(MIGRATION_FILE)? {
        if existing == bytes {
            return Ok(());
        }
        return Err(KeyManagerError::ContactConflict);
    }
    replace_file(&workspace, MIGRATION_FILE, &bytes)
}

pub fn stage_migration(
    paths: &TenantPaths,
    scope_id: &str,
    manifest_bytes: &[u8],
    attestation: &CompatibilityAttestation,
) -> Result<()> {
    validate_scope_id(scope_id)?;
    let manifest = parse_migration_manifest(manifest_bytes, attestation)?;
    if manifest.scope_id != scope_id {
        return Err(KeyManagerError::ScopeConflict);
    }
    let canonical = migration_bytes(&manifest)?;
    let workspace = Workspace::open(paths.clone())?;
    let _lock = workspace.lock()?;
    ensure_migration_directories_settled(&workspace)?;
    recover_locked(&workspace, scope_id)?;

    if let Some(candidate) = workspace.read_optional(STAGED_MIGRATION_FILE_NEXT)? {
        // Only the byte-identical, fully validated retry may consume an
        // interrupted staged candidate. Foreign, malformed, or conflicting
        // secret-bearing candidates remain untouched for operator recovery.
        parse_migration_manifest(&candidate, attestation)?;
        if candidate != canonical {
            return Err(KeyManagerError::ContactConflict);
        }
        match workspace.read_optional(STAGED_MIGRATION_FILE)? {
            Some(existing) if existing == canonical => {
                workspace.remove_if_present(STAGED_MIGRATION_FILE_NEXT)?;
                return Ok(());
            }
            Some(_) => return Err(KeyManagerError::ContactConflict),
            None => {
                workspace.rename(STAGED_MIGRATION_FILE_NEXT, STAGED_MIGRATION_FILE)?;
                return Ok(());
            }
        }
    }

    match workspace.read_optional(STAGED_MIGRATION_FILE)? {
        Some(existing) if existing == canonical => Ok(()),
        Some(_) => Err(KeyManagerError::ContactConflict),
        None => replace_file(&workspace, STAGED_MIGRATION_FILE, &canonical),
    }
}

fn merge_migration_contacts(target: &[u8], source: &str) -> Result<Zeroizing<Vec<u8>>> {
    let mut target_document = parse_document(target)?;
    validate_document(&target_document.table)?;
    let mut source_document = parse_migration_contacts(source)?;
    let Some(source_item) = source_document.table.remove("contact") else {
        return Ok(Zeroizing::new(target.to_vec()));
    };
    let mut source_contacts = match source_item {
        Value::Table(source_contacts) => source_contacts,
        mut other => {
            zeroize_value(&mut other);
            return Err(KeyManagerError::InvalidLedger);
        }
    };
    if source_contacts.is_empty() {
        return Ok(Zeroizing::new(target.to_vec()));
    }

    if target_document.table.get("contact").is_none() {
        target_document
            .table
            .insert("contact".to_owned(), Value::Table(Table::new()));
    }
    let target_item = target_document
        .table
        .get_mut("contact")
        .ok_or(KeyManagerError::InvalidLedger)?;
    let target_contacts = target_item
        .as_table_mut()
        .ok_or(KeyManagerError::InvalidLedger)?;
    if source_contacts.iter().any(|(name, source_contact)| {
        target_contacts
            .get(name)
            .is_some_and(|target_contact| target_contact != source_contact)
    }) {
        zeroize_table(&mut source_contacts);
        return Err(KeyManagerError::ContactConflict);
    }
    for (name, mut source_contact) in source_contacts {
        if target_contacts.contains_key(&name) {
            zeroize_value(&mut source_contact);
        } else {
            target_contacts.insert(name, source_contact);
        }
    }
    validate_document(&target_document.table)?;
    let rendered = serialize_table(&target_document.table)?;
    let check = parse_document(&rendered)?;
    validate_document(&check.table)?;
    validate_contact_uniqueness(&rendered)?;
    Ok(rendered)
}

fn reject_private_reuse(target: &[u8], source: &str) -> Result<()> {
    let equality_key = private_equality_key();
    let target_contacts = collect_contacts(target, &equality_key)?;
    let source_contacts = collect_contacts(source.as_bytes(), &equality_key)?;
    if !reused_private_tags(&target_contacts).is_empty()
        || !reused_private_tags(&source_contacts).is_empty()
    {
        return Err(KeyManagerError::ContactConflict);
    }
    let mut target_tags = HashMap::with_capacity(target_contacts.len());
    for target_contact in &target_contacts {
        target_tags.insert(
            target_contact.private_equality_tag,
            target_contact.summary.name.as_str(),
        );
    }
    for source_contact in &source_contacts {
        if target_tags
            .get(&source_contact.private_equality_tag)
            .is_some_and(|target_name| *target_name != source_contact.summary.name)
        {
            return Err(KeyManagerError::ContactConflict);
        }
    }
    Ok(())
}

fn merge_migration_ledger(target: &mut Ledger, source: &Ledger) -> Result<()> {
    for (name, source_contact) in &source.contacts {
        match target.contacts.get(name) {
            Some(target_contact) if target_contact != source_contact => {
                return Err(KeyManagerError::ContactConflict);
            }
            Some(_) => {}
            None => {
                target.contacts.insert(name.clone(), source_contact.clone());
            }
        }
    }
    for (exchange_id, source_tombstone) in &source.consumed_exchange_ids {
        match target.consumed_exchange_ids.get(exchange_id) {
            Some(target_tombstone) if target_tombstone != source_tombstone => {
                return Err(KeyManagerError::OfferConflict);
            }
            Some(_) => {}
            None => {
                target
                    .consumed_exchange_ids
                    .insert(exchange_id.clone(), source_tombstone.clone());
            }
        }
    }
    validate_ledger(target)
}

pub fn import_migration(
    paths: &TenantPaths,
    scope_id: &str,
    attestation: &CompatibilityAttestation,
) -> Result<UpdateResult> {
    validate_scope_id(scope_id)?;
    let workspace = Workspace::open(paths.clone())?;
    let _lock = workspace.lock()?;
    if workspace
        .read_optional(STAGED_MIGRATION_FILE_NEXT)?
        .is_some()
    {
        return Err(KeyManagerError::RecoveryRequired);
    }
    let manifest_bytes = workspace.read_required(STAGED_MIGRATION_FILE)?;
    let manifest = parse_migration_manifest(&manifest_bytes, attestation)?;
    if manifest.scope_id != scope_id {
        return Err(KeyManagerError::ScopeConflict);
    }
    ensure_migration_directories_settled(&workspace)?;
    recover_locked(&workspace, scope_id)?;

    let old_config = workspace
        .read_optional(CONFIG_FILE)?
        .ok_or(KeyManagerError::InvalidToml)?;
    let old_ledger = workspace.read_optional(LEDGER_FILE)?;
    let mut target_ledger = match old_ledger.as_ref().map(|bytes| bytes.as_slice()) {
        Some(bytes) => parse_ledger(bytes, scope_id)?,
        None => empty_ledger(scope_id),
    };
    reject_private_reuse(&old_config, manifest.contacts_toml.expose_secret())?;
    merge_migration_ledger(&mut target_ledger, &manifest.ledger)?;
    let new_config = merge_migration_contacts(&old_config, manifest.contacts_toml.expose_secret())?;
    validate_manifest_ledger(&new_config, &target_ledger, false)?;
    let new_ledger = ledger_bytes(&target_ledger)?;
    let result = commit_transaction(
        &workspace,
        scope_id,
        "migration-import",
        Some(&old_config),
        old_ledger.as_ref().map(|bytes| bytes.as_slice()),
        &new_config,
        &new_ledger,
        None,
    )?;
    workspace.remove_if_present(STAGED_MIGRATION_FILE)?;
    Ok(result)
}

pub fn migration_ready(paths: &TenantPaths, scope_id: &str) -> Result<()> {
    validate_scope_id(scope_id)?;
    let workspace = Workspace::open(paths.clone())?;
    let _lock = workspace.lock()?;
    ensure_migration_settled(&workspace)?;
    recover_locked(&workspace, scope_id)?;
    let config = workspace
        .read_optional(CONFIG_FILE)?
        .ok_or(KeyManagerError::InvalidToml)?;
    let document = parse_document(&config)?;
    validate_document(&document.table)?;
    validate_contact_uniqueness(&config)?;
    let ledger = workspace
        .read_optional(LEDGER_FILE)?
        .ok_or(KeyManagerError::InvalidLedger)?;
    let ledger = parse_ledger(&ledger, scope_id)?;
    validate_manifest_ledger(&config, &ledger, false)?;
    Ok(())
}

pub fn update_baseline(
    paths: &TenantPaths,
    scope_id: &str,
    baseline: &[u8],
) -> Result<UpdateResult> {
    update_baseline_at(paths, scope_id, baseline, None)
}

pub fn update_baseline_at(
    paths: &TenantPaths,
    scope_id: &str,
    baseline: &[u8],
    crash_point: Option<CrashPoint>,
) -> Result<UpdateResult> {
    validate_scope_id(scope_id)?;
    let workspace = Workspace::open(paths.clone())?;
    let _lock = workspace.lock()?;
    ensure_migration_settled(&workspace)?;
    recover_locked(&workspace, scope_id)?;

    let old_config = workspace.read_optional(CONFIG_FILE)?;
    let new_config =
        render_contact_preserving(old_config.as_ref().map(|bytes| bytes.as_slice()), baseline)?;
    let old_ledger = workspace.read_optional(LEDGER_FILE)?;
    let ledger = match old_ledger.as_ref().map(|bytes| bytes.as_slice()) {
        Some(bytes) => parse_ledger(bytes, scope_id)?,
        None => empty_ledger(scope_id),
    };
    if old_ledger.is_some() {
        validate_baseline_ledger(&new_config, &ledger)?;
    }
    let new_ledger = ledger_bytes(&ledger)?;

    commit_transaction(
        &workspace,
        scope_id,
        "baseline-update",
        old_config.as_ref().map(|bytes| bytes.as_slice()),
        old_ledger.as_ref().map(|bytes| bytes.as_slice()),
        &new_config,
        &new_ledger,
        crash_point,
    )
}

pub fn adopt_contacts(paths: &TenantPaths, scope_id: &str) -> Result<UpdateResult> {
    adopt_contacts_at(paths, scope_id, None)
}

pub fn adopt_contacts_at(
    paths: &TenantPaths,
    scope_id: &str,
    crash_point: Option<CrashPoint>,
) -> Result<UpdateResult> {
    validate_scope_id(scope_id)?;
    let workspace = Workspace::open(paths.clone())?;
    let _lock = workspace.lock()?;
    ensure_migration_settled(&workspace)?;
    recover_locked(&workspace, scope_id)?;

    let config = workspace
        .read_optional(CONFIG_FILE)?
        .ok_or(KeyManagerError::InvalidToml)?;
    let equality_key = private_equality_key();
    let contacts = collect_contacts(&config, &equality_key)?;
    if !reused_private_tags(&contacts).is_empty()
        || !duplicate_peer_fingerprints(&contacts).is_empty()
    {
        return Err(KeyManagerError::ContactConflict);
    }
    let old_ledger = workspace.read_optional(LEDGER_FILE)?;
    let mut ledger = match old_ledger.as_ref().map(|bytes| bytes.as_slice()) {
        Some(bytes) => parse_ledger(bytes, scope_id)?,
        None => empty_ledger(scope_id),
    };

    for contact in contacts {
        let proposed = LedgerContact {
            state: "legacy-noncompliant".to_owned(),
            peer_fingerprint: contact.summary.peer_fingerprint,
            generation: 0,
            contact_id: String::new(),
            local_fingerprint: String::new(),
            activation_deadline: 0,
            rollback_tx_id: String::new(),
            rollback_contact_toml_hash: String::new(),
            pending_offer_id: String::new(),
            compromised: false,
            revocation_generation: 0,
        };
        match ledger.contacts.get(&contact.summary.name) {
            Some(existing) if existing != &proposed => {
                return Err(KeyManagerError::ContactConflict);
            }
            Some(_) => {}
            None => {
                ledger.contacts.insert(contact.summary.name, proposed);
            }
        }
    }

    if ledger.contacts.len() != collect_contacts(&config, &[0_u8; 32])?.len() {
        return Err(KeyManagerError::ContactConflict);
    }

    let new_ledger = ledger_bytes(&ledger)?;
    commit_transaction(
        &workspace,
        scope_id,
        "legacy-adopt",
        Some(&config),
        old_ledger.as_ref().map(|bytes| bytes.as_slice()),
        &config,
        &new_ledger,
        crash_point,
    )
}

fn reused_private_tags(contacts: &[ParsedContact]) -> HashSet<[u8; 32]> {
    let mut once = HashSet::new();
    let mut reused = HashSet::new();
    for contact in contacts {
        if !once.insert(contact.private_equality_tag) {
            reused.insert(contact.private_equality_tag);
        }
    }
    reused
}

fn private_equality_key() -> Zeroizing<[u8; 32]> {
    let mut key = Zeroizing::new([0_u8; 32]);
    rand::rngs::OsRng.fill_bytes(&mut *key);
    key
}

#[allow(clippy::too_many_arguments)]
fn commit_transaction(
    workspace: &Workspace,
    scope_id: &str,
    operation: &str,
    old_config: Option<&[u8]>,
    old_ledger: Option<&[u8]>,
    new_config: &[u8],
    new_ledger: &[u8],
    crash_point: Option<CrashPoint>,
) -> Result<UpdateResult> {
    let config_hash = sha256(new_config);
    let ledger_hash = sha256(new_ledger);
    if old_config == Some(new_config) && old_ledger == Some(new_ledger) {
        return Ok(UpdateResult {
            transaction_id: None,
            config_hash,
            ledger_hash,
            changed: false,
        });
    }

    let transaction_id = Uuid::new_v4().simple().to_string();
    let config_candidate = format!("{CANDIDATES_DIR}/{transaction_id}.toml");
    let ledger_candidate = format!("{CANDIDATES_DIR}/{transaction_id}.ledger.json");
    let journal_path = format!("{TRANSACTIONS_DIR}/{transaction_id}.json");

    workspace.write_new(&config_candidate, new_config)?;
    workspace.write_new(&ledger_candidate, new_ledger)?;
    validate_transaction_candidates(
        workspace,
        scope_id,
        &config_candidate,
        &ledger_candidate,
        &config_hash,
        &ledger_hash,
    )?;
    let mut journal = JournalFile {
        schema: "lunarwing.darkirc-transaction/v1".to_owned(),
        transaction_id: transaction_id.clone(),
        operation: operation.to_owned(),
        scope_id: scope_id.to_owned(),
        old_config_hash: old_config.map(sha256),
        old_ledger_hash: old_ledger.map(sha256),
        new_config_hash: config_hash.clone(),
        new_ledger_hash: ledger_hash.clone(),
        config_candidate: config_candidate.clone(),
        ledger_candidate: ledger_candidate.clone(),
        phase: JournalPhase::Prepared.as_str().to_owned(),
        contact_id: String::new(),
        offer_id: String::new(),
        peer_contact_id: String::new(),
        transcript: String::new(),
        generation: 0,
        operation_kind: String::new(),
        rollback_contact_toml_hash: String::new(),
        confirmed_peer_fingerprint: String::new(),
        rollback_tx_id: String::new(),
        contact_name: String::new(),
        peer_generation: 0,
        peer_artifact: String::new(),
        verification_challenge: String::new(),
        verification_proof: String::new(),
    };
    write_journal(workspace, &journal_path, &journal)?;
    inject_crash(crash_point, CrashPoint::AfterJournal)?;

    workspace.rename(&ledger_candidate, LEDGER_FILE)?;
    journal.phase = JournalPhase::LedgerCommitted.as_str().to_owned();
    replace_journal(workspace, &journal_path, &journal)?;
    inject_crash(crash_point, CrashPoint::AfterLedger)?;

    workspace.rename(&config_candidate, CONFIG_FILE)?;
    journal.phase = JournalPhase::ConfigCommitted.as_str().to_owned();
    replace_journal(workspace, &journal_path, &journal)?;
    inject_crash(crash_point, CrashPoint::AfterConfig)?;

    finish_journal(workspace, &journal_path, &journal)?;
    Ok(UpdateResult {
        transaction_id: Some(transaction_id),
        config_hash,
        ledger_hash,
        changed: true,
    })
}

fn validate_transaction_candidates(
    workspace: &Workspace,
    scope_id: &str,
    config_path: &str,
    ledger_path: &str,
    config_hash: &str,
    ledger_hash: &str,
) -> Result<()> {
    let config = workspace.read_required(config_path)?;
    let document = parse_document(&config)?;
    validate_document(&document.table)?;
    validate_contact_uniqueness(&config)?;
    if sha256(&config) != config_hash {
        return Err(KeyManagerError::RecoveryRequired);
    }

    let ledger = workspace.read_required(ledger_path)?;
    parse_ledger(&ledger, scope_id)?;
    if sha256(&ledger) != ledger_hash {
        return Err(KeyManagerError::RecoveryRequired);
    }
    Ok(())
}

fn inject_crash(requested: Option<CrashPoint>, current: CrashPoint) -> Result<()> {
    if requested == Some(current) {
        return Err(KeyManagerError::CrashInjected);
    }
    Ok(())
}

fn journal_bytes(journal: &JournalFile) -> Result<Vec<u8>> {
    let mut bytes =
        serde_json::to_vec_pretty(journal).map_err(|_| KeyManagerError::InvalidLedger)?;
    bytes.push(b'\n');
    Ok(bytes)
}

fn write_journal(workspace: &Workspace, path: &str, journal: &JournalFile) -> Result<()> {
    let candidate = format!("{path}.next");
    workspace.remove_if_present(&candidate)?;
    workspace.write_new(&candidate, &journal_bytes(journal)?)?;
    workspace.rename(&candidate, path)
}

fn replace_journal(workspace: &Workspace, path: &str, journal: &JournalFile) -> Result<()> {
    let candidate = format!("{path}.next");
    workspace.remove_if_present(&candidate)?;
    workspace.write_new(&candidate, &journal_bytes(journal)?)?;
    workspace.rename(&candidate, path)
}

fn finish_journal(workspace: &Workspace, path: &str, journal: &JournalFile) -> Result<()> {
    workspace.remove_if_present(&journal.config_candidate)?;
    workspace.remove_if_present(&journal.ledger_candidate)?;
    workspace.remove_if_present(path)?;
    sync_dir(&workspace.dir)
}

fn finish_committed_journal(
    workspace: &Workspace,
    path: &str,
    journal: &JournalFile,
) -> Result<()> {
    finalize_exchange_pending(workspace, journal)?;
    finalize_activation_cleanup(workspace, journal)?;
    finalize_verification_cleanup(workspace, journal)?;
    finish_journal(workspace, path, journal)
}

// BJC-3: an activation's post-commit cleanup belongs to the journaled
// operation, so recovery must be able to resume it idempotently instead of
// leaving a snapshot and a pending record behind forever.
//
// A committed `begin_activation` leaves its intent live — the ledger contact
// still names this operation's snapshot — so there is nothing to retire yet.
// A committed `confirm_activation` has already cleared the stage columns, so
// the snapshot this journal names is retired here, and a healthy verdict also
// retires Stage A's secret-bearing pending record.
fn finalize_activation_cleanup(workspace: &Workspace, journal: &JournalFile) -> Result<()> {
    if journal.operation_kind != "exchange-activation" || journal.rollback_tx_id.is_empty() {
        return Ok(());
    }
    validate_transaction_id(&journal.rollback_tx_id)?;
    let ledger = parse_ledger(&workspace.read_required(LEDGER_FILE)?, &journal.scope_id)?;
    let Some(contact) = ledger.contacts.get(&journal.contact_name) else {
        return Ok(());
    };
    if contact.rollback_tx_id == journal.rollback_tx_id && contact.activation_deadline != 0 {
        return Ok(());
    }
    workspace.remove_if_present(&format!("{ROLLBACK_DIR}/{}.toml", journal.rollback_tx_id))?;
    if contact.state == ExchangeState::LocallyActivated.as_str() {
        remove_pending(workspace, &journal.offer_id)?;
    }
    Ok(())
}

// A snapshot no ledger contact references cannot belong to a live operation:
// the intent that would have claimed it never committed, so recovery retires
// it rather than blocking every later caller. Unknown names fail closed.
fn remove_orphan_rollback_snapshots(workspace: &Workspace) -> Result<()> {
    let names = secure_directory_files(workspace, ROLLBACK_DIR)?;
    if names.is_empty() {
        return Ok(());
    }
    let referenced = match workspace.read_optional(LEDGER_FILE)? {
        Some(bytes) => parse_ledger_unscoped(&bytes)?
            .contacts
            .values()
            .map(|contact| contact.rollback_tx_id.clone())
            .filter(|transaction_id| !transaction_id.is_empty())
            .collect::<HashSet<_>>(),
        None => HashSet::new(),
    };
    for name in names {
        let Some(transaction_id) = name.strip_suffix(".toml") else {
            return Err(KeyManagerError::RecoveryRequired);
        };
        validate_transaction_id(transaction_id)?;
        if referenced.contains(transaction_id) {
            continue;
        }
        workspace.remove_if_present(&format!("{ROLLBACK_DIR}/{name}"))?;
    }
    Ok(())
}

fn canonical_artifact_bytes(artifact: &impl serde::Serialize) -> Result<Vec<u8>> {
    serde_json::to_vec(artifact).map_err(|_| KeyManagerError::InvalidExchangeArtifact)
}

fn compute_transcript(initiator: &[u8], responder: &[u8]) -> Result<String> {
    if initiator.len() > MAX_PENDING_BYTES || responder.len() > MAX_PENDING_BYTES {
        return Err(KeyManagerError::InvalidExchangeArtifact);
    }
    let mut hasher = Sha256::new();
    hasher.update(EXCHANGE_V1_DOMAIN_SEPARATOR.as_bytes());
    hasher.update(initiator);
    hasher.update(responder);
    let mut bytes = Vec::from("sha256:");
    bytes.extend(format!("{:x}", hasher.finalize()).into_bytes());
    String::from_utf8(bytes).map_err(|_| KeyManagerError::InvalidExchangeArtifact)
}

fn validate_offer_id(value: &str) -> Result<()> {
    if value.len() != 32
        || value.bytes().all(|byte| byte == b'0')
        || value
            .bytes()
            .any(|byte| !byte.is_ascii_digit() && !(b'a'..=b'f').contains(&byte))
    {
        return Err(KeyManagerError::InvalidExchangeArtifact);
    }
    Ok(())
}

fn unix_now() -> Result<i64> {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_secs() as i64)
        .map_err(|_| KeyManagerError::InvalidExchangeArtifact)
}

fn validate_exchange_times(created_at: i64, expires_at: i64, now: i64) -> Result<()> {
    if created_at < 0
        || expires_at <= created_at
        || expires_at - created_at > DEFAULT_OFFER_TTL_SECONDS
        || created_at > now.saturating_add(MAX_CLOCK_SKEW_SECONDS)
        || expires_at < now.saturating_sub(MAX_CLOCK_SKEW_SECONDS)
    {
        return Err(KeyManagerError::InvalidExchangeArtifact);
    }
    Ok(())
}

fn require_live_exchange(expires_at: i64, now: i64) -> Result<()> {
    if now < 0 || now >= expires_at {
        return Err(KeyManagerError::InvalidExchangeArtifact);
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn validated_artifact(
    role: ExchangeRole,
    offer_id: &str,
    sender_contact_id: &str,
    intended_peer_contact_id: Option<&str>,
    intended_peer_fingerprint: Option<&str>,
    public_key: &str,
    public_fingerprint_field: &str,
    generation: u64,
    created_at: i64,
    expires_at: i64,
    in_reply_to: Option<&str>,
    canonical: Vec<u8>,
    now: i64,
) -> Result<ValidatedPublicArtifact> {
    validate_offer_id(offer_id)?;
    validate_offer_id(sender_contact_id)?;
    if let Some(value) = intended_peer_contact_id {
        validate_offer_id(value)?;
    }
    if let Some(value) = in_reply_to {
        validate_offer_id(value)?;
    }
    validate_exchange_times(created_at, expires_at, now)?;
    let computed = PublicFingerprint::from_encoded_public_key(public_key)?;
    if computed.as_str() != public_fingerprint_field {
        return Err(KeyManagerError::FingerprintMismatch);
    }
    let intended_peer_fingerprint = intended_peer_fingerprint
        .map(PublicFingerprint::parse)
        .transpose()?;
    Ok(ValidatedPublicArtifact {
        role,
        offer_id: offer_id.to_owned(),
        sender_contact_id: sender_contact_id.to_owned(),
        intended_peer_contact_id: intended_peer_contact_id.map(str::to_owned),
        intended_peer_fingerprint,
        public_key: public_key.to_owned(),
        public_fingerprint: computed,
        generation,
        created_at,
        expires_at,
        canonical,
        in_reply_to: in_reply_to.map(str::to_owned),
    })
}

fn validate_artifact_attestation(
    generator_profile: &str,
    binary_sha256: &str,
    key_format: &str,
    source_revision: &str,
    expected: &CompatibilityAttestation,
) -> Result<()> {
    let supplied = CompatibilityAttestation::new(
        generator_profile,
        binary_sha256,
        key_format,
        source_revision,
    )?;
    if &supplied != expected {
        return Err(KeyManagerError::InvalidCompatibility);
    }
    Ok(())
}

pub fn validate_public_exchange(
    bytes: &[u8],
    expected_role: ExchangeRole,
    attestation: &CompatibilityAttestation,
) -> Result<ValidatedPublicArtifact> {
    validate_public_exchange_at(bytes, expected_role, attestation, unix_now()?)
}

pub fn validate_public_exchange_at(
    bytes: &[u8],
    expected_role: ExchangeRole,
    attestation: &CompatibilityAttestation,
    now: i64,
) -> Result<ValidatedPublicArtifact> {
    if bytes.len() > MAX_PENDING_BYTES {
        return Err(KeyManagerError::InvalidExchangeArtifact);
    }
    match expected_role {
        ExchangeRole::InitiatorOffer => {
            let artifact: PreparedExchange = serde_json::from_slice(bytes)
                .map_err(|_| KeyManagerError::InvalidExchangeArtifact)?;
            if artifact.schema != EXCHANGE_SCHEMA
                || artifact.version != EXCHANGE_SCHEMA_VERSION
                || artifact.artifact_role != expected_role.as_str()
            {
                return Err(KeyManagerError::InvalidExchangeArtifact);
            }
            validate_artifact_attestation(
                &artifact.generator_profile,
                &artifact.binary_sha256,
                &artifact.key_format,
                &artifact.source_revision,
                attestation,
            )?;
            let canonical = canonical_artifact_bytes(&artifact)?;
            validated_artifact(
                expected_role,
                &artifact.offer_id,
                &artifact.sender_contact_id,
                artifact.intended_peer_contact_id.as_deref(),
                artifact.intended_peer_fingerprint.as_deref(),
                &artifact.public_key,
                &artifact.public_fingerprint,
                artifact.generation,
                artifact.created_at,
                artifact.expires_at,
                None,
                canonical,
                now,
            )
        }
        ExchangeRole::ResponderResponse => {
            let artifact: ResponderExchange = serde_json::from_slice(bytes)
                .map_err(|_| KeyManagerError::InvalidExchangeArtifact)?;
            if artifact.schema != EXCHANGE_SCHEMA
                || artifact.version != EXCHANGE_SCHEMA_VERSION
                || artifact.artifact_role != expected_role.as_str()
            {
                return Err(KeyManagerError::InvalidExchangeArtifact);
            }
            validate_artifact_attestation(
                &artifact.generator_profile,
                &artifact.binary_sha256,
                &artifact.key_format,
                &artifact.source_revision,
                attestation,
            )?;
            let canonical = canonical_artifact_bytes(&artifact)?;
            validated_artifact(
                expected_role,
                &artifact.offer_id,
                &artifact.sender_contact_id,
                Some(&artifact.intended_peer_contact_id),
                Some(&artifact.intended_peer_fingerprint),
                &artifact.public_key,
                &artifact.public_fingerprint,
                artifact.generation,
                artifact.created_at,
                artifact.expires_at,
                Some(&artifact.in_reply_to),
                canonical,
                now,
            )
        }
    }
}

// ═══════════════════════════════════════════════════════════════════════════
// Exchange state machine: Stage A (Public Exchange V1),
// Stage C (Activation & Rollback), Stage B (Rotation & Revocation)
// ═══════════════════════════════════════════════════════════════════════════

fn offer_id_path(_workspace: &Workspace, offer_id: &str) -> Result<String> {
    validate_offer_id(offer_id)?;
    Ok(format!("{}/{}.json", PENDING_DIR, offer_id))
}

fn validate_stored_public_exchange(
    bytes: &[u8],
    role: ExchangeRole,
) -> Result<ValidatedPublicArtifact> {
    let (attestation, created_at) = match role {
        ExchangeRole::InitiatorOffer => {
            let artifact: PreparedExchange = serde_json::from_slice(bytes)
                .map_err(|_| KeyManagerError::InvalidExchangeArtifact)?;
            (
                CompatibilityAttestation::new(
                    &artifact.generator_profile,
                    &artifact.binary_sha256,
                    &artifact.key_format,
                    &artifact.source_revision,
                )?,
                artifact.created_at,
            )
        }
        ExchangeRole::ResponderResponse => {
            let artifact: ResponderExchange = serde_json::from_slice(bytes)
                .map_err(|_| KeyManagerError::InvalidExchangeArtifact)?;
            (
                CompatibilityAttestation::new(
                    &artifact.generator_profile,
                    &artifact.binary_sha256,
                    &artifact.key_format,
                    &artifact.source_revision,
                )?,
                artifact.created_at,
            )
        }
    };
    let artifact = validate_public_exchange_at(bytes, role, &attestation, created_at)?;
    if artifact.canonical != bytes {
        return Err(KeyManagerError::InvalidExchangeArtifact);
    }
    Ok(artifact)
}

fn public_artifact_created_at(bytes: &[u8], role: ExchangeRole) -> Result<i64> {
    match role {
        ExchangeRole::InitiatorOffer => serde_json::from_slice::<PreparedExchange>(bytes)
            .map(|artifact| artifact.created_at)
            .map_err(|_| KeyManagerError::InvalidExchangeArtifact),
        ExchangeRole::ResponderResponse => serde_json::from_slice::<ResponderExchange>(bytes)
            .map(|artifact| artifact.created_at)
            .map_err(|_| KeyManagerError::InvalidExchangeArtifact),
    }
}

fn public_artifact_attestation(
    bytes: &[u8],
    role: ExchangeRole,
) -> Result<(CompatibilityAttestation, i64)> {
    match role {
        ExchangeRole::InitiatorOffer => {
            let artifact: PreparedExchange = serde_json::from_slice(bytes)
                .map_err(|_| KeyManagerError::InvalidExchangeArtifact)?;
            Ok((
                CompatibilityAttestation::new(
                    &artifact.generator_profile,
                    &artifact.binary_sha256,
                    &artifact.key_format,
                    &artifact.source_revision,
                )?,
                artifact.created_at,
            ))
        }
        ExchangeRole::ResponderResponse => {
            let artifact: ResponderExchange = serde_json::from_slice(bytes)
                .map_err(|_| KeyManagerError::InvalidExchangeArtifact)?;
            Ok((
                CompatibilityAttestation::new(
                    &artifact.generator_profile,
                    &artifact.binary_sha256,
                    &artifact.key_format,
                    &artifact.source_revision,
                )?,
                artifact.created_at,
            ))
        }
    }
}

fn validate_pending_peer(secret: &SecretExchange) -> Result<Option<ValidatedPublicArtifact>> {
    let Some(peer_bytes) = secret.peer_artifact.as_deref() else {
        return Ok(None);
    };
    let role = match secret.role.as_str() {
        "initiator_offer" => ExchangeRole::ResponderResponse,
        "responder_response" => ExchangeRole::InitiatorOffer,
        _ => return Err(KeyManagerError::InvalidExchangeArtifact),
    };
    let peer = validate_stored_public_exchange(peer_bytes.as_bytes(), role)?;
    if secret.peer_contact_id.as_deref() != Some(peer.sender_contact_id.as_str())
        || secret.peer_public.as_deref() != Some(peer.public_key.as_str())
        || secret.peer_fingerprint.as_deref() != Some(peer.public_fingerprint.as_str())
    {
        return Err(KeyManagerError::InvalidExchangeArtifact);
    }
    Ok(Some(peer))
}

fn validate_pending_secret(
    secret: &SecretExchange,
    path_offer_id: &str,
    scope_id: &str,
) -> Result<()> {
    validate_offer_id(path_offer_id)?;
    validate_offer_id(&secret.offer_id)?;
    validate_offer_id(&secret.contact_id)?;
    validate_contact_name(&secret.contact_name)?;
    validate_scope_id(&secret.scope_id)?;
    validate_exchange_times(secret.created_at, secret.expires_at, secret.created_at)?;
    public_fingerprint(&secret.local_public)?;
    private_key_bytes(secret.local_private.expose_secret())?;
    if secret.schema != EXCHANGE_SCHEMA
        || secret.offer_id != path_offer_id
        || secret.scope_id != scope_id
        || secret.operation != ExchangeOperation::Initial.as_str()
        || secret.generation != INITIAL_EXCHANGE_GENERATION
        || !matches!(
            secret.state.as_str(),
            "Prepared" | "Confirmed" | "Installed"
        )
    {
        return Err(KeyManagerError::InvalidExchangeArtifact);
    }
    let role = match secret.role.as_str() {
        "initiator_offer" => ExchangeRole::InitiatorOffer,
        "responder_response" => ExchangeRole::ResponderResponse,
        _ => return Err(KeyManagerError::InvalidExchangeArtifact),
    };
    let local = validate_stored_public_exchange(secret.public_artifact.as_bytes(), role)?;
    if local.offer_id != secret.offer_id
        || local.sender_contact_id != secret.contact_id
        || local.public_key != secret.local_public
        || local.generation != secret.generation
        || local.created_at != secret.created_at
        || local.expires_at != secret.expires_at
    {
        return Err(KeyManagerError::InvalidExchangeArtifact);
    }
    let peer = validate_pending_peer(secret)?;
    match (role, secret.state.as_str(), peer.as_ref()) {
        (ExchangeRole::InitiatorOffer, "Prepared", None) => {}
        (ExchangeRole::InitiatorOffer, "Confirmed", Some(response))
            if response.in_reply_to.as_deref() == Some(secret.offer_id.as_str()) => {}
        (ExchangeRole::InitiatorOffer, "Installed", Some(response))
            if response.in_reply_to.as_deref() == Some(secret.offer_id.as_str()) => {}
        (ExchangeRole::ResponderResponse, _, Some(offer))
            if local.in_reply_to.as_deref() == Some(offer.offer_id.as_str())
                && local.intended_peer_contact_id.as_deref()
                    == Some(offer.sender_contact_id.as_str())
                && local.intended_peer_fingerprint.as_ref() == Some(&offer.public_fingerprint) => {}
        _ => return Err(KeyManagerError::InvalidExchangeArtifact),
    }
    if matches!(secret.state.as_str(), "Confirmed" | "Installed") != secret.transcript.is_some()
        || secret
            .transcript
            .as_deref()
            .is_some_and(|value| !valid_hash(value))
    {
        return Err(KeyManagerError::InvalidExchangeArtifact);
    }
    Ok(())
}

struct PendingEntry {
    secret: SecretExchange,
}

struct PendingInventory {
    entries: Vec<PendingEntry>,
    total_bytes: usize,
    active_count: usize,
    active_bytes: usize,
}

fn pending_inventory(workspace: &Workspace, scope_id: &str) -> Result<PendingInventory> {
    let names = secure_directory_files(workspace, PENDING_DIR)?;
    pending_inventory_from_names(workspace, scope_id, names)
}

fn pending_inventory_from_names(
    workspace: &Workspace,
    scope_id: &str,
    names: Vec<String>,
) -> Result<PendingInventory> {
    if names.len() > MAX_RETAINED_EXCHANGES {
        return Err(KeyManagerError::PendingLimit);
    }
    let mut entries = Vec::with_capacity(names.len());
    let mut total_bytes = 0_usize;
    let mut active_count = 0_usize;
    let mut active_bytes = 0_usize;
    let mut installed_count = 0_usize;
    for name in names {
        let offer_id = name
            .strip_suffix(".json")
            .ok_or(KeyManagerError::RecoveryRequired)?;
        validate_offer_id(offer_id).map_err(|_| KeyManagerError::RecoveryRequired)?;
        let path = format!("{PENDING_DIR}/{name}");
        let bytes = workspace.read_required(&path)?;
        if bytes.len() > MAX_PENDING_BYTES {
            return Err(KeyManagerError::InvalidExchangeArtifact);
        }
        total_bytes = total_bytes
            .checked_add(bytes.len())
            .ok_or(KeyManagerError::PendingLimit)?;
        if total_bytes > MAX_RETAINED_TOTAL_BYTES {
            return Err(KeyManagerError::PendingLimit);
        }
        let secret: SecretExchange =
            serde_json::from_slice(&bytes).map_err(|_| KeyManagerError::InvalidExchangeArtifact)?;
        validate_pending_secret(&secret, offer_id, scope_id)?;
        if secret.state == ExchangeState::Installed.as_str() {
            installed_count = installed_count
                .checked_add(1)
                .ok_or(KeyManagerError::PendingLimit)?;
            if installed_count > MAX_MIGRATION_CONTACTS {
                return Err(KeyManagerError::PendingLimit);
            }
        } else {
            active_count = active_count
                .checked_add(1)
                .ok_or(KeyManagerError::PendingLimit)?;
            active_bytes = active_bytes
                .checked_add(bytes.len())
                .ok_or(KeyManagerError::PendingLimit)?;
            if active_count > MAX_PENDING_EXCHANGES || active_bytes > MAX_PENDING_TOTAL_BYTES {
                return Err(KeyManagerError::PendingLimit);
            }
        }
        entries.push(PendingEntry { secret });
    }
    validate_pending_entries(&entries)?;
    Ok(PendingInventory {
        entries,
        total_bytes,
        active_count,
        active_bytes,
    })
}

fn validate_pending_entries(entries: &[PendingEntry]) -> Result<()> {
    let equality_key = private_equality_key();
    let mut contact_names = HashSet::new();
    let mut contact_ids = HashSet::new();
    let mut exchange_ids = HashSet::new();
    let mut private_tags = HashSet::new();
    for entry in entries {
        if !contact_names.insert(entry.secret.contact_name.to_lowercase())
            || !contact_ids.insert(entry.secret.contact_id.clone())
            || !exchange_ids.insert(entry.secret.offer_id.clone())
            || !private_tags.insert(private_equality_tag(
                entry.secret.local_private.expose_secret(),
                &equality_key,
            )?)
        {
            return Err(KeyManagerError::ContactConflict);
        }
        if let Some(peer_offer_id) = pending_peer_offer_id(&entry.secret)?
            && !exchange_ids.insert(peer_offer_id)
        {
            return Err(KeyManagerError::OfferConflict);
        }
        if let Some(peer_contact_id) = entry.secret.peer_contact_id.as_ref()
            && !contact_ids.insert(peer_contact_id.clone())
        {
            return Err(KeyManagerError::OfferConflict);
        }
    }
    Ok(())
}

fn read_pending_secret(
    workspace: &Workspace,
    offer_id: &str,
    scope_id: &str,
) -> Result<SecretExchange> {
    let path = offer_id_path(workspace, offer_id)?;
    let bytes = workspace.read_required(&path)?;
    if bytes.len() > MAX_PENDING_BYTES {
        return Err(KeyManagerError::InvalidExchangeArtifact);
    }
    let secret: SecretExchange =
        serde_json::from_slice(&bytes).map_err(|_| KeyManagerError::InvalidExchangeArtifact)?;
    validate_pending_secret(&secret, offer_id, scope_id)?;
    Ok(secret)
}

fn pending_secret_bytes(secret: &SecretExchange) -> Result<Zeroizing<Vec<u8>>> {
    validate_pending_secret(secret, &secret.offer_id, &secret.scope_id)?;
    let bytes = Zeroizing::new(
        serde_json::to_vec(secret).map_err(|_| KeyManagerError::InvalidExchangeArtifact)?,
    );
    if bytes.len() > MAX_PENDING_BYTES {
        return Err(KeyManagerError::InvalidExchangeArtifact);
    }
    Ok(bytes)
}

fn ensure_pending_capacity(
    inventory: &PendingInventory,
    added_active_count: usize,
    added_bytes: usize,
) -> Result<()> {
    if inventory.active_count.saturating_add(added_active_count) > MAX_PENDING_EXCHANGES
        || inventory.active_bytes.saturating_add(added_bytes) > MAX_PENDING_TOTAL_BYTES
        || inventory.entries.len().saturating_add(added_active_count) > MAX_RETAINED_EXCHANGES
        || inventory.total_bytes.saturating_add(added_bytes) > MAX_RETAINED_TOTAL_BYTES
    {
        return Err(KeyManagerError::PendingLimit);
    }
    Ok(())
}

fn write_new_pending_secret(
    workspace: &Workspace,
    secret: &SecretExchange,
    inventory: &PendingInventory,
) -> Result<()> {
    let path = offer_id_path(workspace, &secret.offer_id)?;
    let candidate = format!("{path}.next");
    let bytes = pending_secret_bytes(secret)?;
    ensure_pending_capacity(inventory, 1, bytes.len())?;
    if workspace.read_optional(&candidate)?.is_some() {
        return Err(KeyManagerError::RecoveryRequired);
    }
    workspace.write_new(&candidate, &bytes)?;
    workspace.rename(&candidate, &path)
}

fn replace_pending_secret(workspace: &Workspace, secret: &SecretExchange) -> Result<()> {
    let path = offer_id_path(workspace, &secret.offer_id)?;
    let bytes = pending_secret_bytes(secret)?;
    replace_file(workspace, &path, &bytes)
}

fn remove_pending(workspace: &Workspace, offer_id: &str) -> Result<()> {
    let path = offer_id_path(workspace, offer_id)?;
    workspace.remove_if_present(&path)
}

fn validate_active_config(workspace: &Workspace) -> Result<Option<Zeroizing<Vec<u8>>>> {
    let Some(config) = workspace.read_optional(CONFIG_FILE)? else {
        return Ok(None);
    };
    let document = parse_document(&config)?;
    validate_document(&document.table)?;
    validate_contact_uniqueness(&config)?;
    Ok(Some(config))
}

fn contact_occupied(workspace: &Workspace, contact_name: &str, ledger: &Ledger) -> Result<bool> {
    let normalized = contact_name.to_lowercase();
    let config_match = match validate_active_config(workspace)? {
        Some(config) => {
            let document = parse_document(&config)?;
            document
                .table
                .get("contact")
                .and_then(Value::as_table)
                .is_some_and(|contacts| {
                    contacts
                        .keys()
                        .any(|name| name.to_lowercase() == normalized)
                })
        }
        None => false,
    };
    let ledger_match = ledger
        .contacts
        .keys()
        .any(|name| name.to_lowercase() == normalized);
    Ok(config_match || ledger_match)
}

fn private_equality_tag(encoded: &str, equality_key: &[u8; 32]) -> Result<[u8; 32]> {
    let private = private_key_bytes(encoded)?;
    let mut mac =
        Hmac::<Sha256>::new_from_slice(equality_key).map_err(|_| KeyManagerError::InvalidToml)?;
    mac.update(&private);
    Ok(mac.finalize().into_bytes().into())
}

fn reject_local_private_reuse(
    workspace: &Workspace,
    inventory: &PendingInventory,
    ledger: &Ledger,
    local_public: &str,
    local_private: &str,
) -> Result<()> {
    let equality_key = private_equality_key();
    let candidate = private_equality_tag(local_private, &equality_key)?;
    if let Some(config) = workspace.read_optional(CONFIG_FILE)? {
        let contacts = collect_contacts(&config, &equality_key)?;
        if contacts
            .iter()
            .any(|contact| contact.private_equality_tag == candidate)
        {
            return Err(KeyManagerError::ContactConflict);
        }
    }
    for entry in &inventory.entries {
        if private_equality_tag(entry.secret.local_private.expose_secret(), &equality_key)?
            == candidate
        {
            return Err(KeyManagerError::ContactConflict);
        }
    }
    let local_fingerprint = public_fingerprint(local_public)?;
    if ledger
        .consumed_exchange_ids
        .values()
        .any(|tombstone| tombstone.local_fingerprint == local_fingerprint)
    {
        return Err(KeyManagerError::ContactConflict);
    }
    Ok(())
}

fn reject_pending_reservation(
    inventory: &PendingInventory,
    contact_name: &str,
    contact_id: &str,
    offer_id: &str,
) -> Result<()> {
    let normalized = contact_name.to_lowercase();
    for entry in &inventory.entries {
        if entry.secret.offer_id == offer_id
            || entry.secret.contact_id == contact_id
            || entry.secret.peer_contact_id.as_deref() == Some(contact_id)
            || pending_peer_offer_id(&entry.secret)?.as_deref() == Some(offer_id)
        {
            return Err(KeyManagerError::OfferConflict);
        }
        if entry.secret.contact_name.to_lowercase() == normalized {
            return Err(KeyManagerError::ContactConflict);
        }
    }
    Ok(())
}

fn append_ledger_contact(ledger: &mut Ledger, name: &str, contact: LedgerContact) -> Result<()> {
    match ledger.contacts.get(name) {
        Some(existing) if existing != &contact => Err(KeyManagerError::ContactConflict),
        Some(_) => Ok(()),
        None => {
            if ledger
                .contacts
                .values()
                .any(|existing| existing.peer_fingerprint == contact.peer_fingerprint)
            {
                return Err(KeyManagerError::ContactConflict);
            }
            ledger.contacts.insert(name.to_owned(), contact);
            Ok(())
        }
    }
}

fn exchange_tombstone(
    secret: &SecretExchange,
    state: ExchangeState,
    peer_fingerprint: &str,
) -> Result<ExchangeTombstone> {
    let peer_offer_id = validate_pending_peer(secret)?
        .map(|peer| peer.offer_id)
        .unwrap_or_default();
    Ok(ExchangeTombstone {
        state: state.as_str().to_owned(),
        contact_name: secret.contact_name.clone(),
        contact_id: secret.contact_id.clone(),
        created_at: secret.created_at,
        expires_at: secret.expires_at,
        peer_fingerprint: peer_fingerprint.to_owned(),
        local_fingerprint: public_fingerprint(&secret.local_public)?,
        local_offer_id: secret.offer_id.clone(),
        peer_offer_id,
        peer_contact_id: secret.peer_contact_id.clone().unwrap_or_default(),
        transcript: secret.transcript.clone().unwrap_or_default(),
    })
}

fn insert_exchange_tombstone(
    ledger: &mut Ledger,
    exchange_id: &str,
    tombstone: &ExchangeTombstone,
) -> Result<()> {
    validate_offer_id(exchange_id)?;
    match ledger.consumed_exchange_ids.get(exchange_id) {
        Some(existing) if existing != tombstone => Err(KeyManagerError::OfferConflict),
        Some(_) => Ok(()),
        None => {
            ledger
                .consumed_exchange_ids
                .insert(exchange_id.to_owned(), tombstone.clone());
            Ok(())
        }
    }
}

fn pending_peer_offer_id(secret: &SecretExchange) -> Result<Option<String>> {
    if secret.role != ExchangeRole::ResponderResponse.as_str() {
        return Ok(None);
    }
    Ok(validate_pending_peer(secret)?.map(|peer| peer.offer_id))
}

// Completion stores the same exchange under both offer IDs, for either role.
fn both_offers_reserved(ledger: &Ledger, reservation: &ExchangeTombstone) -> bool {
    reservation.local_offer_id != reservation.peer_offer_id
        && [&reservation.local_offer_id, &reservation.peer_offer_id]
            .into_iter()
            .all(|id| ledger.consumed_exchange_ids.get(id) == Some(reservation))
}

/// A rollback retains Stage A's pending record and both reservations. Check
/// the contact and the full transcript binding before using either offer ID.
fn rolled_back_reservation(
    secret: &SecretExchange,
    ledger: &Ledger,
) -> Result<Option<ExchangeTombstone>> {
    let Some(contact) = ledger.contacts.get(&secret.contact_name) else {
        return Ok(None);
    };
    if contact.state != ExchangeState::RolledBack.as_str() {
        return Ok(None);
    }
    let reservation =
        exchange_tombstone(secret, ExchangeState::Installed, &contact.peer_fingerprint)?;
    if secret.state != ExchangeState::Installed.as_str()
        || contact.contact_id != secret.contact_id
        || contact.generation != secret.generation
        || contact.activation_deadline != 0
        || !contact.rollback_tx_id.is_empty()
        || !contact.rollback_contact_toml_hash.is_empty()
        || secret.peer_fingerprint.as_deref() != Some(&contact.peer_fingerprint)
        || contact.local_fingerprint != reservation.local_fingerprint
    {
        return Err(KeyManagerError::InvalidExchangeState);
    }
    if !both_offers_reserved(ledger, &reservation) {
        return Err(KeyManagerError::OfferConflict);
    }
    Ok(Some(reservation))
}

/// Commit the reversed contact's removal and both replay records in one ledger
/// update. Only the state changes on the reservation verified above.
fn retire_rolled_back_exchange(
    ledger: &mut Ledger,
    mut reservation: ExchangeTombstone,
    state: ExchangeState,
) {
    ledger.contacts.remove(&reservation.contact_name);
    reservation.state = state.as_str().to_owned();
    ledger
        .consumed_exchange_ids
        .insert(reservation.local_offer_id.clone(), reservation.clone());
    ledger
        .consumed_exchange_ids
        .insert(reservation.peer_offer_id.clone(), reservation);
}

/// Recovery may find a pending file after the terminal ledger update. A
/// retained installation must still match both records before we remove it.
fn terminal_reservation_matches(
    secret: &SecretExchange,
    ledger: &Ledger,
    tombstone: &ExchangeTombstone,
) -> Result<bool> {
    let Some(state @ (ExchangeState::Cancelled | ExchangeState::Expired)) =
        parse_exchange_state(&tombstone.state)
    else {
        return Ok(false);
    };
    if secret.state == ExchangeState::Installed.as_str() {
        let peer = secret
            .peer_fingerprint
            .as_deref()
            .ok_or(KeyManagerError::InvalidExchangeArtifact)?;
        let expected = exchange_tombstone(secret, state, peer)?;
        return Ok(both_offers_reserved(ledger, &expected));
    }
    Ok(tombstone.contact_name == secret.contact_name
        && tombstone.contact_id == secret.contact_id
        && tombstone.created_at == secret.created_at
        && tombstone.expires_at == secret.expires_at
        && (tombstone.local_fingerprint.is_empty()
            || tombstone.local_fingerprint == public_fingerprint(&secret.local_public)?))
}

/// The state a durable terminal reservation already committed for this offer.
///
/// BJG-1: the terminal ledger update lands before the pending file is removed,
/// so between those two steps the retained record still carries Stage A's
/// `Installed` name while the ledger already holds the terminal decision.
/// Inspection must report the committed state — an operator reading `Installed`
/// there would believe the contact is still awaiting activation — and only for a
/// reservation the recovery sweep accepts as that record's terminal outcome.
fn terminal_reservation_state(
    secret: &SecretExchange,
    ledger: &Ledger,
) -> Result<Option<ExchangeState>> {
    let Some(tombstone) = ledger.consumed_exchange_ids.get(&secret.offer_id) else {
        return Ok(None);
    };
    if !terminal_reservation_matches(secret, ledger, tombstone)? {
        return Ok(None);
    }
    Ok(parse_exchange_state(&tombstone.state))
}

fn expire_pending_locked(workspace: &Workspace, scope_id: &str, now: i64) -> Result<()> {
    let inventory = pending_inventory(workspace, scope_id)?;
    let old_ledger = workspace.read_optional(LEDGER_FILE)?;
    let mut ledger = match old_ledger.as_deref() {
        Some(bytes) => parse_ledger(bytes, scope_id)?,
        None => empty_ledger(scope_id),
    };
    let mut expired = Vec::new();
    let mut settled = Vec::new();
    for entry in &inventory.entries {
        let secret = &entry.secret;
        if installed_reservation_matches(secret, &ledger)? {
            continue;
        }
        if let Some(reservation) = rolled_back_reservation(secret, &ledger)? {
            if secret.offer_expired_at(now) {
                retire_rolled_back_exchange(&mut ledger, reservation, ExchangeState::Expired);
                expired.push(entry);
            }
            continue;
        }
        if let Some(tombstone) = ledger.consumed_exchange_ids.get(&secret.offer_id) {
            if !terminal_reservation_matches(secret, &ledger, tombstone)? {
                return Err(KeyManagerError::OfferConflict);
            }
            settled.push(entry);
            continue;
        }
        if !matches!(secret.state.as_str(), "Prepared" | "Confirmed")
            || !secret.offer_expired_at(now)
        {
            continue;
        }
        let peer_fingerprint = secret.peer_fingerprint.as_deref().unwrap_or_default();
        let tombstone = exchange_tombstone(secret, ExchangeState::Expired, peer_fingerprint)?;
        insert_exchange_tombstone(&mut ledger, &secret.offer_id, &tombstone)?;
        if let Some(peer_offer_id) = pending_peer_offer_id(secret)? {
            insert_exchange_tombstone(&mut ledger, &peer_offer_id, &tombstone)?;
        }
        expired.push(entry);
    }
    if !expired.is_empty() {
        replace_file(workspace, LEDGER_FILE, &ledger_bytes(&ledger)?)?;
    }
    for entry in expired.into_iter().chain(settled) {
        remove_pending(workspace, &entry.secret.offer_id)?;
    }
    Ok(())
}

fn installed_reservation_matches(secret: &SecretExchange, ledger: &Ledger) -> Result<bool> {
    let Some(tombstone) = ledger.consumed_exchange_ids.get(&secret.offer_id) else {
        return Ok(false);
    };
    let Some(contact) = ledger.contacts.get(&secret.contact_name) else {
        return Ok(false);
    };
    let local_fingerprint = public_fingerprint(&secret.local_public)?;
    Ok(tombstone.state == ExchangeState::Installed.as_str()
        && tombstone.contact_name == secret.contact_name
        && tombstone.contact_id == secret.contact_id
        && tombstone.peer_fingerprint == contact.peer_fingerprint
        && (tombstone.local_offer_id.is_empty() || tombstone.local_offer_id == secret.offer_id)
        && (secret.state == ExchangeState::Prepared.as_str()
            || ((tombstone.peer_contact_id.is_empty()
                || secret.peer_contact_id.as_deref() == Some(tombstone.peer_contact_id.as_str()))
                && (tombstone.transcript.is_empty()
                    || secret.transcript.as_deref() == Some(tombstone.transcript.as_str()))))
        && contact.state == ExchangeState::Installed.as_str()
        && contact.contact_id == secret.contact_id
        && contact.generation == secret.generation
        && contact.local_fingerprint == local_fingerprint)
}

fn installed_contact_matches(
    workspace: &Workspace,
    secret: &SecretExchange,
    peer: &ValidatedPublicArtifact,
    ledger: &Ledger,
) -> Result<bool> {
    let Some(entry) = ledger.contacts.get(&secret.contact_name) else {
        return Ok(false);
    };
    let local_fingerprint = public_fingerprint(&secret.local_public)?;
    if entry.state != ExchangeState::Installed.as_str()
        || entry.contact_id != secret.contact_id
        || entry.generation != secret.generation
        || entry.peer_fingerprint != peer.public_fingerprint.as_str()
        || entry.local_fingerprint != local_fingerprint
    {
        return Ok(false);
    }

    let Some(config) = workspace.read_optional(CONFIG_FILE)? else {
        return Ok(false);
    };
    let document = parse_document(&config)?;
    let Some(contact) = document
        .table
        .get("contact")
        .and_then(Value::as_table)
        .and_then(|contacts| contacts.get(&secret.contact_name))
        .and_then(Value::as_table)
    else {
        return Ok(false);
    };
    Ok(
        contact.get("dm_chacha_public").and_then(Value::as_str) == Some(peer.public_key.as_str())
            && contact.get("my_dm_chacha_secret").and_then(Value::as_str)
                == Some(secret.local_private.expose_secret()),
    )
}

fn reconcile_installed_pending(workspace: &Workspace, scope_id: &str) -> Result<()> {
    let inventory = pending_inventory(workspace, scope_id)?;
    let Some(ledger_bytes) = workspace.read_optional(LEDGER_FILE)? else {
        return Ok(());
    };
    let ledger = parse_ledger(&ledger_bytes, scope_id)?;
    for entry in inventory.entries {
        let secret = entry.secret;
        if secret.state != ExchangeState::Confirmed.as_str()
            || !installed_reservation_matches(&secret, &ledger)?
        {
            continue;
        }
        let peer =
            validate_pending_peer(&secret)?.ok_or(KeyManagerError::InvalidExchangeArtifact)?;
        if !installed_contact_matches(workspace, &secret, &peer, &ledger)? {
            return Err(KeyManagerError::RecoveryRequired);
        }
        let mut installed = secret;
        installed.state = ExchangeState::Installed.as_str().to_owned();
        replace_pending_secret(workspace, &installed)?;
    }
    Ok(())
}

fn finalize_exchange_pending(workspace: &Workspace, journal: &JournalFile) -> Result<()> {
    if journal.operation_kind != "exchange-complete" {
        return Ok(());
    }
    if journal.peer_artifact.is_empty()
        || journal.peer_artifact.len() > MAX_PENDING_BYTES
        || !valid_hash(&journal.transcript)
        || !valid_hash(&journal.confirmed_peer_fingerprint)
    {
        return Err(KeyManagerError::RecoveryRequired);
    }
    let mut secret = read_pending_secret(workspace, &journal.offer_id, &journal.scope_id)?;
    if !matches!(
        secret.state.as_str(),
        "Prepared" | "Confirmed" | "Installed"
    ) {
        return Err(KeyManagerError::RecoveryRequired);
    }
    let (local_role, peer_role) = match secret.role.as_str() {
        "initiator_offer" => (
            ExchangeRole::InitiatorOffer,
            ExchangeRole::ResponderResponse,
        ),
        "responder_response" => (
            ExchangeRole::ResponderResponse,
            ExchangeRole::InitiatorOffer,
        ),
        _ => return Err(KeyManagerError::RecoveryRequired),
    };
    let (attestation, local_created_at) =
        public_artifact_attestation(secret.public_artifact.as_bytes(), local_role)?;
    let local = validate_public_exchange_at(
        secret.public_artifact.as_bytes(),
        local_role,
        &attestation,
        local_created_at,
    )?;
    let peer_created_at = public_artifact_created_at(journal.peer_artifact.as_bytes(), peer_role)?;
    let peer = validate_public_exchange_at(
        journal.peer_artifact.as_bytes(),
        peer_role,
        &attestation,
        peer_created_at,
    )?;
    let (initiator, responder) = if local_role == ExchangeRole::InitiatorOffer {
        (&local.canonical, &peer.canonical)
    } else {
        (&peer.canonical, &local.canonical)
    };
    if secret.contact_name != journal.contact_name
        || secret.contact_id != journal.contact_id
        || secret.generation != journal.generation
        || peer.sender_contact_id != journal.peer_contact_id
        || peer.public_fingerprint.as_str() != journal.confirmed_peer_fingerprint
        || compute_transcript(initiator, responder)? != journal.transcript
    {
        return Err(KeyManagerError::RecoveryRequired);
    }
    if secret.state != ExchangeState::Prepared.as_str()
        && (secret.peer_artifact.as_deref() != Some(journal.peer_artifact.as_str())
            || secret.transcript.as_deref() != Some(journal.transcript.as_str()))
    {
        return Err(KeyManagerError::RecoveryRequired);
    }
    secret.peer_public = Some(peer.public_key.clone());
    secret.peer_fingerprint = Some(peer.public_fingerprint.as_str().to_owned());
    secret.peer_contact_id = Some(peer.sender_contact_id.clone());
    secret.peer_artifact = Some(journal.peer_artifact.clone());
    secret.transcript = Some(journal.transcript.clone());
    secret.state = ExchangeState::Installed.as_str().to_owned();
    validate_pending_secret(&secret, &secret.offer_id, &secret.scope_id)?;
    let ledger = workspace
        .read_optional(LEDGER_FILE)?
        .ok_or(KeyManagerError::RecoveryRequired)?;
    let ledger = parse_ledger(&ledger, &journal.scope_id)?;
    if !installed_reservation_matches(&secret, &ledger)?
        || !installed_contact_matches(workspace, &secret, &peer, &ledger)?
    {
        return Err(KeyManagerError::RecoveryRequired);
    }
    replace_pending_secret(workspace, &secret)
}

fn contact_toml_for_new_contact(
    contact_name: &str,
    public: &str,
    private: &str,
) -> Result<Zeroizing<Vec<u8>>> {
    validate_contact_name(contact_name)?;
    public_fingerprint(public)?;
    let _ = private_key_bytes(private)?;
    let mut fields = Table::new();
    fields.insert(
        "dm_chacha_public".to_owned(),
        Value::String(public.to_owned()),
    );
    fields.insert(
        "my_dm_chacha_secret".to_owned(),
        Value::String(private.to_owned()),
    );
    let mut contacts = Table::new();
    contacts.insert(contact_name.to_owned(), Value::Table(fields));
    let mut document = SensitiveToml {
        table: Table::new(),
    };
    document
        .table
        .insert("contact".to_owned(), Value::Table(contacts));
    validate_document(&document.table)?;
    let rendered = serialize_table(&document.table)?;
    let check = parse_document(&rendered)?;
    let parsed_contacts = check
        .table
        .get("contact")
        .and_then(Value::as_table)
        .ok_or(KeyManagerError::InvalidToml)?;
    if parsed_contacts.len() != 1 || !parsed_contacts.contains_key(contact_name) {
        return Err(KeyManagerError::InvalidContact);
    }
    Ok(rendered)
}

fn make_initiator_secret(scope_id: &str, request: &PrepareExchange<'_>) -> Result<SecretExchange> {
    validate_offer_id(request.offer_id)?;
    validate_offer_id(request.contact_id)?;
    Ok(SecretExchange {
        schema: EXCHANGE_SCHEMA.to_owned(),
        offer_id: request.offer_id.to_owned(),
        role: ExchangeRole::InitiatorOffer.as_str().to_owned(),
        operation: ExchangeOperation::Initial.as_str().to_owned(),
        contact_id: request.contact_id.to_owned(),
        peer_contact_id: None,
        local_public: request.local_public.to_owned(),
        local_private: SecretString::from(request.local_private.to_owned()),
        peer_public: None,
        peer_fingerprint: None,
        state: ExchangeState::Prepared.as_str().to_owned(),
        scope_id: scope_id.to_owned(),
        contact_name: request.contact_name.to_owned(),
        generation: request.generation,
        created_at: request.created_at,
        expires_at: request.expires_at,
        transcript: None,
        public_artifact: String::new(),
        peer_artifact: None,
    })
}

fn make_initiator_artifact(
    secret: &SecretExchange,
    intended_peer_contact_id: Option<&str>,
    intended_peer_fingerprint: Option<&str>,
    label: Option<&str>,
    previous_fingerprint: Option<&str>,
    attestation: &CompatibilityAttestation,
) -> Result<PreparedExchange> {
    Ok(PreparedExchange {
        schema: secret.schema.clone(),
        version: EXCHANGE_SCHEMA_VERSION.to_owned(),
        artifact_role: ExchangeRole::InitiatorOffer.as_str().to_owned(),
        offer_id: secret.offer_id.clone(),
        sender_contact_id: secret.contact_id.clone(),
        intended_peer_contact_id: intended_peer_contact_id.map(|s| s.to_owned()),
        intended_peer_fingerprint: intended_peer_fingerprint.map(|s| s.to_owned()),
        generator_profile: attestation.generator_profile().to_owned(),
        binary_sha256: attestation.binary_sha256().to_owned(),
        key_format: attestation.key_format().to_owned(),
        source_revision: attestation.source_revision().to_owned(),
        public_key: secret.local_public.clone(),
        public_fingerprint: public_fingerprint(&secret.local_public)?,
        generation: secret.generation,
        created_at: secret.created_at,
        expires_at: secret.expires_at,
        label: label.map(|s| s.to_owned()),
        previous_fingerprint: previous_fingerprint.map(|s| s.to_owned()),
    })
}

fn make_responder_secret(
    scope_id: &str,
    initiator: &ValidatedPublicArtifact,
    request: &RespondExchange<'_>,
) -> Result<SecretExchange> {
    Ok(SecretExchange {
        schema: EXCHANGE_SCHEMA.to_owned(),
        offer_id: request.offer_id.to_owned(),
        role: ExchangeRole::ResponderResponse.as_str().to_owned(),
        operation: ExchangeOperation::Initial.as_str().to_owned(),
        contact_id: request.contact_id.to_owned(),
        peer_contact_id: Some(initiator.sender_contact_id.clone()),
        local_public: request.local_public.to_owned(),
        local_private: SecretString::from(request.local_private.to_owned()),
        peer_public: Some(initiator.public_key.clone()),
        peer_fingerprint: Some(initiator.public_fingerprint.as_str().to_owned()),
        state: ExchangeState::Prepared.as_str().to_owned(),
        scope_id: scope_id.to_owned(),
        contact_name: request.contact_name.to_owned(),
        generation: INITIAL_EXCHANGE_GENERATION,
        created_at: request.created_at,
        expires_at: request.expires_at,
        transcript: None,
        public_artifact: String::new(),
        peer_artifact: Some(
            String::from_utf8(initiator.canonical.clone())
                .map_err(|_| KeyManagerError::InvalidExchangeArtifact)?,
        ),
    })
}

fn make_responder_artifact(
    secret: &SecretExchange,
    initiator_offer_id: &str,
    intended_peer_contact_id: &str,
    intended_peer_fingerprint: &str,
    label: Option<&str>,
    previous_fingerprint: Option<&str>,
    attestation: &CompatibilityAttestation,
) -> Result<ResponderExchange> {
    Ok(ResponderExchange {
        schema: secret.schema.clone(),
        version: EXCHANGE_SCHEMA_VERSION.to_owned(),
        artifact_role: ExchangeRole::ResponderResponse.as_str().to_owned(),
        offer_id: secret.offer_id.clone(),
        in_reply_to: initiator_offer_id.to_owned(),
        sender_contact_id: secret.contact_id.clone(),
        intended_peer_contact_id: intended_peer_contact_id.to_owned(),
        intended_peer_fingerprint: intended_peer_fingerprint.to_owned(),
        generator_profile: attestation.generator_profile().to_owned(),
        binary_sha256: attestation.binary_sha256().to_owned(),
        key_format: attestation.key_format().to_owned(),
        source_revision: attestation.source_revision().to_owned(),
        public_key: secret.local_public.clone(),
        public_fingerprint: public_fingerprint(&secret.local_public)?,
        generation: secret.generation,
        created_at: secret.created_at,
        expires_at: secret.expires_at,
        label: label.map(|s| s.to_owned()),
        previous_fingerprint: previous_fingerprint.map(|s| s.to_owned()),
    })
}

fn prepared_result_from_secret(
    secret: &SecretExchange,
    role: ExchangeRole,
    attestation: &CompatibilityAttestation,
) -> Result<PreparedResult> {
    let parsed = validate_public_exchange_at(
        secret.public_artifact.as_bytes(),
        role,
        attestation,
        secret.created_at,
    )?;
    Ok(PreparedResult {
        offer_id: secret.offer_id.clone(),
        contact_id: secret.contact_id.clone(),
        role: role.as_str().to_owned(),
        public_artifact: secret.public_artifact.clone(),
        public_fingerprint: parsed.public_fingerprint.as_str().to_owned(),
        expires_at: secret.expires_at,
    })
}

fn replay_prepared_exchange(
    inventory: &PendingInventory,
    contact_name: &str,
    intended_peer_contact_id: Option<&str>,
    intended_peer_fingerprint: Option<&str>,
    label: Option<&str>,
    previous_fingerprint: Option<&str>,
    attestation: &CompatibilityAttestation,
) -> Result<Option<PreparedResult>> {
    let mut replay = None;
    for entry in &inventory.entries {
        if entry.secret.contact_name.to_lowercase() != contact_name.to_lowercase() {
            continue;
        }
        if entry.secret.contact_name != contact_name
            || entry.secret.role != ExchangeRole::InitiatorOffer.as_str()
        {
            return Err(KeyManagerError::ContactConflict);
        }
        let artifact: PreparedExchange = serde_json::from_str(&entry.secret.public_artifact)
            .map_err(|_| KeyManagerError::InvalidExchangeArtifact)?;
        if artifact.intended_peer_contact_id.as_deref() != intended_peer_contact_id
            || artifact.intended_peer_fingerprint.as_deref() != intended_peer_fingerprint
            || artifact.label.as_deref() != label
            || artifact.previous_fingerprint.as_deref() != previous_fingerprint
        {
            return Err(KeyManagerError::ContactConflict);
        }
        if replay.is_some() {
            return Err(KeyManagerError::RecoveryRequired);
        }
        replay = Some(prepared_result_from_secret(
            &entry.secret,
            ExchangeRole::InitiatorOffer,
            attestation,
        )?);
    }
    Ok(replay)
}

fn replay_responded_exchange(
    inventory: &PendingInventory,
    contact_name: &str,
    label: Option<&str>,
    attestation: &CompatibilityAttestation,
    initiator: &ValidatedPublicArtifact,
) -> Result<Option<PreparedResult>> {
    let mut replay = None;
    for entry in &inventory.entries {
        let peer_offer_id = pending_peer_offer_id(&entry.secret)?;
        if peer_offer_id.as_deref() == Some(initiator.offer_id.as_str()) {
            if entry.secret.role != ExchangeRole::ResponderResponse.as_str()
                || entry.secret.contact_name != contact_name
                || entry.secret.peer_artifact.as_deref()
                    != std::str::from_utf8(&initiator.canonical).ok()
            {
                return Err(KeyManagerError::OfferConflict);
            }
            let artifact: ResponderExchange =
                serde_json::from_str(&entry.secret.public_artifact)
                    .map_err(|_| KeyManagerError::InvalidExchangeArtifact)?;
            if artifact.label.as_deref() != label {
                return Err(KeyManagerError::ContactConflict);
            }
            if replay.is_some() {
                return Err(KeyManagerError::RecoveryRequired);
            }
            replay = Some(prepared_result_from_secret(
                &entry.secret,
                ExchangeRole::ResponderResponse,
                attestation,
            )?);
            continue;
        }
        if entry.secret.offer_id == initiator.offer_id {
            return Err(KeyManagerError::OfferConflict);
        }
        if entry.secret.contact_name.to_lowercase() == contact_name.to_lowercase() {
            return Err(KeyManagerError::ContactConflict);
        }
    }
    Ok(replay)
}

fn build_install_ledger_contact(
    fingerprint: &str,
    contact_id: &str,
    generation: u64,
    local_fingerprint: &str,
) -> LedgerContact {
    LedgerContact {
        state: ExchangeState::Installed.as_str().to_owned(),
        peer_fingerprint: fingerprint.to_owned(),
        generation,
        contact_id: contact_id.to_owned(),
        local_fingerprint: local_fingerprint.to_owned(),
        activation_deadline: 0,
        rollback_tx_id: String::new(),
        rollback_contact_toml_hash: String::new(),
        pending_offer_id: String::new(),
        compromised: false,
        revocation_generation: 0,
    }
}

struct ExchangeJournalRequest<'a> {
    scope_id: &'a str,
    operation: &'a str,
    contact_name: &'a str,
    contact_id: &'a str,
    offer_id: &'a str,
    peer_contact_id: Option<&'a str>,
    transcript: Option<&'a str>,
    generation: u64,
    peer_generation: u64,
    peer_artifact: Option<&'a str>,
    old_config: Option<&'a [u8]>,
    old_ledger: Option<&'a [u8]>,
    new_config: &'a [u8],
    new_ledger: &'a [u8],
    operation_kind: &'a str,
    rollback_contact_toml_hash: Option<&'a str>,
    confirmed_peer_fingerprint: Option<&'a str>,
    rollback_tx_id: Option<&'a str>,
    verification_challenge: &'a str,
    verification_proof: &'a str,
    crash_point: Option<CrashPoint>,
}

fn exchange_journal(
    workspace: &Workspace,
    request: ExchangeJournalRequest<'_>,
) -> Result<UpdateResult> {
    let config_hash = sha256(request.new_config);
    let ledger_hash = sha256(request.new_ledger);
    if request.old_config == Some(request.new_config)
        && request.old_ledger == Some(request.new_ledger)
        && request.operation_kind == "exchange-verification"
    {
        return Ok(UpdateResult {
            transaction_id: None,
            config_hash,
            ledger_hash,
            changed: false,
        });
    }
    let transaction_id = Uuid::new_v4().simple().to_string();
    let config_candidate = format!("{}/{}.toml", CANDIDATES_DIR, transaction_id);
    let ledger_candidate = format!("{}/{}.ledger.json", CANDIDATES_DIR, transaction_id);
    let journal_path = format!("{}/{}.json", TRANSACTIONS_DIR, transaction_id);
    workspace.write_new(&config_candidate, request.new_config)?;
    workspace.write_new(&ledger_candidate, request.new_ledger)?;
    validate_transaction_candidates(
        workspace,
        request.scope_id,
        &config_candidate,
        &ledger_candidate,
        &config_hash,
        &ledger_hash,
    )?;
    inject_crash(request.crash_point, CrashPoint::AfterCandidates)?;
    let mut journal = JournalFile {
        schema: "lunarwing.darkirc-transaction/v1".to_owned(),
        transaction_id: transaction_id.clone(),
        operation: request.operation.to_owned(),
        scope_id: request.scope_id.to_owned(),
        old_config_hash: request.old_config.map(sha256),
        old_ledger_hash: request.old_ledger.map(sha256),
        new_config_hash: config_hash.clone(),
        new_ledger_hash: ledger_hash.clone(),
        config_candidate: config_candidate.clone(),
        ledger_candidate: ledger_candidate.clone(),
        phase: JournalPhase::Prepared.as_str().to_owned(),
        contact_id: request.contact_id.to_owned(),
        offer_id: request.offer_id.to_owned(),
        peer_contact_id: request.peer_contact_id.unwrap_or_default().to_owned(),
        transcript: request.transcript.unwrap_or_default().to_owned(),
        generation: request.generation,
        operation_kind: request.operation_kind.to_owned(),
        rollback_contact_toml_hash: request
            .rollback_contact_toml_hash
            .unwrap_or_default()
            .to_owned(),
        confirmed_peer_fingerprint: request
            .confirmed_peer_fingerprint
            .unwrap_or_default()
            .to_owned(),
        rollback_tx_id: request.rollback_tx_id.unwrap_or_default().to_owned(),
        contact_name: request.contact_name.to_owned(),
        peer_generation: request.peer_generation,
        peer_artifact: request.peer_artifact.unwrap_or_default().to_owned(),
        verification_challenge: request.verification_challenge.to_owned(),
        verification_proof: request.verification_proof.to_owned(),
    };
    write_journal(workspace, &journal_path, &journal)?;
    inject_crash(request.crash_point, CrashPoint::AfterJournal)?;
    workspace.rename(&ledger_candidate, LEDGER_FILE)?;
    inject_crash(request.crash_point, CrashPoint::AfterLedgerRename)?;
    journal.phase = JournalPhase::LedgerCommitted.as_str().to_owned();
    replace_journal(workspace, &journal_path, &journal)?;
    inject_crash(request.crash_point, CrashPoint::AfterLedgerCommit)?;
    inject_crash(request.crash_point, CrashPoint::AfterLedger)?;
    workspace.rename(&config_candidate, CONFIG_FILE)?;
    inject_crash(request.crash_point, CrashPoint::AfterConfigRename)?;
    journal.phase = JournalPhase::ConfigCommitted.as_str().to_owned();
    replace_journal(workspace, &journal_path, &journal)?;
    inject_crash(request.crash_point, CrashPoint::AfterConfig)?;
    finish_committed_journal(workspace, &journal_path, &journal)?;
    Ok(UpdateResult {
        transaction_id: Some(transaction_id),
        config_hash,
        ledger_hash,
        changed: true,
    })
}

// ── Stage A: prepare/respond/complete/cancel ────────────────────────────────

pub struct PrepareExchange<'a> {
    pub contact_name: &'a str,
    pub offer_id: &'a str,
    pub contact_id: &'a str,
    pub local_public: &'a str,
    pub local_private: &'a str,
    pub intended_peer_contact_id: Option<&'a str>,
    pub intended_peer_fingerprint: Option<&'a str>,
    pub label: Option<&'a str>,
    pub previous_fingerprint: Option<&'a str>,
    pub generation: u64,
    pub created_at: i64,
    pub expires_at: i64,
    pub now: i64,
    pub attestation: &'a CompatibilityAttestation,
}

pub struct GeneratedExchangeMaterial {
    pub offer_id: String,
    pub contact_id: String,
    pub local_public: String,
    pub local_private: SecretString,
}

pub struct PrepareExchangeOperation<'a> {
    pub contact_name: &'a str,
    pub intended_peer_contact_id: Option<&'a str>,
    pub intended_peer_fingerprint: Option<&'a str>,
    pub label: Option<&'a str>,
    pub previous_fingerprint: Option<&'a str>,
    pub generation: u64,
    pub created_at: i64,
    pub expires_at: i64,
    pub now: i64,
    pub attestation: &'a CompatibilityAttestation,
}

pub fn prepare_exchange(
    paths: &TenantPaths,
    scope_id: &str,
    request: &PrepareExchange<'_>,
) -> Result<PreparedResult> {
    validate_prepare_request(scope_id, request)?;
    let workspace = Workspace::open(paths.clone())?;
    let _lock = workspace.lock()?;
    recover_locked(&workspace, scope_id)?;
    expire_pending_locked(&workspace, scope_id, request.now)?;
    prepare_exchange_locked(&workspace, scope_id, request)
}

pub fn prepare_exchange_with_generator<F>(
    paths: &TenantPaths,
    scope_id: &str,
    operation: &PrepareExchangeOperation<'_>,
    generator: F,
) -> Result<PreparedResult>
where
    F: FnOnce() -> Result<GeneratedExchangeMaterial>,
{
    validate_scope_id(scope_id)?;
    validate_contact_name(operation.contact_name)?;
    validate_exchange_times(operation.created_at, operation.expires_at, operation.now)?;
    require_live_exchange(operation.expires_at, operation.now)?;
    if operation.generation != INITIAL_EXCHANGE_GENERATION {
        return Err(KeyManagerError::InvalidExchangeArtifact);
    }
    if let Some(peer_contact_id) = operation.intended_peer_contact_id {
        validate_offer_id(peer_contact_id)?;
    }
    if let Some(peer_f) = operation.intended_peer_fingerprint {
        PublicFingerprint::parse(peer_f)?;
    }
    let workspace = Workspace::open(paths.clone())?;
    let _lock = workspace.lock()?;
    recover_locked(&workspace, scope_id)?;
    expire_pending_locked(&workspace, scope_id, operation.now)?;
    let inventory = pending_inventory(&workspace, scope_id)?;
    if let Some(existing) = replay_prepared_exchange(
        &inventory,
        operation.contact_name,
        operation.intended_peer_contact_id,
        operation.intended_peer_fingerprint,
        operation.label,
        operation.previous_fingerprint,
        operation.attestation,
    )? {
        return Ok(existing);
    }
    let material = generator()?;
    let request = PrepareExchange {
        contact_name: operation.contact_name,
        offer_id: &material.offer_id,
        contact_id: &material.contact_id,
        local_public: &material.local_public,
        local_private: material.local_private.expose_secret(),
        intended_peer_contact_id: operation.intended_peer_contact_id,
        intended_peer_fingerprint: operation.intended_peer_fingerprint,
        label: operation.label,
        previous_fingerprint: operation.previous_fingerprint,
        generation: operation.generation,
        created_at: operation.created_at,
        expires_at: operation.expires_at,
        now: operation.now,
        attestation: operation.attestation,
    };
    validate_prepare_request(scope_id, &request)?;
    prepare_exchange_locked(&workspace, scope_id, &request)
}

fn validate_prepare_request(scope_id: &str, request: &PrepareExchange<'_>) -> Result<()> {
    validate_scope_id(scope_id)?;
    validate_contact_name(request.contact_name)?;
    validate_offer_id(request.offer_id)?;
    validate_offer_id(request.contact_id)?;
    validate_exchange_times(request.created_at, request.expires_at, request.now)?;
    require_live_exchange(request.expires_at, request.now)?;
    if request.generation != INITIAL_EXCHANGE_GENERATION {
        return Err(KeyManagerError::InvalidExchangeArtifact);
    }
    if let Some(peer_contact_id) = request.intended_peer_contact_id {
        validate_offer_id(peer_contact_id)?;
    }
    public_fingerprint(request.local_public)?;
    private_key_bytes(request.local_private)?;
    if let Some(peer_fingerprint) = request.intended_peer_fingerprint {
        PublicFingerprint::parse(peer_fingerprint)?;
    }
    Ok(())
}

fn prepare_exchange_locked(
    workspace: &Workspace,
    scope_id: &str,
    request: &PrepareExchange<'_>,
) -> Result<PreparedResult> {
    let local_fingerprint = public_fingerprint(request.local_public)?;
    let old_ledger = workspace.read_optional(LEDGER_FILE)?;
    let ledger = match old_ledger.as_ref().map(|b| b.as_slice()) {
        Some(bytes) => parse_ledger(bytes, scope_id)?,
        None => empty_ledger(scope_id),
    };
    let inventory = pending_inventory(workspace, scope_id)?;
    if let Some(existing) = replay_prepared_exchange(
        &inventory,
        request.contact_name,
        request.intended_peer_contact_id,
        request.intended_peer_fingerprint,
        request.label,
        request.previous_fingerprint,
        request.attestation,
    )? {
        return Ok(existing);
    }
    if ledger.consumed_exchange_ids.contains_key(request.offer_id) {
        return Err(KeyManagerError::OfferConflict);
    }
    if contact_occupied(workspace, request.contact_name, &ledger)? {
        return Err(KeyManagerError::ContactConflict);
    }
    reject_pending_reservation(
        &inventory,
        request.contact_name,
        request.contact_id,
        request.offer_id,
    )?;
    reject_local_private_reuse(
        workspace,
        &inventory,
        &ledger,
        request.local_public,
        request.local_private,
    )?;
    let secret = make_initiator_secret(scope_id, request)?;
    let artifact = make_initiator_artifact(
        &secret,
        request.intended_peer_contact_id,
        request.intended_peer_fingerprint,
        request.label,
        request.previous_fingerprint,
        request.attestation,
    )?;
    let public_artifact = String::from_utf8(canonical_artifact_bytes(&artifact)?)
        .map_err(|_| KeyManagerError::InvalidExchangeArtifact)?;
    let mut secret = secret;
    secret.public_artifact.clone_from(&public_artifact);
    write_new_pending_secret(workspace, &secret, &inventory)?;
    Ok(PreparedResult {
        offer_id: request.offer_id.to_owned(),
        contact_id: request.contact_id.to_owned(),
        role: ExchangeRole::InitiatorOffer.as_str().to_owned(),
        public_artifact,
        public_fingerprint: local_fingerprint,
        expires_at: request.expires_at,
    })
}

pub struct RespondExchange<'a> {
    pub contact_name: &'a str,
    pub offer_id: &'a str,
    pub contact_id: &'a str,
    pub local_public: &'a str,
    pub local_private: &'a str,
    pub initiator_offer_id: &'a str,
    pub expected_initiator_fingerprint: &'a PublicFingerprint,
    pub label: Option<&'a str>,
    pub created_at: i64,
    pub expires_at: i64,
    pub now: i64,
    pub attestation: &'a CompatibilityAttestation,
}

pub struct RespondExchangeOperation<'a> {
    pub contact_name: &'a str,
    pub expected_initiator_fingerprint: &'a PublicFingerprint,
    pub label: Option<&'a str>,
    pub created_at: i64,
    pub expires_at: i64,
    pub now: i64,
    pub attestation: &'a CompatibilityAttestation,
}

pub fn respond_exchange(
    paths: &TenantPaths,
    scope_id: &str,
    offer_bytes: &[u8],
    request: &RespondExchange<'_>,
) -> Result<PreparedResult> {
    let initiator = validate_respond_request(scope_id, offer_bytes, request)?;
    let workspace = Workspace::open(paths.clone())?;
    let _lock = workspace.lock()?;
    recover_locked(&workspace, scope_id)?;
    expire_pending_locked(&workspace, scope_id, request.now)?;
    respond_exchange_locked(&workspace, scope_id, request, &initiator)
}

pub fn respond_exchange_with_generator<F>(
    paths: &TenantPaths,
    scope_id: &str,
    offer_bytes: &[u8],
    operation: &RespondExchangeOperation<'_>,
    generator: F,
) -> Result<PreparedResult>
where
    F: FnOnce() -> Result<GeneratedExchangeMaterial>,
{
    validate_scope_id(scope_id)?;
    validate_contact_name(operation.contact_name)?;
    validate_exchange_times(operation.created_at, operation.expires_at, operation.now)?;
    require_live_exchange(operation.expires_at, operation.now)?;
    let initiator = validate_public_exchange_at(
        offer_bytes,
        ExchangeRole::InitiatorOffer,
        operation.attestation,
        operation.now,
    )?;
    require_live_exchange(initiator.expires_at, operation.now)?;
    if initiator.generation != INITIAL_EXCHANGE_GENERATION {
        return Err(KeyManagerError::InvalidExchangeArtifact);
    }
    if initiator.public_fingerprint != *operation.expected_initiator_fingerprint {
        return Err(KeyManagerError::FingerprintMismatch);
    }
    let workspace = Workspace::open(paths.clone())?;
    let _lock = workspace.lock()?;
    recover_locked(&workspace, scope_id)?;
    expire_pending_locked(&workspace, scope_id, operation.now)?;
    let inventory = pending_inventory(&workspace, scope_id)?;
    if let Some(existing) = replay_responded_exchange(
        &inventory,
        operation.contact_name,
        operation.label,
        operation.attestation,
        &initiator,
    )? {
        return Ok(existing);
    }
    let material = generator()?;
    let request = RespondExchange {
        contact_name: operation.contact_name,
        offer_id: &material.offer_id,
        contact_id: &material.contact_id,
        local_public: &material.local_public,
        local_private: material.local_private.expose_secret(),
        initiator_offer_id: &initiator.offer_id,
        expected_initiator_fingerprint: operation.expected_initiator_fingerprint,
        label: operation.label,
        created_at: operation.created_at,
        expires_at: operation.expires_at,
        now: operation.now,
        attestation: operation.attestation,
    };
    let validated_initiator = validate_respond_request(scope_id, offer_bytes, &request)?;
    respond_exchange_locked(&workspace, scope_id, &request, &validated_initiator)
}

fn validate_respond_request(
    scope_id: &str,
    offer_bytes: &[u8],
    request: &RespondExchange<'_>,
) -> Result<ValidatedPublicArtifact> {
    validate_scope_id(scope_id)?;
    validate_contact_name(request.contact_name)?;
    validate_offer_id(request.offer_id)?;
    validate_offer_id(request.contact_id)?;
    validate_offer_id(request.initiator_offer_id)?;
    validate_exchange_times(request.created_at, request.expires_at, request.now)?;
    require_live_exchange(request.expires_at, request.now)?;
    public_fingerprint(request.local_public)?;
    private_key_bytes(request.local_private)?;
    let initiator = validate_public_exchange_at(
        offer_bytes,
        ExchangeRole::InitiatorOffer,
        request.attestation,
        request.now,
    )?;
    require_live_exchange(initiator.expires_at, request.now)?;
    // Each artifact has an independently bounded lifetime. A delayed but still-live
    // initiator offer must not become unusable merely because the responder's fresh
    // expiry extends beyond it; completion rechecks both artifacts at that time.
    if initiator.offer_id != request.initiator_offer_id
        || initiator.generation != INITIAL_EXCHANGE_GENERATION
    {
        return Err(KeyManagerError::InvalidExchangeArtifact);
    }
    if initiator.public_fingerprint != *request.expected_initiator_fingerprint {
        return Err(KeyManagerError::FingerprintMismatch);
    }
    Ok(initiator)
}

fn respond_exchange_locked(
    workspace: &Workspace,
    scope_id: &str,
    request: &RespondExchange<'_>,
    initiator: &ValidatedPublicArtifact,
) -> Result<PreparedResult> {
    let local_fingerprint = public_fingerprint(request.local_public)?;
    let old_ledger = workspace.read_optional(LEDGER_FILE)?;
    let ledger = match old_ledger.as_ref().map(|b| b.as_slice()) {
        Some(bytes) => parse_ledger(bytes, scope_id)?,
        None => empty_ledger(scope_id),
    };
    let inventory = pending_inventory(workspace, scope_id)?;
    if let Some(existing) = replay_responded_exchange(
        &inventory,
        request.contact_name,
        request.label,
        request.attestation,
        initiator,
    )? {
        return Ok(existing);
    }
    if initiator
        .intended_peer_contact_id
        .as_deref()
        .is_some_and(|id| id != request.contact_id)
        || initiator
            .intended_peer_fingerprint
            .as_ref()
            .is_some_and(|fingerprint| fingerprint.as_str() != local_fingerprint)
    {
        return Err(KeyManagerError::InvalidExchangeArtifact);
    }
    if request.offer_id == initiator.offer_id
        || ledger.consumed_exchange_ids.contains_key(request.offer_id)
        || ledger
            .consumed_exchange_ids
            .contains_key(&initiator.offer_id)
    {
        return Err(KeyManagerError::OfferConflict);
    }
    if contact_occupied(workspace, request.contact_name, &ledger)? {
        return Err(KeyManagerError::ContactConflict);
    }
    reject_pending_reservation(
        &inventory,
        request.contact_name,
        request.contact_id,
        request.offer_id,
    )?;
    reject_local_private_reuse(
        workspace,
        &inventory,
        &ledger,
        request.local_public,
        request.local_private,
    )?;
    let secret = make_responder_secret(scope_id, initiator, request)?;
    let artifact = make_responder_artifact(
        &secret,
        &initiator.offer_id,
        &initiator.sender_contact_id,
        initiator.public_fingerprint.as_str(),
        request.label,
        None,
        request.attestation,
    )?;
    let public_artifact = String::from_utf8(canonical_artifact_bytes(&artifact)?)
        .map_err(|_| KeyManagerError::InvalidExchangeArtifact)?;
    let mut secret = secret;
    secret.public_artifact.clone_from(&public_artifact);
    write_new_pending_secret(workspace, &secret, &inventory)?;
    Ok(PreparedResult {
        offer_id: request.offer_id.to_owned(),
        contact_id: request.contact_id.to_owned(),
        role: ExchangeRole::ResponderResponse.as_str().to_owned(),
        public_artifact,
        public_fingerprint: local_fingerprint,
        expires_at: request.expires_at,
    })
}

pub struct CompleteExchange<'a> {
    pub exchange_id: &'a str,
    pub contact_name: &'a str,
    pub expected_peer_fingerprint: &'a PublicFingerprint,
    pub defer_apply: bool,
    pub now: i64,
    pub attestation: &'a CompatibilityAttestation,
}

fn installed_status(secret: &SecretExchange) -> Result<ExchangeStatus> {
    Ok(ExchangeStatus {
        contact_name: secret.contact_name.clone(),
        contact_id: secret.contact_id.clone(),
        offer_id: secret.offer_id.clone(),
        state: ExchangeState::Installed.as_str().to_owned(),
        peer_fingerprint: secret
            .peer_fingerprint
            .clone()
            .ok_or(KeyManagerError::InvalidExchangeArtifact)?,
        created_at: secret.created_at,
        expires_at: secret.expires_at,
        confirmed_at: Some(secret.created_at),
        installed_at: Some(secret.created_at),
        activation_deadline: None,
    })
}

pub fn complete_exchange(
    paths: &TenantPaths,
    scope_id: &str,
    peer_artifact_bytes: &[u8],
    request: &CompleteExchange<'_>,
) -> Result<ExchangeStatus> {
    complete_exchange_with_crash(paths, scope_id, peer_artifact_bytes, request, None)
}

fn complete_exchange_with_crash(
    paths: &TenantPaths,
    scope_id: &str,
    peer_artifact_bytes: &[u8],
    request: &CompleteExchange<'_>,
    crash_point: Option<CrashPoint>,
) -> Result<ExchangeStatus> {
    validate_scope_id(scope_id)?;
    validate_offer_id(request.exchange_id)?;
    validate_contact_name(request.contact_name)?;
    if !request.defer_apply {
        return Err(KeyManagerError::InvalidExchangeState);
    }
    let workspace = Workspace::open(paths.clone())?;
    let _lock = workspace.lock()?;
    recover_locked(&workspace, scope_id)?;
    expire_pending_locked(&workspace, scope_id, request.now)?;
    let secret = read_pending_secret(&workspace, request.exchange_id, scope_id)?;
    if secret.scope_id != scope_id {
        return Err(KeyManagerError::ScopeConflict);
    }
    if secret.contact_name != request.contact_name {
        return Err(KeyManagerError::ContactConflict);
    }
    let old_ledger = workspace.read_optional(LEDGER_FILE)?;
    let mut ledger = match old_ledger.as_ref().map(|bytes| bytes.as_slice()) {
        Some(bytes) => parse_ledger(bytes, scope_id)?,
        None => empty_ledger(scope_id),
    };
    let pending_marked_installed = secret.state == ExchangeState::Installed.as_str();
    let was_installed =
        pending_marked_installed || installed_reservation_matches(&secret, &ledger)?;
    let validation_now = if was_installed {
        secret.created_at
    } else {
        request.now
    };
    validate_exchange_times(secret.created_at, secret.expires_at, validation_now)?;
    if !was_installed {
        require_live_exchange(secret.expires_at, request.now)?;
    }
    let expected_role = match secret.role.as_str() {
        "initiator_offer" => ExchangeRole::ResponderResponse,
        "responder_response" => ExchangeRole::InitiatorOffer,
        _ => return Err(KeyManagerError::InvalidExchangeArtifact),
    };
    let peer_validation_now = if was_installed {
        public_artifact_created_at(peer_artifact_bytes, expected_role)?
    } else {
        request.now
    };
    let peer = validate_public_exchange_at(
        peer_artifact_bytes,
        expected_role,
        request.attestation,
        peer_validation_now,
    )?;
    if !was_installed {
        require_live_exchange(peer.expires_at, request.now)?;
    }
    if peer.generation != INITIAL_EXCHANGE_GENERATION {
        return Err(KeyManagerError::InvalidExchangeArtifact);
    }
    if peer.public_fingerprint != *request.expected_peer_fingerprint {
        return Err(KeyManagerError::FingerprintMismatch);
    }
    if pending_marked_installed {
        if secret.peer_artifact.as_deref() != std::str::from_utf8(&peer.canonical).ok() {
            return Err(KeyManagerError::OfferConflict);
        }
    } else if !matches!(secret.state.as_str(), "Prepared" | "Confirmed") {
        return Err(KeyManagerError::InvalidExchangeState);
    }
    let local_fingerprint = PublicFingerprint::from_encoded_public_key(&secret.local_public)?;
    let local_artifact = match secret.role.as_str() {
        "initiator_offer" => {
            if peer.in_reply_to.as_deref() != Some(secret.offer_id.as_str())
                || peer.intended_peer_contact_id.as_deref() != Some(secret.contact_id.as_str())
                || peer.intended_peer_fingerprint.as_ref() != Some(&local_fingerprint)
            {
                return Err(KeyManagerError::InvalidExchangeArtifact);
            }
            let local = validate_public_exchange_at(
                secret.public_artifact.as_bytes(),
                ExchangeRole::InitiatorOffer,
                request.attestation,
                validation_now,
            )?;
            if local
                .intended_peer_contact_id
                .as_deref()
                .is_some_and(|id| id != peer.sender_contact_id)
                || local
                    .intended_peer_fingerprint
                    .as_ref()
                    .is_some_and(|fingerprint| fingerprint != &peer.public_fingerprint)
            {
                return Err(KeyManagerError::InvalidExchangeArtifact);
            }
            local
        }
        "responder_response" => {
            let stored_peer = secret
                .peer_artifact
                .as_deref()
                .ok_or(KeyManagerError::InvalidExchangeArtifact)?;
            if stored_peer.as_bytes() != peer.canonical
                || secret.peer_contact_id.as_deref() != Some(peer.sender_contact_id.as_str())
                || peer.offer_id
                    != validate_public_exchange_at(
                        stored_peer.as_bytes(),
                        ExchangeRole::InitiatorOffer,
                        request.attestation,
                        validation_now,
                    )?
                    .offer_id
            {
                return Err(KeyManagerError::InvalidExchangeArtifact);
            }
            let local = validate_public_exchange_at(
                secret.public_artifact.as_bytes(),
                ExchangeRole::ResponderResponse,
                request.attestation,
                validation_now,
            )?;
            if local.in_reply_to.as_deref() != Some(peer.offer_id.as_str())
                || local.intended_peer_contact_id.as_deref()
                    != Some(peer.sender_contact_id.as_str())
                || local.intended_peer_fingerprint.as_ref() != Some(&peer.public_fingerprint)
            {
                return Err(KeyManagerError::InvalidExchangeArtifact);
            }
            local
        }
        _ => return Err(KeyManagerError::InvalidExchangeArtifact),
    };
    let (initiator, responder) = if secret.role == ExchangeRole::InitiatorOffer.as_str() {
        (&local_artifact.canonical, &peer.canonical)
    } else {
        (&peer.canonical, &local_artifact.canonical)
    };
    let transcript = compute_transcript(initiator, responder)?;
    if peer.offer_id == secret.offer_id {
        return Err(KeyManagerError::OfferConflict);
    }
    let mut confirmed_secret = secret.clone();
    confirmed_secret.peer_public = Some(peer.public_key.clone());
    confirmed_secret.peer_fingerprint = Some(peer.public_fingerprint.as_str().to_owned());
    confirmed_secret.peer_contact_id = Some(peer.sender_contact_id.clone());
    confirmed_secret.peer_artifact = Some(
        String::from_utf8(peer.canonical.clone())
            .map_err(|_| KeyManagerError::InvalidExchangeArtifact)?,
    );
    confirmed_secret.transcript = Some(transcript.clone());
    confirmed_secret.state = ExchangeState::Confirmed.as_str().to_owned();
    if secret.state == ExchangeState::Confirmed.as_str()
        && (secret.peer_public != confirmed_secret.peer_public
            || secret.peer_fingerprint != confirmed_secret.peer_fingerprint
            || secret.peer_contact_id != confirmed_secret.peer_contact_id
            || secret.peer_artifact != confirmed_secret.peer_artifact
            || secret.transcript != confirmed_secret.transcript)
    {
        return Err(KeyManagerError::OfferConflict);
    }
    let old_config = workspace.read_optional(CONFIG_FILE)?;
    let installed_tombstone = exchange_tombstone(
        &confirmed_secret,
        ExchangeState::Installed,
        peer.public_fingerprint.as_str(),
    )?;
    if ledger.contacts.contains_key(&secret.contact_name) {
        if !both_offers_reserved(&ledger, &installed_tombstone)
            || !installed_contact_matches(&workspace, &secret, &peer, &ledger)?
        {
            return Err(KeyManagerError::ContactConflict);
        }
        let mut post_secret = confirmed_secret.clone();
        post_secret.peer_public = Some(peer.public_key.clone());
        post_secret.peer_fingerprint = Some(peer.public_fingerprint.as_str().to_owned());
        post_secret.peer_contact_id = Some(peer.sender_contact_id.clone());
        post_secret.peer_artifact = Some(
            String::from_utf8(peer.canonical.clone())
                .map_err(|_| KeyManagerError::InvalidExchangeArtifact)?,
        );
        post_secret.transcript = Some(transcript);
        post_secret.state = ExchangeState::Installed.as_str().to_owned();
        if !pending_marked_installed {
            replace_pending_secret(&workspace, &post_secret)?;
        }
        return installed_status(&post_secret);
    }
    if was_installed {
        return Err(KeyManagerError::InvalidLedger);
    }
    let candidate = match old_config.as_ref() {
        Some(config) => {
            let rendered = contact_toml_for_new_contact(
                &secret.contact_name,
                &peer.public_key,
                secret.local_private.expose_secret(),
            )?;
            let source = parse_document(&rendered)?;
            let mut target = parse_document(config)?;
            let target_contacts = target
                .table
                .entry("contact".to_owned())
                .or_insert_with(|| Value::Table(Table::new()));
            let target_contacts = target_contacts
                .as_table_mut()
                .ok_or(KeyManagerError::InvalidToml)?;
            if target_contacts.contains_key(&secret.contact_name) {
                return Err(KeyManagerError::ContactConflict);
            }
            let source_contacts = source
                .table
                .get("contact")
                .and_then(Value::as_table)
                .ok_or(KeyManagerError::InvalidToml)?;
            if source_contacts.len() != 1 {
                return Err(KeyManagerError::InvalidToml);
            }
            let value = source_contacts
                .get(&secret.contact_name)
                .ok_or(KeyManagerError::InvalidContact)?
                .clone();
            target_contacts.insert(secret.contact_name.clone(), value);
            validate_document(&target.table)?;
            serialize_table(&target.table)?
        }
        None => contact_toml_for_new_contact(
            &secret.contact_name,
            &peer.public_key,
            secret.local_private.expose_secret(),
        )?,
    };
    let contact = build_install_ledger_contact(
        peer.public_fingerprint.as_str(),
        &secret.contact_id,
        secret.generation,
        local_fingerprint.as_str(),
    );
    append_ledger_contact(&mut ledger, &secret.contact_name, contact)?;
    insert_exchange_tombstone(&mut ledger, &secret.offer_id, &installed_tombstone)?;
    insert_exchange_tombstone(&mut ledger, &peer.offer_id, &installed_tombstone)?;
    let new_ledger = ledger_bytes(&ledger)?;
    exchange_journal(
        &workspace,
        ExchangeJournalRequest {
            scope_id,
            operation: "exchange-complete",
            contact_name: &secret.contact_name,
            contact_id: &secret.contact_id,
            offer_id: &secret.offer_id,
            peer_contact_id: Some(&peer.sender_contact_id),
            transcript: Some(&transcript),
            generation: secret.generation,
            peer_generation: peer.generation,
            peer_artifact: confirmed_secret.peer_artifact.as_deref(),
            old_config: old_config.as_ref().map(|bytes| bytes.as_slice()),
            old_ledger: old_ledger.as_ref().map(|bytes| bytes.as_slice()),
            new_config: &candidate,
            new_ledger: &new_ledger,
            operation_kind: "exchange-complete",
            rollback_contact_toml_hash: None,
            confirmed_peer_fingerprint: Some(peer.public_fingerprint.as_str()),
            rollback_tx_id: None,
            verification_challenge: "",
            verification_proof: "",
            crash_point,
        },
    )?;
    let mut post_secret = confirmed_secret;
    post_secret.peer_public = Some(peer.public_key);
    post_secret.peer_fingerprint = Some(peer.public_fingerprint.as_str().to_owned());
    post_secret.peer_contact_id = Some(peer.sender_contact_id);
    post_secret.peer_artifact = Some(
        String::from_utf8(peer.canonical).map_err(|_| KeyManagerError::InvalidExchangeArtifact)?,
    );
    post_secret.transcript = Some(transcript);
    post_secret.state = ExchangeState::Installed.as_str().to_owned();
    replace_pending_secret(&workspace, &post_secret)?;
    installed_status(&post_secret)
}

pub fn cancel_exchange(
    paths: &TenantPaths,
    scope_id: &str,
    exchange_id: &str,
) -> Result<ExchangeStatus> {
    cancel_exchange_at(paths, scope_id, exchange_id, unix_now()?)
}

pub fn cancel_exchange_at(
    paths: &TenantPaths,
    scope_id: &str,
    exchange_id: &str,
    now: i64,
) -> Result<ExchangeStatus> {
    validate_scope_id(scope_id)?;
    validate_offer_id(exchange_id)?;
    let workspace = Workspace::open(paths.clone())?;
    let _lock = workspace.lock()?;
    recover_locked(&workspace, scope_id)?;
    expire_pending_locked(&workspace, scope_id, now)?;
    let old_ledger = workspace.read_optional(LEDGER_FILE)?;
    let mut ledger = match old_ledger.as_deref() {
        Some(bytes) => parse_ledger(bytes, scope_id)?,
        None => empty_ledger(scope_id),
    };
    if let Some(tombstone) = ledger.consumed_exchange_ids.get(exchange_id).cloned() {
        if tombstone.state != ExchangeState::Cancelled.as_str() {
            return Err(KeyManagerError::InvalidExchangeState);
        }
        remove_pending(&workspace, exchange_id)?;
        return Ok(ExchangeStatus {
            contact_name: tombstone.contact_name,
            contact_id: tombstone.contact_id,
            offer_id: exchange_id.to_owned(),
            state: tombstone.state,
            peer_fingerprint: tombstone.peer_fingerprint,
            created_at: tombstone.created_at,
            expires_at: tombstone.expires_at,
            confirmed_at: None,
            installed_at: None,
            activation_deadline: None,
        });
    }
    let secret = read_pending_secret(&workspace, exchange_id, scope_id)?;
    if !matches!(secret.state.as_str(), "Prepared" | "Confirmed") {
        return Err(KeyManagerError::InvalidExchangeState);
    }
    let contact_name = secret.contact_name.clone();
    let contact_id = secret.contact_id.clone();
    let offer_id = secret.offer_id.clone();
    let created_at = secret.created_at;
    let expires_at = secret.expires_at;
    let peer_fingerprint = secret.peer_fingerprint.clone().unwrap_or_default();
    let tombstone = exchange_tombstone(&secret, ExchangeState::Cancelled, &peer_fingerprint)?;
    insert_exchange_tombstone(&mut ledger, exchange_id, &tombstone)?;
    if let Some(peer) = validate_pending_peer(&secret)? {
        insert_exchange_tombstone(&mut ledger, &peer.offer_id, &tombstone)?;
    }
    replace_file(&workspace, LEDGER_FILE, &ledger_bytes(&ledger)?)?;
    remove_pending(&workspace, exchange_id)?;
    Ok(ExchangeStatus {
        contact_name,
        contact_id,
        offer_id,
        state: ExchangeState::Cancelled.as_str().to_owned(),
        peer_fingerprint,
        created_at,
        expires_at,
        confirmed_at: None,
        installed_at: None,
        activation_deadline: None,
    })
}

// ── Stage B: local activation ───────────────────────────────────────────────
//
// Stage A leaves an `Installed` contact whose config and ledger are committed
// but whose service was never health-checked. Stage B drives exactly two
// transitions out of that state, and only these two:
//
//   Installed ──begin_activation──▶ activation intent (snapshot held)
//       ├──confirm_activation(Healthy)───▶ LocallyActivated (record retired)
//       └──confirm_activation(Unhealthy)─▶ RolledBack      (contact removed)
//
// The health verdict is supplied by the caller rather than measured here. This
// module owns tenant state and must not restart a service or open an
// authenticated adapter connection itself — mt-admin owns every init and
// lifecycle path. That split is what makes the transition testable and what
// keeps the migration gate honest for the whole window in between.
//
// Neither transition infers anything about the peer. `LocallyActivated` means
// only that this tenant's own daemon and adapter passed the strict check.

/// The strict health verdict for a local activation attempt.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ActivationHealth {
    /// The tenant daemon and adapter both passed the strict health contract.
    Healthy,
    /// The strict health contract did not pass; activation must roll back.
    Unhealthy,
}

/// Outcome of a confirmed activation attempt.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ActivationOutcome {
    /// The contact advanced to `LocallyActivated` and its pending record retired.
    Activated,
    /// The failed contact was removed from the current config and marked `RolledBack`.
    RolledBack,
}

/// What `begin_activation` recorded, for the caller's health gate.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ActivationIntent {
    pub contact_name: String,
    pub contact_id: String,
    pub offer_id: String,
    pub transaction_id: String,
    pub peer_fingerprint: String,
    /// POSIX deadline for the health verdict. Past it the intent may only be
    /// rolled back, never activated.
    pub activation_deadline: i64,
    /// Digest of the bytes validated under the lock that created this intent.
    pub config_sha256: String,
}

impl ActivationIntent {
    /// Status for an activation intent that has been resolved.
    fn status(&self, state: ExchangeState, secret: &SecretExchange) -> ExchangeStatus {
        ExchangeStatus {
            contact_name: self.contact_name.clone(),
            contact_id: self.contact_id.clone(),
            offer_id: self.offer_id.clone(),
            state: state.as_str().to_owned(),
            peer_fingerprint: self.peer_fingerprint.clone(),
            created_at: secret.created_at,
            expires_at: secret.expires_at,
            confirmed_at: Some(secret.created_at),
            installed_at: Some(secret.created_at),
            activation_deadline: Some(self.activation_deadline),
        }
    }
}

/// Outcome of an explicit resolution of a rolled-back activation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RolledBackResolution {
    /// The same transcript was reinstalled and the contact is `Installed` again.
    Retried,
    /// The exchange was cancelled and its pending record retired.
    Cancelled,
}

/// Render the active config with exactly one contact removed.
///
/// A rollback reverts only the contact whose activation failed, against the
/// configuration as it stands when the decision is made. BJC-1: restoring a
/// whole-file snapshot taken at `begin_activation` silently dropped any contact
/// installed during the activation window while its ledger entry stayed
/// settled.
fn config_without_contact(config: &[u8], contact_name: &str) -> Result<Zeroizing<Vec<u8>>> {
    let mut document = parse_document(config)?;
    validate_document(&document.table)?;
    let contacts = document
        .table
        .get_mut("contact")
        .and_then(Value::as_table_mut)
        .ok_or(KeyManagerError::ContactNotFound)?;
    let mut removed = contacts
        .remove(contact_name)
        .ok_or(KeyManagerError::ContactNotFound)?;
    zeroize_value(&mut removed);
    let rendered = serialize_table(&document.table)?;
    let check = parse_document(&rendered)?;
    validate_document(&check.table)?;
    validate_contact_uniqueness(&rendered)?;
    Ok(rendered)
}

/// Render the active config with one contact inserted.
///
/// A retry reinstalls exactly the contact a rollback removed, against the
/// current configuration, so an intervening install survives it too.
fn config_with_contact(
    config: &[u8],
    contact_name: &str,
    peer_public: &str,
    local_private: &str,
) -> Result<Zeroizing<Vec<u8>>> {
    let mut document = parse_document(config)?;
    validate_document(&document.table)?;
    let rendered = contact_toml_for_new_contact(contact_name, peer_public, local_private)?;
    let source = parse_document(&rendered)?;
    let contacts = document
        .table
        .entry("contact".to_owned())
        .or_insert_with(|| Value::Table(Table::new()))
        .as_table_mut()
        .ok_or(KeyManagerError::InvalidToml)?;
    if contacts.contains_key(contact_name) {
        return Err(KeyManagerError::ContactConflict);
    }
    let value = source
        .table
        .get("contact")
        .and_then(Value::as_table)
        .and_then(|table| table.get(contact_name))
        .cloned()
        .ok_or(KeyManagerError::InvalidContact)?;
    contacts.insert(contact_name.to_owned(), value);
    validate_document(&document.table)?;
    let rendered = serialize_table(&document.table)?;
    let check = parse_document(&rendered)?;
    validate_document(&check.table)?;
    validate_contact_uniqueness(&rendered)?;
    Ok(rendered)
}

/// Read the one `Installed` pending record an activation targets.
fn installed_pending_for_activation(
    workspace: &Workspace,
    scope_id: &str,
    exchange_id: &str,
) -> Result<SecretExchange> {
    let secret = read_pending_secret(workspace, exchange_id, scope_id)?;
    if secret.state != ExchangeState::Installed.as_str() {
        return Err(KeyManagerError::InvalidExchangeState);
    }
    Ok(secret)
}

/// Resolve the ledger contact an activation targets, proving it sits at Stage
/// A's terminal state with no other transition already in flight for it.
fn activation_target_contact(
    ledger: &Ledger,
    secret: &SecretExchange,
) -> Result<(String, LedgerContact)> {
    let Some(contact) = ledger.contacts.get(&secret.contact_name) else {
        return Err(KeyManagerError::ContactNotFound);
    };
    if contact.state != ExchangeState::Installed.as_str()
        || contact.contact_id != secret.contact_id
        || contact.generation != secret.generation
        || contact.activation_deadline != 0
        || !contact.rollback_tx_id.is_empty()
        || !contact.rollback_contact_toml_hash.is_empty()
    {
        return Err(KeyManagerError::InvalidExchangeState);
    }
    Ok((secret.contact_name.clone(), contact.clone()))
}

/// Resolve the contact a recorded activation intent belongs to.
///
/// The intent deliberately leaves the state name at `Installed` and moves only
/// the stage columns, so this is the inverse of `activation_target_contact`:
/// it requires those columns to be populated rather than empty. A contact with
/// no recorded intent is refused, which is what stops a second transition from
/// opening on the same contact.
fn recorded_activation_contact(
    ledger: &Ledger,
    secret: &SecretExchange,
) -> Result<(String, LedgerContact)> {
    let Some(contact) = ledger.contacts.get(&secret.contact_name) else {
        return Err(KeyManagerError::ContactNotFound);
    };
    if contact.state != ExchangeState::Installed.as_str()
        || contact.contact_id != secret.contact_id
        || contact.generation != secret.generation
        || contact.activation_deadline == 0
        || contact.rollback_tx_id.is_empty()
        || contact.rollback_contact_toml_hash.is_empty()
    {
        return Err(KeyManagerError::InvalidExchangeState);
    }
    Ok((secret.contact_name.clone(), contact.clone()))
}

/// Read and verify the bounded rollback snapshot for one activation intent.
fn rollback_snapshot_bytes(
    workspace: &Workspace,
    transaction_id: &str,
    contact: &LedgerContact,
) -> Result<Zeroizing<Vec<u8>>> {
    validate_transaction_id(transaction_id)?;
    let path = format!("{ROLLBACK_DIR}/{transaction_id}.toml");
    let bytes = workspace.read_required(&path)?;
    if sha256(&bytes) != contact.rollback_contact_toml_hash {
        return Err(KeyManagerError::RecoveryRequired);
    }
    let document = parse_document(&bytes)?;
    validate_document(&document.table)?;
    Ok(bytes)
}

/// Record a durable activation intent: hold the bounded previous-config
/// snapshot and mark the contact's stage columns.
///
/// The active config and the contact's own ledger fields stay byte-identical;
/// only the stage columns move. The intent is a normal journaled transaction,
/// so a crash at any point recovers through `recover_locked` and leaves either
/// the pre-activation state or the intent, never a half-written one.
pub fn begin_activation(
    paths: &TenantPaths,
    scope_id: &str,
    exchange_id: &str,
    now: i64,
) -> Result<ActivationIntent> {
    begin_activation_with_crash(paths, scope_id, exchange_id, now, None)
}

fn begin_activation_with_crash(
    paths: &TenantPaths,
    scope_id: &str,
    exchange_id: &str,
    now: i64,
    crash_point: Option<CrashPoint>,
) -> Result<ActivationIntent> {
    validate_scope_id(scope_id)?;
    validate_offer_id(exchange_id)?;
    if now < 0 {
        return Err(KeyManagerError::InvalidExchangeState);
    }
    let workspace = Workspace::open(paths.clone())?;
    let _lock = workspace.lock()?;
    recover_locked(&workspace, scope_id)?;
    expire_pending_locked(&workspace, scope_id, now)?;

    let secret = installed_pending_for_activation(&workspace, scope_id, exchange_id)?;
    let old_ledger = workspace.read_required(LEDGER_FILE)?;
    let old_config = workspace.read_required(CONFIG_FILE)?;
    let mut ledger = parse_ledger(&old_ledger, scope_id)?;
    // One intent per tenant keeps the intent-scoped digest read unambiguous:
    // every live rollback snapshot belongs to the exchange being confirmed.
    // BJY-1: `contact_has_stage_intent` is the shared predicate both stages
    // apply, so an outstanding Stage C verification blocks a new activation
    // exactly the way an outstanding Stage B activation blocks a verification.
    if ledger.contacts.values().any(contact_has_stage_intent) {
        return Err(KeyManagerError::InvalidExchangeState);
    }
    if !installed_reservation_matches(&secret, &ledger)? {
        return Err(KeyManagerError::InvalidExchangeState);
    }
    let peer = validate_pending_peer(&secret)?.ok_or(KeyManagerError::InvalidExchangeArtifact)?;
    let (contact_name, contact) = activation_target_contact(&ledger, &secret)?;
    if !installed_contact_matches(&workspace, &secret, &peer, &ledger)? {
        return Err(KeyManagerError::RecoveryRequired);
    }
    // BJC-1: the activation window may span another contact's install, so
    // refuse to open an intent on a configuration that already disagrees with
    // the ledger rather than resolving it against a stale snapshot later.
    contacts_agree_with_ledger(&old_config, &ledger)?;

    // The snapshot bounds this contact's rollback: it records which contact to
    // revert and the config hash the intent was opened against. The revert
    // itself is recomputed from the current config, so an intervening install
    // cannot be undone by this decision.
    let previous_config = config_without_contact(&old_config, &contact_name)?;
    let deadline = now.saturating_add(ACTIVATION_WINDOW_SECONDS);
    let transaction_id = Uuid::new_v4().simple().to_string();
    let snapshot = format!("{ROLLBACK_DIR}/{transaction_id}.toml");
    workspace.write_new(&snapshot, &previous_config)?;
    let previous_config_hash = sha256(&previous_config);

    let mut intent_contact = contact;
    intent_contact.activation_deadline = deadline;
    intent_contact.rollback_tx_id = transaction_id.clone();
    intent_contact.rollback_contact_toml_hash = previous_config_hash.clone();
    ledger.contacts.insert(contact_name.clone(), intent_contact);

    let new_ledger = ledger_bytes(&ledger)?;
    exchange_journal(
        &workspace,
        ExchangeJournalRequest {
            scope_id,
            operation: "exchange-activation",
            contact_name: &contact_name,
            contact_id: &secret.contact_id,
            offer_id: &secret.offer_id,
            peer_contact_id: secret.peer_contact_id.as_deref(),
            transcript: secret.transcript.as_deref(),
            generation: secret.generation,
            peer_generation: peer.generation,
            peer_artifact: secret.peer_artifact.as_deref(),
            old_config: Some(&old_config),
            old_ledger: Some(&old_ledger),
            new_config: &old_config,
            new_ledger: &new_ledger,
            operation_kind: "exchange-activation",
            // BJC-3: name the snapshot in the journal so recovery can retire it
            // after a crash between the commit and the cleanup.
            rollback_contact_toml_hash: Some(&previous_config_hash),
            confirmed_peer_fingerprint: Some(peer.public_fingerprint.as_str()),
            rollback_tx_id: Some(&transaction_id),
            verification_challenge: "",
            verification_proof: "",
            crash_point,
        },
    )?;

    Ok(ActivationIntent {
        contact_name,
        contact_id: secret.contact_id,
        offer_id: secret.offer_id,
        transaction_id,
        peer_fingerprint: peer.public_fingerprint.as_str().to_owned(),
        activation_deadline: deadline,
        config_sha256: sha256(&old_config),
    })
}

/// The state a resolved activation leaves its contact in.
fn resolved_activation_state(health: ActivationHealth) -> ExchangeState {
    match health {
        ActivationHealth::Healthy => ExchangeState::LocallyActivated,
        ActivationHealth::Unhealthy => ExchangeState::RolledBack,
    }
}

/// Clear the stage columns an activation intent populated.
///
/// The intent deliberately keeps the settled `Installed` name and moves only
/// these columns, so resolving it must move them back: a leftover deadline or
/// rollback reference would keep the contact unsettled for every migration
/// caller even after the decision is made.
fn resolved_contact(contact: LedgerContact, state: ExchangeState) -> LedgerContact {
    LedgerContact {
        state: state.as_str().to_owned(),
        activation_deadline: 0,
        rollback_tx_id: String::new(),
        rollback_contact_toml_hash: String::new(),
        ..contact
    }
}

/// The config a resolved activation commits.
///
/// A healthy verdict keeps the active config untouched. A rollback reverts only
/// this contact against the current config, and BJC-1 requires every other
/// contact to still agree with the ledger afterwards.
fn resolved_activation_config(
    workspace: &Workspace,
    old_config: &[u8],
    contact_name: &str,
    contact: &LedgerContact,
    ledger: &Ledger,
    healthy: bool,
) -> Result<Zeroizing<Vec<u8>>> {
    if healthy {
        return Ok(Zeroizing::new(old_config.to_vec()));
    }
    // The bounded snapshot must still be the one this intent recorded; a
    // mismatched or missing snapshot fails closed rather than reverting blind.
    rollback_snapshot_bytes(workspace, &contact.rollback_tx_id, contact)?;
    let reverted = config_without_contact(old_config, contact_name)?;
    contacts_agree_with_ledger(&reverted, ledger)?;
    Ok(reverted)
}

/// Resolve a recorded activation intent against the caller's health verdict.
///
/// A healthy verdict retires the pending record and advances the contact to
/// `LocallyActivated`, which is what finally releases Stage A's secret-bearing
/// pending state. An unhealthy verdict removes this contact from the active
/// config — leaving every other contact exactly as it is — and advances it to
/// `RolledBack`. The operator can retry or cancel until the offer expires.
///
/// This entry point keeps the library's contract: the caller owns the verdict,
/// and this module never restarts a service or inspects a running daemon. A
/// caller that must also prove what the running daemon loaded uses
/// [`confirm_activation_verified`], which rechecks that evidence under the
/// confirmation lock.
pub fn confirm_activation(
    paths: &TenantPaths,
    scope_id: &str,
    exchange_id: &str,
    health: ActivationHealth,
    now: i64,
) -> Result<(ActivationOutcome, ExchangeStatus)> {
    confirm_activation_with_crash(paths, scope_id, exchange_id, health, None, now, None)
}

/// Resolve an activation intent against a verdict and its loaded-config
/// evidence.
///
/// A healthy verdict must carry
/// the digest of the configuration the running daemon actually loaded, and the
/// digest is rechecked under the confirmation lock before anything commits, so
/// a verdict compared against bytes that have since moved is refused with
/// `ActivationFailed` instead of promoting the contact. An unhealthy verdict
/// ignores the digest and rolls this contact back.
pub fn confirm_activation_verified(
    paths: &TenantPaths,
    scope_id: &str,
    exchange_id: &str,
    health: ActivationHealth,
    expected_config_digest: &str,
    now: i64,
) -> Result<(ActivationOutcome, ExchangeStatus)> {
    confirm_activation_with_crash(
        paths,
        scope_id,
        exchange_id,
        health,
        Some(ActivationCheck::Digest(expected_config_digest)),
        now,
        None,
    )
}

/// The operator's observation belongs to one restart of one activation intent.
/// A retry can reinstall the same bytes for the same offer with a new deadline.
pub struct LoadedActivation<'a> {
    pub config_sha256: &'a str,
    pub transaction_id: &'a str,
    pub activation_deadline: i64,
}

enum ActivationCheck<'a> {
    Digest(&'a str),
    Restart(LoadedActivation<'a>),
}

impl ActivationCheck<'_> {
    fn matches(&self, contact: &LedgerContact, digest: &str) -> bool {
        match self {
            Self::Digest(expected) => *expected == digest,
            Self::Restart(loaded) => {
                loaded.config_sha256 == digest
                    && loaded.transaction_id == contact.rollback_tx_id
                    && loaded.activation_deadline == contact.activation_deadline
            }
        }
    }
}

/// Commit a healthy operator verdict only for the original transaction, under
/// the same lock as the digest and deadline checks.
pub fn confirm_restarted_activation(
    paths: &TenantPaths,
    scope_id: &str,
    exchange_id: &str,
    loaded: LoadedActivation<'_>,
    now: i64,
) -> Result<(ActivationOutcome, ExchangeStatus)> {
    confirm_activation_with_crash(
        paths,
        scope_id,
        exchange_id,
        ActivationHealth::Healthy,
        Some(ActivationCheck::Restart(loaded)),
        now,
        None,
    )
}

#[allow(clippy::too_many_arguments)]
fn confirm_activation_with_crash(
    paths: &TenantPaths,
    scope_id: &str,
    exchange_id: &str,
    health: ActivationHealth,
    check: Option<ActivationCheck<'_>>,
    now: i64,
    crash_point: Option<CrashPoint>,
) -> Result<(ActivationOutcome, ExchangeStatus)> {
    validate_scope_id(scope_id)?;
    validate_offer_id(exchange_id)?;
    if now < 0 {
        return Err(KeyManagerError::InvalidExchangeState);
    }
    let workspace = Workspace::open(paths.clone())?;
    let _lock = workspace.lock()?;
    recover_locked(&workspace, scope_id)?;

    let secret = installed_pending_for_activation(&workspace, scope_id, exchange_id)?;
    let old_ledger = workspace.read_required(LEDGER_FILE)?;
    let old_config = workspace.read_required(CONFIG_FILE)?;
    let mut ledger = parse_ledger(&old_ledger, scope_id)?;
    let (contact_name, contact) = recorded_activation_contact(&ledger, &secret)?;
    let deadline = contact.activation_deadline;
    let snapshot_tx_id = contact.rollback_tx_id.clone();
    // An intent may only be confirmed inside its own window. Past the deadline
    // a healthy verdict is refused rather than silently accepted, so an
    // operator must roll back or restart the activation deliberately.
    if health == ActivationHealth::Healthy && now > deadline {
        return Err(KeyManagerError::VerificationOverdue);
    }
    // BJR-1: recheck the digest under the confirmation lock, before anything is
    // committed. A healthy verdict whose evidence no longer matches commits
    // nothing at all. Only the verified entry point supplies evidence, so the
    // plain library call keeps its caller-owns-the-verdict contract.
    if health == ActivationHealth::Healthy
        && let Some(expected) = check
        && !expected.matches(
            &contact,
            &confirm_expected_digest(&workspace, scope_id, exchange_id)?,
        )
    {
        return Err(KeyManagerError::ActivationFailed);
    }

    let healthy = health == ActivationHealth::Healthy;
    let resolved_state = resolved_activation_state(health);
    ledger.contacts.insert(
        contact_name.clone(),
        resolved_contact(contact.clone(), resolved_state),
    );
    let new_config = resolved_activation_config(
        &workspace,
        &old_config,
        &contact_name,
        &contact,
        &ledger,
        healthy,
    )?;

    let new_ledger = ledger_bytes(&ledger)?;
    let peer_fingerprint = secret
        .peer_fingerprint
        .clone()
        .ok_or(KeyManagerError::InvalidExchangeArtifact)?;
    exchange_journal(
        &workspace,
        ExchangeJournalRequest {
            scope_id,
            operation: "exchange-activation",
            contact_name: &contact_name,
            contact_id: &secret.contact_id,
            offer_id: &secret.offer_id,
            peer_contact_id: secret.peer_contact_id.as_deref(),
            transcript: secret.transcript.as_deref(),
            generation: secret.generation,
            peer_generation: 0,
            peer_artifact: secret.peer_artifact.as_deref(),
            old_config: Some(&old_config),
            old_ledger: Some(&old_ledger),
            new_config: &new_config,
            new_ledger: &new_ledger,
            operation_kind: "exchange-activation",
            // BJC-3: the resolving journal names the snapshot it retires, so
            // recovery finishes the cleanup when a crash lands between the
            // commit and the removals below.
            rollback_contact_toml_hash: Some(&contact.rollback_contact_toml_hash),
            confirmed_peer_fingerprint: Some(&peer_fingerprint),
            rollback_tx_id: Some(&snapshot_tx_id),
            verification_challenge: "",
            verification_proof: "",
            crash_point,
        },
    )?;

    // A rollback keeps the record for an explicit retry with the same key.
    if healthy {
        remove_pending(&workspace, exchange_id)?;
    }
    // The snapshot is retired with the decision it protected. Leaving it would
    // keep this contact's transaction unsettled for every migration caller.
    workspace.remove_if_present(&format!("{ROLLBACK_DIR}/{}.toml", snapshot_tx_id))?;
    Ok((
        if healthy {
            ActivationOutcome::Activated
        } else {
            ActivationOutcome::RolledBack
        },
        ActivationIntent {
            contact_name,
            contact_id: secret.contact_id.clone(),
            offer_id: secret.offer_id.clone(),
            transaction_id: String::new(),
            peer_fingerprint,
            activation_deadline: deadline,
            config_sha256: String::new(),
        }
        .status(resolved_state, &secret),
    ))
}

/// Resolve a rolled-back activation explicitly.
///
/// Before offer expiry, retry reinstalls the original transcript and cancellation
/// retires the exchange. At or after expiry, either request expires this exchange
/// and returns `InvalidExchangeState`.
pub fn resolve_rolled_back_activation(
    paths: &TenantPaths,
    scope_id: &str,
    exchange_id: &str,
    resolution: RolledBackResolution,
    now: i64,
) -> Result<ExchangeStatus> {
    validate_scope_id(scope_id)?;
    validate_offer_id(exchange_id)?;
    if now < 0 {
        return Err(KeyManagerError::InvalidExchangeState);
    }
    let workspace = Workspace::open(paths.clone())?;
    let _lock = workspace.lock()?;
    recover_locked(&workspace, scope_id)?;

    let old_ledger = workspace.read_required(LEDGER_FILE)?;
    let mut ledger = parse_ledger(&old_ledger, scope_id)?;
    // Expiry commits the terminal reservation before removing the pending
    // file. A late retry gets the same refusal even if recovery ran first.
    if let Some(entry) = ledger.consumed_exchange_ids.get(exchange_id)
        && matches!(entry.state.as_str(), "Expired" | "Cancelled")
    {
        return Err(KeyManagerError::InvalidExchangeState);
    }
    let secret = installed_pending_for_activation(&workspace, scope_id, exchange_id)?;
    let reservation =
        rolled_back_reservation(&secret, &ledger)?.ok_or(KeyManagerError::InvalidExchangeState)?;
    // Resolve only this offer. The normal recovery sweep can expire other
    // exchanges independently.
    if secret.offer_expired_at(now) {
        retire_rolled_back_exchange(&mut ledger, reservation, ExchangeState::Expired);
        replace_file(&workspace, LEDGER_FILE, &ledger_bytes(&ledger)?)?;
        remove_pending(&workspace, exchange_id)?;
        return Err(KeyManagerError::InvalidExchangeState);
    }
    let old_config = workspace.read_required(CONFIG_FILE)?;
    let peer = validate_pending_peer(&secret)?.ok_or(KeyManagerError::InvalidExchangeArtifact)?;
    let peer_fingerprint = peer.public_fingerprint.as_str().to_owned();
    let (reinstalled, state) = match resolution {
        RolledBackResolution::Retried => {
            let config = config_with_contact(
                &old_config,
                &secret.contact_name,
                &peer.public_key,
                secret.local_private.expose_secret(),
            )?;
            let contact = ledger
                .contacts
                .get_mut(&secret.contact_name)
                .ok_or(KeyManagerError::ContactNotFound)?;
            contact.state = ExchangeState::Installed.as_str().to_owned();
            (Some(config), ExchangeState::Installed)
        }
        RolledBackResolution::Cancelled => {
            retire_rolled_back_exchange(&mut ledger, reservation, ExchangeState::Cancelled);
            (None, ExchangeState::Cancelled)
        }
    };
    let new_config = reinstalled.as_deref().unwrap_or(&old_config);
    contacts_agree_with_ledger(new_config, &ledger)?;
    let new_ledger = ledger_bytes(&ledger)?;
    exchange_journal(
        &workspace,
        ExchangeJournalRequest {
            scope_id,
            operation: "exchange-activation",
            contact_name: &secret.contact_name,
            contact_id: &secret.contact_id,
            offer_id: &secret.offer_id,
            peer_contact_id: secret.peer_contact_id.as_deref(),
            transcript: secret.transcript.as_deref(),
            generation: secret.generation,
            peer_generation: peer.generation,
            peer_artifact: secret.peer_artifact.as_deref(),
            old_config: Some(&old_config),
            old_ledger: Some(&old_ledger),
            new_config,
            new_ledger: &new_ledger,
            operation_kind: "exchange-activation",
            rollback_contact_toml_hash: None,
            confirmed_peer_fingerprint: Some(&peer_fingerprint),
            rollback_tx_id: None,
            verification_challenge: "",
            verification_proof: "",
            crash_point: None,
        },
    )?;
    if resolution == RolledBackResolution::Cancelled {
        remove_pending(&workspace, exchange_id)?;
    }
    Ok(ActivationIntent {
        contact_name: secret.contact_name.clone(),
        contact_id: secret.contact_id.clone(),
        offer_id: secret.offer_id.clone(),
        transaction_id: String::new(),
        peer_fingerprint,
        activation_deadline: 0,
        config_sha256: String::new(),
    }
    .status(state, &secret))
}

/// Digest of the active configuration exactly as this tenant's key manager
/// reads it.
///
/// A caller that must prove the **running** daemon loaded the intended
/// configuration compares this value against the configuration file that
/// daemon actually opened. Health and configuration are deliberately separate
/// verdicts: a healthy service can still hold a configuration that predates the
/// last activation write, so only an equal digest shows the intended contact is
/// loaded. This never opens a connection and never inspects a process.
///
/// BJR-1: this is the **settlement** read, and it keeps the whole settlement
/// guard `read_snapshot` applies — any leftover candidate, transaction or
/// rollback file is `RecoveryRequired`. An activation intent deliberately holds
/// its own rollback snapshot for the length of its window, so a caller inside
/// that window must use [`activation_config_digest`] instead; this read stays
/// exactly as strict for inspection and migration callers.
pub fn active_config_digest(paths: &TenantPaths, scope_id: &str) -> Result<String> {
    validate_scope_id(scope_id)?;
    let workspace = Workspace::open_read_only(paths.clone())?;
    let _snapshot = workspace.read_snapshot()?;
    validated_config_digest(&workspace)
}

/// Digest of the active configuration for one recorded activation intent.
///
/// BJR-1: an activation intent writes its bounded rollback snapshot before any
/// restart, so the settlement guard rejects the very configuration a healthy
/// confirmation has to compare against. This read validates that intent
/// instead — the contact must still carry its recorded deadline and rollback
/// reference, and that snapshot must still hash to the recorded value — while
/// every other state directory keeps the full settlement guard. It proves the
/// intent and its expected rollback snapshot; it never promotes, confirms or
/// settles anything.
pub fn activation_config_digest(
    paths: &TenantPaths,
    scope_id: &str,
    exchange_id: &str,
) -> Result<String> {
    validate_scope_id(scope_id)?;
    validate_offer_id(exchange_id)?;
    let workspace = Workspace::open_read_only(paths.clone())?;
    let _lock = workspace.read_lock()?;
    let contact = recorded_intent_contact(&workspace, scope_id, exchange_id)?;
    validate_intent_state(&workspace, &contact)?;
    validated_config_digest(&workspace)
}

/// Prove one recorded intent's own rollback snapshot and refuse every state
/// directory entry the intent does not own.
///
/// BJR-1: the settlement guard `read_snapshot` applies rejects the rollback
/// snapshot an intent deliberately holds, so a healthy confirmation could never
/// read the configuration it has to compare. This keeps the intent's own
/// snapshot under its recorded hash and leaves every other candidate,
/// transaction, rollback or migration file failing closed, so an unrelated
/// unfinished transaction is still refused rather than read through a narrower
/// path.
fn validate_intent_state(workspace: &Workspace, contact: &LedgerContact) -> Result<()> {
    rollback_snapshot_bytes(workspace, &contact.rollback_tx_id, contact)?;
    for relative in [CANDIDATES_DIR, TRANSACTIONS_DIR] {
        validate_state_directory(workspace, relative)?;
    }
    validate_state_directory_except(
        workspace,
        ROLLBACK_DIR,
        &format!("{}.toml", contact.rollback_tx_id),
    )?;
    for relative in [
        STAGED_MIGRATION_FILE,
        MIGRATION_FILE_NEXT,
        STAGED_MIGRATION_FILE_NEXT,
    ] {
        if workspace.read_optional(relative)?.is_some() {
            return Err(KeyManagerError::RecoveryRequired);
        }
    }
    Ok(())
}

/// The digest of the active configuration, read under a lock the caller holds.
fn validated_config_digest(workspace: &Workspace) -> Result<String> {
    let config = workspace.read_required(CONFIG_FILE)?;
    // Fail closed on a configuration this module cannot parse: two readers must
    // never agree on a digest of bytes neither would accept.
    let document = parse_document(&config)?;
    validate_document(&document.table)?;
    Ok(sha256(&config))
}

/// The contact one recorded activation intent owns.
///
/// The intent deliberately keeps the settled `Installed` name and moves only
/// the stage columns, so `recorded_activation_contact` is what proves the
/// contact still belongs to this exchange and still holds its deadline and
/// rollback reference.
fn recorded_intent_contact(
    workspace: &Workspace,
    scope_id: &str,
    exchange_id: &str,
) -> Result<LedgerContact> {
    let secret = installed_pending_for_activation(workspace, scope_id, exchange_id)?;
    let ledger_bytes = workspace.read_required(LEDGER_FILE)?;
    let ledger = parse_ledger(&ledger_bytes, scope_id)?;
    let (_contact_name, contact) = recorded_activation_contact(&ledger, &secret)?;
    Ok(contact)
}

/// Refuse any file in a state directory other than the one an intent owns.
fn validate_state_directory_except(
    workspace: &Workspace,
    relative: &str,
    allowed: &str,
) -> Result<()> {
    for name in secure_directory_files(workspace, relative)? {
        if name != allowed {
            return Err(KeyManagerError::RecoveryRequired);
        }
    }
    Ok(())
}

/// The digest the activation confirmation compares, under its own lock.
///
/// BJR-1: a confirmation must not commit against bytes that changed after the
/// caller read them. This re-reads the active configuration while the writer
/// lock is held, so the value the health gate compared is the value the
/// decision commits against.
fn confirm_expected_digest(
    workspace: &Workspace,
    scope_id: &str,
    exchange_id: &str,
) -> Result<String> {
    let contact = recorded_intent_contact(workspace, scope_id, exchange_id)?;
    validate_intent_state(workspace, &contact)?;
    validated_config_digest(workspace)
}

pub fn inspect_exchanges(paths: &TenantPaths, scope_id: &str) -> Result<Vec<ExchangeStatus>> {
    validate_scope_id(scope_id)?;
    let workspace = Workspace::open_read_only(paths.clone())?;
    let _snapshot = workspace.read_lock()?;
    for relative in [CANDIDATES_DIR, TRANSACTIONS_DIR] {
        if !secure_directory_files(&workspace, relative)?.is_empty() {
            return Err(KeyManagerError::RecoveryRequired);
        }
    }
    let now = unix_now()?;
    let inventory = pending_inventory(&workspace, scope_id)?;
    let ledger = match workspace.read_optional(LEDGER_FILE)? {
        Some(bytes) => parse_ledger(&bytes, scope_id)?,
        None => empty_ledger(scope_id),
    };
    let mut entries = Vec::with_capacity(inventory.entries.len());
    for entry in inventory.entries {
        let secret = entry.secret;
        let state = if let Some(terminal) = terminal_reservation_state(&secret, &ledger)? {
            // BJG-1: the ledger already holds this exchange's terminal outcome
            // and the pending file is only awaiting cleanup. Report the committed
            // state rather than the `Installed` name the retained record carries.
            terminal.as_str().to_owned()
        } else if rolled_back_reservation(&secret, &ledger)?.is_some() {
            ExchangeState::RolledBack.as_str().to_owned()
        } else if secret.state == ExchangeState::Prepared.as_str()
            && installed_reservation_matches(&secret, &ledger)?
        {
            ExchangeState::Installed.as_str().to_owned()
        } else if secret.state == ExchangeState::Prepared.as_str() && secret.offer_expired_at(now) {
            ExchangeState::Expired.as_str().to_owned()
        } else {
            secret.state
        };
        entries.push(ExchangeStatus {
            contact_name: secret.contact_name,
            contact_id: secret.contact_id,
            offer_id: secret.offer_id,
            state,
            peer_fingerprint: secret.peer_fingerprint.unwrap_or_default(),
            created_at: secret.created_at,
            expires_at: secret.expires_at,
            confirmed_at: None,
            installed_at: None,
            activation_deadline: None,
        });
    }
    Ok(entries)
}

pub fn recover(paths: &TenantPaths, scope_id: &str) -> Result<()> {
    validate_scope_id(scope_id)?;
    let workspace = Workspace::open(paths.clone())?;
    let _lock = workspace.lock()?;
    recover_locked(&workspace, scope_id)?;
    expire_pending_locked(&workspace, scope_id, unix_now()?)
}

fn recover_locked(workspace: &Workspace, scope_id: &str) -> Result<()> {
    recovery_scope_preflight(workspace, scope_id)?;
    recover_pending_candidates(workspace, scope_id)?;

    let candidate_names = secure_directory_files(workspace, CANDIDATES_DIR)?;
    for name in &candidate_names {
        validate_candidate_name(name)?;
    }

    let transaction_names = secure_directory_files(workspace, TRANSACTIONS_DIR)?;
    let mut journals = Vec::new();
    let mut journal_candidates = Vec::new();
    for name in transaction_names {
        if let Some(base) = name.strip_suffix(".next") {
            validate_journal_name(base)?;
            let next_path = format!("{TRANSACTIONS_DIR}/{name}");
            journal_candidates.push(next_path);
        } else {
            validate_journal_name(&name)?;
            journals.push(name);
        }
    }
    journals.sort();
    if journals.len() > 1 {
        return Err(KeyManagerError::RecoveryRequired);
    }

    let Some(name) = journals.first() else {
        recover_migration_candidate(workspace, scope_id)?;
        for path in journal_candidates {
            workspace.remove_if_present(&path)?;
        }
        for name in candidate_names {
            workspace.remove_if_present(&format!("{CANDIDATES_DIR}/{name}"))?;
        }
        remove_orphan_rollback_snapshots(workspace)?;
        return reconcile_installed_pending(workspace, scope_id);
    };
    let transaction_id = name
        .strip_suffix(".json")
        .ok_or(KeyManagerError::RecoveryRequired)?;
    let expected_config = format!("{transaction_id}.toml");
    let expected_ledger = format!("{transaction_id}.ledger.json");
    if candidate_names
        .iter()
        .any(|name| name != &expected_config && name != &expected_ledger)
    {
        return Err(KeyManagerError::RecoveryRequired);
    }
    let path = format!("{TRANSACTIONS_DIR}/{name}");
    recover_journal(workspace, &path, scope_id)?;
    recover_migration_candidate(workspace, scope_id)?;
    for path in journal_candidates {
        workspace.remove_if_present(&path)?;
    }
    remove_orphan_rollback_snapshots(workspace)?;
    reconcile_installed_pending(workspace, scope_id)
}

struct PendingCandidate {
    candidate_path: String,
    final_path: String,
    entry: PendingEntry,
    bytes_len: usize,
}

// A crash between a fsynced pending candidate and its atomic rename leaves
// `<offer>.json.next`. An existing record remains authoritative. A first-create
// candidate is promoted only after every candidate passes scope, capacity,
// active-config, replay, contact, and private-key-reuse validation as one set.
fn recover_pending_candidates(workspace: &Workspace, scope_id: &str) -> Result<()> {
    let names = secure_directory_files(workspace, PENDING_DIR)?;
    let (final_names, candidate_names) = classify_pending_names(names)?;
    let inventory = pending_inventory_from_names(workspace, scope_id, final_names)?;
    let mut discard = Vec::new();
    let mut promote = Vec::new();
    for name in candidate_names {
        let candidate = read_pending_candidate(workspace, scope_id, &name)?;
        match inventory
            .entries
            .iter()
            .find(|entry| entry.secret.offer_id == candidate.entry.secret.offer_id)
        {
            Some(current) if same_pending_identity(&current.secret, &candidate.entry.secret) => {
                discard.push(candidate.candidate_path);
            }
            Some(_) => return Err(KeyManagerError::RecoveryRequired),
            None => promote.push(candidate),
        }
    }
    validate_pending_promotions(workspace, scope_id, &inventory, &promote)?;
    for path in discard {
        workspace.remove_if_present(&path)?;
    }
    for candidate in promote {
        workspace.rename(&candidate.candidate_path, &candidate.final_path)?;
    }
    Ok(())
}

fn classify_pending_names(names: Vec<String>) -> Result<(Vec<String>, Vec<String>)> {
    let mut finals = Vec::new();
    let mut candidates = Vec::new();
    for name in names {
        if let Some(base) = name.strip_suffix(".json.next") {
            validate_offer_id(base).map_err(|_| KeyManagerError::RecoveryRequired)?;
            candidates.push(name);
        } else if let Some(base) = name.strip_suffix(".json") {
            validate_offer_id(base).map_err(|_| KeyManagerError::RecoveryRequired)?;
            finals.push(name);
        } else {
            return Err(KeyManagerError::RecoveryRequired);
        }
    }
    Ok((finals, candidates))
}

fn read_pending_candidate(
    workspace: &Workspace,
    scope_id: &str,
    name: &str,
) -> Result<PendingCandidate> {
    let offer_id = name
        .strip_suffix(".json.next")
        .ok_or(KeyManagerError::RecoveryRequired)?;
    let candidate_path = format!("{PENDING_DIR}/{name}");
    let bytes = workspace.read_required(&candidate_path)?;
    if bytes.len() > MAX_PENDING_BYTES {
        return Err(KeyManagerError::RecoveryRequired);
    }
    let secret: SecretExchange =
        serde_json::from_slice(&bytes).map_err(|_| KeyManagerError::RecoveryRequired)?;
    validate_pending_secret(&secret, offer_id, scope_id)
        .map_err(|_| KeyManagerError::RecoveryRequired)?;
    Ok(PendingCandidate {
        candidate_path,
        final_path: format!("{PENDING_DIR}/{offer_id}.json"),
        entry: PendingEntry { secret },
        bytes_len: bytes.len(),
    })
}

fn same_pending_identity(current: &SecretExchange, candidate: &SecretExchange) -> bool {
    current.offer_id == candidate.offer_id
        && current.contact_id == candidate.contact_id
        && current.contact_name == candidate.contact_name
        && current.local_public == candidate.local_public
        && current.local_private.expose_secret() == candidate.local_private.expose_secret()
}

fn validate_pending_promotions(
    workspace: &Workspace,
    scope_id: &str,
    inventory: &PendingInventory,
    candidates: &[PendingCandidate],
) -> Result<()> {
    if candidates.is_empty() {
        return Ok(());
    }
    validate_active_config(workspace)?;
    let ledger_bytes = workspace.read_optional(LEDGER_FILE)?;
    let ledger = match ledger_bytes.as_deref() {
        Some(bytes) => parse_ledger(bytes, scope_id)?,
        None => empty_ledger(scope_id),
    };
    let added_bytes = candidates.iter().try_fold(0_usize, |total, candidate| {
        total
            .checked_add(candidate.bytes_len)
            .ok_or(KeyManagerError::PendingLimit)
    })?;
    ensure_pending_capacity(inventory, candidates.len(), added_bytes)?;
    let mut combined = inventory
        .entries
        .iter()
        .map(|entry| PendingEntry {
            secret: entry.secret.clone(),
        })
        .collect::<Vec<_>>();
    combined.extend(candidates.iter().map(|candidate| PendingEntry {
        secret: candidate.entry.secret.clone(),
    }));
    validate_pending_entries(&combined)?;
    for candidate in candidates {
        validate_pending_promotion(workspace, inventory, &ledger, &candidate.entry.secret)?;
    }
    Ok(())
}

fn validate_pending_promotion(
    workspace: &Workspace,
    inventory: &PendingInventory,
    ledger: &Ledger,
    secret: &SecretExchange,
) -> Result<()> {
    if secret.state != ExchangeState::Prepared.as_str()
        || ledger.consumed_exchange_ids.contains_key(&secret.offer_id)
        || pending_peer_offer_id(secret)?
            .is_some_and(|offer_id| ledger.consumed_exchange_ids.contains_key(&offer_id))
        || contact_occupied(workspace, &secret.contact_name, ledger)?
    {
        return Err(KeyManagerError::RecoveryRequired);
    }
    reject_pending_reservation(
        inventory,
        &secret.contact_name,
        &secret.contact_id,
        &secret.offer_id,
    )?;
    reject_local_private_reuse(
        workspace,
        inventory,
        ledger,
        &secret.local_public,
        secret.local_private.expose_secret(),
    )
}

fn recovery_scope_preflight(workspace: &Workspace, scope_id: &str) -> Result<()> {
    let ledger = workspace.read_optional(LEDGER_FILE)?;
    if let Some(ledger) = ledger.as_ref() {
        // A ledger is the authoritative scope anchor for unjournaled candidates.
        // Check it before any cleanup so a caller for another tenant cannot
        // discard state that belongs to this tenant.
        parse_ledger(ledger, scope_id)?;
    }

    let candidate_names = secure_directory_files(workspace, CANDIDATES_DIR)?;
    for name in &candidate_names {
        validate_candidate_name(name)?;
    }

    let transaction_names = secure_directory_files(workspace, TRANSACTIONS_DIR)?;
    for name in transaction_names {
        let (journal_name, is_candidate) = match name.strip_suffix(".next") {
            Some(base) => (base.to_owned(), true),
            None => (name.clone(), false),
        };
        validate_journal_name(&journal_name)?;
        let path = format!("{TRANSACTIONS_DIR}/{journal_name}");
        let stored_path = if is_candidate {
            format!("{TRANSACTIONS_DIR}/{name}")
        } else {
            path.clone()
        };
        let bytes = workspace.read_required(&stored_path)?;
        let journal = parse_journal_unbound(&bytes, &path)?;
        if journal.scope_id != scope_id {
            return Err(KeyManagerError::ScopeConflict);
        }
    }

    validate_migration_candidate(workspace, scope_id)?;

    // A candidate with no ledger or journal is from a pre-commit crash.  The
    // tenant directory itself is the validated ownership boundary, so recovery
    // can deterministically discard it.  An existing ledger or journal was
    // scope-checked above before any cleanup is allowed.
    Ok(())
}

fn validate_migration_candidate(workspace: &Workspace, scope_id: &str) -> Result<Option<bool>> {
    let Some(candidate) = workspace.read_optional(MIGRATION_FILE_NEXT)? else {
        return Ok(None);
    };
    let manifest = parse_migration_manifest_unbound(&candidate)?;
    if manifest.scope_id != scope_id {
        return Err(KeyManagerError::ScopeConflict);
    }
    let canonical = migration_bytes(&manifest)?;
    if candidate != canonical {
        return Err(KeyManagerError::InvalidLedger);
    }

    let Some(existing) = workspace.read_optional(MIGRATION_FILE)? else {
        return Ok(Some(false));
    };
    let existing_manifest = parse_migration_manifest_unbound(&existing)?;
    if existing_manifest.scope_id != scope_id {
        return Err(KeyManagerError::ScopeConflict);
    }
    if existing != candidate {
        return Err(KeyManagerError::ContactConflict);
    }
    Ok(Some(true))
}

fn recover_migration_candidate(workspace: &Workspace, scope_id: &str) -> Result<()> {
    match validate_migration_candidate(workspace, scope_id)? {
        None => Ok(()),
        Some(true) => workspace.remove_if_present(MIGRATION_FILE_NEXT),
        Some(false) => workspace.rename(MIGRATION_FILE_NEXT, MIGRATION_FILE),
    }
}

fn secure_directory_files(workspace: &Workspace, relative: &str) -> Result<Vec<String>> {
    let directory = workspace.open_relative_dir(relative)?;
    let mut names = Vec::new();
    for entry in directory.read_dir(".").map_err(KeyManagerError::Io)? {
        let entry = entry.map_err(KeyManagerError::Io)?;
        let name = entry
            .file_name()
            .into_string()
            .map_err(|_| KeyManagerError::RecoveryRequired)?;
        let path = format!("{relative}/{name}");
        workspace.read_required(&path)?;
        names.push(name);
    }
    names.sort();
    Ok(names)
}

fn validate_candidate_name(name: &str) -> Result<()> {
    let transaction_id = name
        .strip_suffix(".ledger.json")
        .or_else(|| name.strip_suffix(".toml"))
        .ok_or(KeyManagerError::RecoveryRequired)?;
    validate_transaction_id(transaction_id)
}

fn validate_journal_name(name: &str) -> Result<()> {
    let transaction_id = name
        .strip_suffix(".json")
        .ok_or(KeyManagerError::RecoveryRequired)?;
    validate_transaction_id(transaction_id)
}

fn validate_transaction_id(transaction_id: &str) -> Result<()> {
    if transaction_id.len() != 32
        || !transaction_id
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
    {
        return Err(KeyManagerError::RecoveryRequired);
    }
    Ok(())
}

fn recover_journal(workspace: &Workspace, path: &str, scope_id: &str) -> Result<()> {
    let journal_bytes = workspace.read_required(path)?;
    let mut journal = parse_journal_file(&journal_bytes, path, scope_id)?;

    let ledger = workspace.read_optional(LEDGER_FILE)?;
    let config = workspace.read_optional(CONFIG_FILE)?;
    let ledger_hash = hash_optional(ledger.as_ref().map(|bytes| bytes.as_slice()));
    let config_hash = hash_optional(config.as_ref().map(|bytes| bytes.as_slice()));
    match journal.phase()? {
        JournalPhase::Prepared => {
            recover_prepared(workspace, path, &mut journal, ledger_hash, config_hash)
        }
        JournalPhase::LedgerCommitted => {
            recover_ledger_committed(workspace, path, &mut journal, ledger_hash, config_hash)
        }
        JournalPhase::ConfigCommitted => {
            if ledger_hash != Some(journal.new_ledger_hash.clone())
                || config_hash != Some(journal.new_config_hash.clone())
            {
                return Err(KeyManagerError::RecoveryRequired);
            }
            finish_committed_journal(workspace, path, &journal)
        }
        JournalPhase::ActivationStarted | JournalPhase::RollbackStarted => {
            recover_exchange_activation(workspace, path, &mut journal, ledger_hash, config_hash)
        }
        JournalPhase::LocallyActivated | JournalPhase::RolledBack => {
            if ledger_hash != Some(journal.new_ledger_hash.clone()) {
                return Err(KeyManagerError::RecoveryRequired);
            }
            finish_journal(workspace, path, &journal)
        }
        JournalPhase::RevocationTombstoneCommitted | JournalPhase::RevocationRemovalCommitted => {
            if ledger_hash != Some(journal.new_ledger_hash.clone()) {
                return Err(KeyManagerError::RecoveryRequired);
            }
            finish_journal(workspace, path, &journal)
        }
        JournalPhase::PairLocalCoordinator => {
            if ledger_hash != Some(journal.new_ledger_hash.clone())
                || config_hash != Some(journal.new_config_hash.clone())
            {
                return Err(KeyManagerError::RecoveryRequired);
            }
            finish_journal(workspace, path, &journal)
        }
    }
}

fn recover_exchange_activation(
    workspace: &Workspace,
    path: &str,
    journal: &mut JournalFile,
    ledger_hash: Option<String>,
    config_hash: Option<String>,
) -> Result<()> {
    if ledger_hash != Some(journal.new_ledger_hash.clone())
        || config_hash != Some(journal.new_config_hash.clone())
    {
        return Err(KeyManagerError::RecoveryRequired);
    }
    finish_committed_journal(workspace, path, journal)
}

fn parse_journal_file(bytes: &[u8], path: &str, scope_id: &str) -> Result<JournalFile> {
    let journal = parse_journal_unbound(bytes, path)?;
    if journal.scope_id != scope_id {
        return Err(KeyManagerError::ScopeConflict);
    }
    Ok(journal)
}

fn parse_journal_unbound(bytes: &[u8], path: &str) -> Result<JournalFile> {
    let journal: JournalFile =
        serde_json::from_slice(bytes).map_err(|_| KeyManagerError::RecoveryRequired)?;
    if journal.schema != "lunarwing.darkirc-transaction/v1" {
        return Err(KeyManagerError::RecoveryRequired);
    }
    validate_journal_paths(&journal, path)?;
    validate_scope_id(&journal.scope_id)?;
    if !matches!(
        journal.operation.as_str(),
        "baseline-update"
            | "legacy-adopt"
            | "migration-import"
            | "exchange-complete"
            | "exchange-activation"
            | "exchange-verification"
    ) || !valid_hash(&journal.new_config_hash)
        || !valid_hash(&journal.new_ledger_hash)
        || journal
            .old_config_hash
            .as_deref()
            .is_some_and(|hash| !valid_hash(hash))
        || journal
            .old_ledger_hash
            .as_deref()
            .is_some_and(|hash| !valid_hash(hash))
    {
        return Err(KeyManagerError::RecoveryRequired);
    }
    // Exchange operations name their kind; every other operation must leave it
    // empty. Stage B drives the standard commit phases, so its journals recover
    // through the same path as a completion.
    let expected_kind = match journal.operation.as_str() {
        "exchange-complete" | "exchange-activation" | "exchange-verification" => {
            journal.operation.as_str()
        }
        _ => "",
    };
    if !matches!(
        journal.phase()?,
        JournalPhase::Prepared | JournalPhase::LedgerCommitted | JournalPhase::ConfigCommitted
    ) || journal.operation_kind != expected_kind
    {
        return Err(KeyManagerError::RecoveryRequired);
    }
    Ok(journal)
}

fn valid_hash(hash: &str) -> bool {
    hash.len() == 71
        && hash.starts_with("sha256:")
        && hash[7..]
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

fn validate_journal_paths(journal: &JournalFile, journal_path: &str) -> Result<()> {
    let expected_journal = format!("{TRANSACTIONS_DIR}/{}.json", journal.transaction_id);
    let expected_config = format!("{CANDIDATES_DIR}/{}.toml", journal.transaction_id);
    let expected_ledger = format!("{CANDIDATES_DIR}/{}.ledger.json", journal.transaction_id);
    if journal_path != expected_journal
        || journal.config_candidate != expected_config
        || journal.ledger_candidate != expected_ledger
    {
        return Err(KeyManagerError::RecoveryRequired);
    }
    Ok(())
}

fn recover_prepared(
    workspace: &Workspace,
    path: &str,
    journal: &mut JournalFile,
    ledger_hash: Option<String>,
    config_hash: Option<String>,
) -> Result<()> {
    if ledger_hash == journal.old_ledger_hash && config_hash == journal.old_config_hash {
        return finish_journal(workspace, path, journal);
    }
    if ledger_hash != Some(journal.new_ledger_hash.clone()) {
        return Err(KeyManagerError::RecoveryRequired);
    }
    journal.phase = JournalPhase::LedgerCommitted.as_str().to_owned();
    replace_journal(workspace, path, journal)?;
    recover_ledger_committed(workspace, path, journal, ledger_hash, config_hash)
}

fn recover_ledger_committed(
    workspace: &Workspace,
    path: &str,
    journal: &mut JournalFile,
    ledger_hash: Option<String>,
    config_hash: Option<String>,
) -> Result<()> {
    if ledger_hash != Some(journal.new_ledger_hash.clone()) {
        return Err(KeyManagerError::RecoveryRequired);
    }
    // Some activation decisions leave the config unchanged. A matching hash
    // suffices even when the rename has already consumed the candidate.
    let already_renamed = config_hash == Some(journal.new_config_hash.clone());
    if config_hash == journal.old_config_hash && !already_renamed {
        let candidate = workspace
            .read_optional(&journal.config_candidate)?
            .ok_or(KeyManagerError::RecoveryRequired)?;
        if sha256(&candidate) != journal.new_config_hash {
            return Err(KeyManagerError::RecoveryRequired);
        }
        workspace.rename(&journal.config_candidate, CONFIG_FILE)?;
    } else if !already_renamed {
        return Err(KeyManagerError::RecoveryRequired);
    }
    journal.phase = JournalPhase::ConfigCommitted.as_str().to_owned();
    replace_journal(workspace, path, journal)?;
    finish_committed_journal(workspace, path, journal)
}

fn hash_optional(bytes: Option<&[u8]>) -> Option<String> {
    bytes.map(sha256)
}

// ── Stage C: peer verification ──────────────────────────────────────────────
//
// Stage B leaves a `LocallyActivated` contact whose own daemon and adapter
// passed the strict health gate. That proves nothing about the peer: the peer
// may never have installed matching keys, or may hold a different key. Stage C
// is the only stage that may advance `LocallyActivated` to `PeerVerified`, and
// it does so from a round-trip verdict the caller measured, never from local
// health:
//
//   LocallyActivated ──begin_verification──▶ verification intent (snapshot held)
//       ├──confirm_verification(Verified)──▶ PeerVerified   (snapshot retired)
//       ├──confirm_verification(Failed)────▶ VerificationFailed (snapshot held)
//       └──past the deadline───────────────▶ VerificationOverdue (snapshot held)
//                                                   └──retire_verification──▶ Cancelled
//
// The bidirectional encrypted-DM round trip stays entirely with the caller.
// This module owns tenant state and must not open an adapter connection or
// restart a service — the same split that makes Stage B testable without a live
// daemon. What the library owns is the binding: the challenge is derived from
// this tenant's own transcript, full peer fingerprint, local contact ID and
// generation, so an attestation captured for another exchange, another peer or
// an earlier generation cannot satisfy this one. It never claims to prove the
// round trip happened; that is the caller's verdict, exactly like Stage B's
// health.

/// Whether the caller observed a bidirectional encrypted-DM round trip.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RoundTripOutcome {
    /// Both directions decrypted, and the caller produced an attestation bound
    /// to this exchange's challenge.
    Verified,
    /// The round trip did not complete in both directions, or the attestation
    /// did not answer this exchange's challenge.
    Failed,
}

/// What the caller measured, bound to one exchange.
///
/// Every field is public metadata already recorded for this exchange; no key
/// material, plaintext or round-trip payload belongs here. `deny_unknown_fields`
/// keeps an attestation from smuggling anything else into the journal digest.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct RoundTripAttestation {
    pub schema: String,
    /// Must equal the challenge this intent recorded.
    pub challenge: String,
    pub transcript: String,
    pub peer_fingerprint: String,
    pub contact_id: String,
    pub generation: u64,
    /// The locally sent direction decrypted at the peer.
    pub outbound_decrypted: bool,
    /// The peer's reply decrypted locally.
    pub inbound_decrypted: bool,
    pub observed_at: i64,
}

/// Schema an attestation must declare.
pub const ROUNDTRIP_SCHEMA: &str = "lunarwing.darkirc.roundtrip.v1";

/// What `begin_verification` recorded, for the caller's round-trip driver.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VerificationIntent {
    pub contact_name: String,
    pub contact_id: String,
    pub offer_id: String,
    pub transaction_id: String,
    pub peer_fingerprint: String,
    /// POSIX deadline for the round-trip verdict. Past it the intent may only
    /// be retired, never promoted.
    pub verification_deadline: i64,
    /// Domain-separated challenge the caller's attestation must answer.
    pub challenge: String,
    /// The transcript this exchange was bound to. A round trip over any other
    /// transcript is not evidence for this contact.
    pub transcript: String,
    /// The locally authorized generation this exchange was bound to.
    pub generation: u64,
    /// When the intent was recorded. An attestation observed before this is not
    /// evidence for this intent.
    pub opened_at: i64,
    pub created_at: i64,
    pub expires_at: i64,
}

impl VerificationIntent {
    /// Status for a verification intent that has been resolved.
    fn status(&self, state: ExchangeState) -> ExchangeStatus {
        ExchangeStatus {
            contact_name: self.contact_name.clone(),
            contact_id: self.contact_id.clone(),
            offer_id: self.offer_id.clone(),
            state: state.as_str().to_owned(),
            peer_fingerprint: self.peer_fingerprint.clone(),
            created_at: self.created_at,
            expires_at: self.expires_at,
            confirmed_at: Some(self.created_at),
            installed_at: Some(self.created_at),
            activation_deadline: Some(self.verification_deadline),
        }
    }
}

/// Outcome of a resolved verification intent.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VerificationOutcome {
    /// The contact advanced to `PeerVerified`.
    PeerVerified,
    /// The attestation was refused and the contact advanced to
    /// `VerificationFailed`, still holding its bounded snapshot.
    Failed,
    /// The intent passed its deadline and advanced to `VerificationOverdue`,
    /// still holding its bounded snapshot.
    Overdue,
    /// The contact was removed from the configuration and marked `Cancelled`.
    Retired,
}

/// The domain-separated challenge one verification intent expects.
///
/// Every input is a public binding already recorded for this exchange, so the
/// challenge carries no secret material. Binding the full peer fingerprint, the
/// transcript, the local contact ID and the generation is what stops an
/// attestation captured for a different exchange, a different peer, or an
/// earlier generation from satisfying this one.
fn verification_challenge(
    scope_id: &str,
    contact_id: &str,
    peer_fingerprint: &str,
    transcript: &str,
    generation: u64,
) -> String {
    let mut hasher = Sha256::new();
    hasher.update(ROUNDTRIP_DOMAIN_SEPARATOR.as_bytes());
    for field in [scope_id, contact_id, peer_fingerprint, transcript] {
        hasher.update(b"\x00");
        hasher.update(field.as_bytes());
    }
    hasher.update(b"\x00");
    hasher.update(generation.to_be_bytes());
    format!("sha256:{:x}", hasher.finalize())
}

/// The durable reservation that binds one contact to its exchange transcript.
///
/// Stage A retired the secret-bearing pending record when Stage B confirmed a
/// healthy activation, so the transcript a verification must be bound to lives
/// only in the ledger's replay history. Refusing an empty, malformed or
/// disagreeing record is what keeps a verification from being attested against
/// an exchange this tenant never completed.
fn verification_reservation(
    ledger: &Ledger,
    contact_name: &str,
    contact: &LedgerContact,
) -> Result<ExchangeTombstone> {
    if contact.contact_id.is_empty() || !valid_hash(&contact.peer_fingerprint) {
        return Err(KeyManagerError::InvalidLedger);
    }
    let mut selected: Option<ExchangeTombstone> = None;
    for (offer_id, tombstone) in &ledger.consumed_exchange_ids {
        if tombstone.state != ExchangeState::Installed.as_str()
            || tombstone.contact_name != contact_name
            || tombstone.contact_id != contact.contact_id
            || tombstone.peer_fingerprint != contact.peer_fingerprint
            || tombstone.local_fingerprint != contact.local_fingerprint
            || !valid_hash(&tombstone.transcript)
        {
            continue;
        }
        // Every record naming this contact must agree; a disagreement is an
        // ambiguous binding, not a choice to make.
        if let Some(existing) = &selected
            && existing != tombstone
        {
            return Err(KeyManagerError::OfferConflict);
        }
        // Prefer the record stored under this tenant's own offer ID.
        if selected.is_none() || *offer_id == tombstone.local_offer_id {
            selected = Some(tombstone.clone());
        }
    }
    let reservation = selected.ok_or(KeyManagerError::InvalidExchangeState)?;
    // Stage A stores one exchange under both offer IDs. An incomplete replay
    // history is refused rather than verified against half a binding, because a
    // missing peer-side record would let the retired exchange be replayed.
    if !both_offers_reserved(ledger, &reservation) {
        return Err(KeyManagerError::OfferConflict);
    }
    Ok(reservation)
}

/// Resolve the ledger contact a verification may open on.
///
/// The intent deliberately keeps the settled `LocallyActivated` name and moves
/// only the stage columns, so this is the inverse of the Stage B target: the
/// contact must sit at Stage B's terminal state with no stage column populated.
fn verification_target_contact(
    ledger: &Ledger,
    contact_name: &str,
) -> Result<(String, LedgerContact)> {
    validate_contact_name(contact_name)?;
    let Some(contact) = ledger.contacts.get(contact_name) else {
        return Err(KeyManagerError::ContactNotFound);
    };
    if contact.state != ExchangeState::LocallyActivated.as_str()
        || contact.generation == 0
        || contact.activation_deadline != 0
        || !contact.rollback_tx_id.is_empty()
        || !contact.rollback_contact_toml_hash.is_empty()
        || !contact.pending_offer_id.is_empty()
        || contact.compromised
        || contact.revocation_generation != 0
    {
        return Err(KeyManagerError::InvalidExchangeState);
    }
    Ok((contact_name.to_owned(), contact.clone()))
}

/// Resolve the contact a recorded verification intent belongs to.
fn recorded_verification_contact(
    ledger: &Ledger,
    contact_name: &str,
) -> Result<(String, LedgerContact)> {
    validate_contact_name(contact_name)?;
    let Some(contact) = ledger.contacts.get(contact_name) else {
        return Err(KeyManagerError::ContactNotFound);
    };
    if contact.state != ExchangeState::LocallyActivated.as_str()
        || contact.activation_deadline == 0
        || contact.rollback_tx_id.is_empty()
        || contact.rollback_contact_toml_hash.is_empty()
    {
        return Err(KeyManagerError::InvalidExchangeState);
    }
    Ok((contact_name.to_owned(), contact.clone()))
}

/// The contact a retirement may act on.
fn retireable_verification_contact(
    ledger: &Ledger,
    contact_name: &str,
) -> Result<(String, LedgerContact)> {
    validate_contact_name(contact_name)?;
    let Some(contact) = ledger.contacts.get(contact_name) else {
        return Err(KeyManagerError::ContactNotFound);
    };
    if !matches!(
        contact.state.as_str(),
        "VerificationOverdue" | "VerificationFailed"
    ) || contact.activation_deadline == 0
        || contact.rollback_tx_id.is_empty()
        || contact.rollback_contact_toml_hash.is_empty()
    {
        return Err(KeyManagerError::InvalidExchangeState);
    }
    Ok((contact_name.to_owned(), contact.clone()))
}

/// The opening time a recorded intent's deadline implies.
///
/// The intent stores only its deadline, so a later caller recovers the opening
/// time from the fixed window. An attestation observed before it cannot be
/// evidence for this intent.
fn recorded_opened_at(contact: &LedgerContact) -> i64 {
    contact
        .activation_deadline
        .saturating_sub(VERIFICATION_WINDOW_SECONDS)
        .max(0)
}

/// One verification intent's resolved view of its own contact.
struct VerificationContext {
    intent: VerificationIntent,
    snapshot_tx_id: String,
    rollback_hash: String,
}

impl VerificationContext {
    fn open(
        ledger: &Ledger,
        scope_id: &str,
        contact_name: &str,
        contact: &LedgerContact,
        transaction_id: &str,
        opened_at: i64,
    ) -> Result<Self> {
        let reservation = verification_reservation(ledger, contact_name, contact)?;
        Ok(Self {
            intent: VerificationIntent {
                contact_name: contact_name.to_owned(),
                contact_id: contact.contact_id.clone(),
                offer_id: reservation.local_offer_id.clone(),
                transaction_id: transaction_id.to_owned(),
                peer_fingerprint: contact.peer_fingerprint.clone(),
                verification_deadline: contact.activation_deadline,
                // The ledger is the record; a caller must never have to guess
                // which deadline the intent actually committed.
                challenge: verification_challenge(
                    scope_id,
                    &contact.contact_id,
                    &contact.peer_fingerprint,
                    &reservation.transcript,
                    contact.generation,
                ),
                transcript: reservation.transcript,
                generation: contact.generation,
                opened_at,
                created_at: reservation.created_at,
                expires_at: reservation.expires_at,
            },
            snapshot_tx_id: transaction_id.to_owned(),
            rollback_hash: contact.rollback_contact_toml_hash.clone(),
        })
    }
}

/// Whether an attestation answers this intent's challenge, both ways.
///
/// The binding is checked field by field against the ledger rather than against
/// anything the caller supplied, so a round trip over another transcript, with
/// another peer, or under an earlier generation cannot be replayed here.
///
/// BJY-3: the observation window is bounded at both ends. `opened_at` is the
/// lower bound, and the upper bound is the *tighter* of the recorded
/// `verification_deadline` and the caller's clock plus skew. Bounding by the
/// caller's clock alone accepted an observation stamped after the window the
/// intent recorded, so a decision taken at the deadline promoted an
/// attestation that claims to have happened past it. The skew allowance still
/// covers a peer's clock running ahead of this one, and it can never widen the
/// recorded window.
fn attestation_is_bound(
    attestation: &RoundTripAttestation,
    intent: &VerificationIntent,
    now: i64,
) -> bool {
    let latest_observation = now
        .saturating_add(MAX_CLOCK_SKEW_SECONDS)
        .min(intent.verification_deadline);
    attestation.schema == ROUNDTRIP_SCHEMA
        && attestation.challenge == intent.challenge
        && attestation.transcript == intent.transcript
        && attestation.peer_fingerprint == intent.peer_fingerprint
        && attestation.contact_id == intent.contact_id
        && attestation.generation == intent.generation
        && attestation.outbound_decrypted
        && attestation.inbound_decrypted
        && attestation.observed_at >= intent.opened_at
        && attestation.observed_at <= latest_observation
}

/// Record a durable verification intent: hold the bounded snapshot this
/// contact's retirement reverts to, and mark the contact's stage columns.
///
/// The active configuration and the contact's own ledger fields stay
/// byte-identical; only the stage columns move. The intent is a normal
/// journaled transaction, so a crash at any point recovers to the
/// pre-verification state or to the intent, never to a half-applied one.
pub fn begin_verification(
    paths: &TenantPaths,
    scope_id: &str,
    contact_name: &str,
    now: i64,
) -> Result<VerificationIntent> {
    begin_verification_with_crash(paths, scope_id, contact_name, now, None)
}

fn begin_verification_with_crash(
    paths: &TenantPaths,
    scope_id: &str,
    contact_name: &str,
    now: i64,
    crash_point: Option<CrashPoint>,
) -> Result<VerificationIntent> {
    validate_scope_id(scope_id)?;
    if now < 0 {
        return Err(KeyManagerError::InvalidExchangeState);
    }
    let workspace = Workspace::open(paths.clone())?;
    let _lock = workspace.lock()?;
    recover_locked(&workspace, scope_id)?;

    let old_ledger = workspace.read_required(LEDGER_FILE)?;
    let old_config = workspace.read_required(CONFIG_FILE)?;
    let mut ledger = parse_ledger(&old_ledger, scope_id)?;
    // One intent per tenant keeps the intent-scoped reads unambiguous, exactly
    // as Stage B's activation window does. BJY-1: this must be the same
    // stage-agnostic check `begin_activation` applies. Scanning only for
    // verification intents let a Stage C intent open beside a live Stage B
    // activation, which committed a second rollback snapshot and then failed
    // the first intent's exclusivity check closed with `RecoveryRequired`.
    if ledger.contacts.values().any(contact_has_stage_intent) {
        return Err(KeyManagerError::InvalidExchangeState);
    }
    let (contact_name, contact) = verification_target_contact(&ledger, contact_name)?;
    // The verification window may span another contact's install, so refuse to
    // open an intent on a configuration that already disagrees with the ledger.
    contacts_agree_with_ledger(&old_config, &ledger)?;

    let previous_config = config_without_contact(&old_config, &contact_name)?;
    let transaction_id = Uuid::new_v4().simple().to_string();
    workspace.write_new(
        &format!("{ROLLBACK_DIR}/{transaction_id}.toml"),
        &previous_config,
    )?;
    let previous_config_hash = sha256(&previous_config);

    // The opening time is clamped so `recorded_opened_at` recovers exactly this
    // value from the stored deadline. Without the clamp a saturated deadline
    // would make a later caller reconstruct a different opening time and reject
    // an attestation this intent actually accepted.
    let opened_at = now.min(i64::MAX.saturating_sub(VERIFICATION_WINDOW_SECONDS));
    let mut intent_contact = contact.clone();
    intent_contact.activation_deadline = opened_at + VERIFICATION_WINDOW_SECONDS;
    intent_contact.rollback_tx_id = transaction_id.clone();
    intent_contact.rollback_contact_toml_hash = previous_config_hash.clone();
    ledger.contacts.insert(contact_name.clone(), intent_contact);

    // The context is opened from the contact as recorded, so the returned intent
    // carries the deadline the ledger now holds rather than the pre-intent zero.
    let recorded = ledger
        .contacts
        .get(&contact_name)
        .cloned()
        .ok_or(KeyManagerError::ContactNotFound)?;
    let context = VerificationContext::open(
        &ledger,
        scope_id,
        &contact_name,
        &recorded,
        &transaction_id,
        opened_at,
    )?;
    let new_ledger = ledger_bytes(&ledger)?;
    exchange_journal(
        &workspace,
        ExchangeJournalRequest {
            scope_id,
            operation: "exchange-verification",
            contact_name: &contact_name,
            contact_id: &contact.contact_id,
            offer_id: &context.intent.offer_id,
            peer_contact_id: None,
            transcript: Some(&context.intent.transcript),
            generation: contact.generation,
            peer_generation: 0,
            peer_artifact: None,
            old_config: Some(&old_config),
            old_ledger: Some(&old_ledger),
            new_config: &old_config,
            new_ledger: &new_ledger,
            operation_kind: "exchange-verification",
            rollback_contact_toml_hash: Some(&previous_config_hash),
            confirmed_peer_fingerprint: Some(&contact.peer_fingerprint),
            rollback_tx_id: Some(&transaction_id),
            verification_challenge: &context.intent.challenge,
            verification_proof: "",
            crash_point,
        },
    )?;
    Ok(context.intent)
}

/// Read back the one verification intent this tenant currently holds.
///
/// BJY-2: `begin_verification` commits its intent before it returns, so a
/// caller that loses the return value — a crash after the ledger commit, a
/// dropped handle, a restarted process — has no way to reconstruct the
/// challenge, the window or the snapshot from the public surface. This is that
/// read. It returns exactly what `begin_verification` returned for the same
/// recorded intent, so resuming through it and confirming with the result is
/// equivalent to never having lost the handle.
///
/// The read is idempotent and records nothing: it never opens, extends or
/// shortens a window, so retrying it cannot buy a caller more time, and it
/// never writes a second rollback snapshot. It is scoped to one contact under
/// one scope — a different contact or a different scope is refused rather than
/// answered — and it proves the intent's own bounded snapshot under its
/// recorded hash before returning, so a caller never receives an intent it
/// could not confirm against.
pub fn read_verification_intent(
    paths: &TenantPaths,
    scope_id: &str,
    contact_name: &str,
) -> Result<VerificationIntent> {
    validate_scope_id(scope_id)?;
    let workspace = Workspace::open(paths.clone())?;
    let _lock = workspace.lock()?;
    recover_locked(&workspace, scope_id)?;
    let ledger_bytes = workspace.read_required(LEDGER_FILE)?;
    let ledger = parse_ledger(&ledger_bytes, scope_id)?;
    let (contact_name, contact) = recorded_verification_contact(&ledger, contact_name)?;
    rollback_snapshot_bytes(&workspace, &contact.rollback_tx_id, &contact)?;
    let context = VerificationContext::open(
        &ledger,
        scope_id,
        &contact_name,
        &contact,
        &contact.rollback_tx_id,
        recorded_opened_at(&contact),
    )?;
    Ok(context.intent)
}

/// Resolve a recorded verification intent against the caller's round-trip
/// verdict.
///
/// A verified verdict advances the contact to `PeerVerified` and retires the
/// bounded snapshot. A failed verdict advances it to `VerificationFailed` and
/// keeps the snapshot, so the operator's retirement still has something to
/// verify against. An intent past its deadline advances to
/// `VerificationOverdue` and keeps the snapshot too; a late verdict never
/// promotes.
pub fn confirm_verification(
    paths: &TenantPaths,
    scope_id: &str,
    contact_name: &str,
    outcome: RoundTripOutcome,
    attestation: Option<&RoundTripAttestation>,
    now: i64,
) -> Result<(VerificationOutcome, ExchangeStatus)> {
    confirm_verification_with_crash(
        paths,
        scope_id,
        contact_name,
        outcome,
        attestation,
        now,
        None,
    )
}

fn confirm_verification_with_crash(
    paths: &TenantPaths,
    scope_id: &str,
    contact_name: &str,
    outcome: RoundTripOutcome,
    attestation: Option<&RoundTripAttestation>,
    now: i64,
    crash_point: Option<CrashPoint>,
) -> Result<(VerificationOutcome, ExchangeStatus)> {
    validate_scope_id(scope_id)?;
    if now < 0 {
        return Err(KeyManagerError::InvalidExchangeState);
    }
    let workspace = Workspace::open(paths.clone())?;
    let _lock = workspace.lock()?;
    recover_locked(&workspace, scope_id)?;

    let old_ledger = workspace.read_required(LEDGER_FILE)?;
    let old_config = workspace.read_required(CONFIG_FILE)?;
    let mut ledger = parse_ledger(&old_ledger, scope_id)?;
    let (contact_name, contact) = recorded_verification_contact(&ledger, contact_name)?;
    let context = VerificationContext::open(
        &ledger,
        scope_id,
        &contact_name,
        &contact,
        &contact.rollback_tx_id,
        recorded_opened_at(&contact),
    )?;
    // A late verdict never promotes: it resolves the intent to the overdue
    // state and keeps the snapshot so a retirement stays verifiable. BJY-3:
    // the presentation clock is its own leg from the observation window — a
    // decision at or before the deadline still has to bind an observation
    // inside it, and a decision after it is overdue whatever the attestation
    // claims to have observed.
    let state = if now > context.intent.verification_deadline {
        ExchangeState::VerificationOverdue
    } else {
        match outcome {
            RoundTripOutcome::Verified => {
                let bound = attestation
                    .filter(|value| attestation_is_bound(value, &context.intent, now))
                    .ok_or(KeyManagerError::InvalidRoundTrip)?;
                if canonical_artifact_bytes(bound)?.len() > MAX_ROUNDTRIP_ATTESTATION_BYTES {
                    return Err(KeyManagerError::InvalidRoundTrip);
                }
                ExchangeState::PeerVerified
            }
            RoundTripOutcome::Failed => ExchangeState::VerificationFailed,
        }
    };
    let proof = match attestation {
        Some(value) if state == ExchangeState::PeerVerified => {
            sha256(&canonical_artifact_bytes(value)?)
        }
        _ => String::new(),
    };
    commit_verification(
        &workspace,
        &mut ledger,
        &old_ledger,
        &old_config,
        &context,
        state,
        &proof,
        crash_point,
    )
}

/// Commit one verification decision and retire what that decision retires.
#[allow(clippy::too_many_arguments)]
fn commit_verification(
    workspace: &Workspace,
    ledger: &mut Ledger,
    old_ledger: &[u8],
    old_config: &[u8],
    context: &VerificationContext,
    state: ExchangeState,
    proof: &str,
    crash_point: Option<CrashPoint>,
) -> Result<(VerificationOutcome, ExchangeStatus)> {
    let intent = &context.intent;
    let Some(contact) = ledger.contacts.get(&intent.contact_name).cloned() else {
        return Err(KeyManagerError::ContactNotFound);
    };
    let verified = state == ExchangeState::PeerVerified;
    // Only a verified contact may travel in a migration bundle, so its stage
    // columns are cleared with the decision. Every other outcome keeps them,
    // which is what keeps the contact unsettled until an operator retires it.
    let resolved = if verified {
        resolved_contact(contact, state)
    } else {
        LedgerContact {
            state: state.as_str().to_owned(),
            ..contact
        }
    };
    ledger
        .contacts
        .insert(intent.contact_name.clone(), resolved);
    let new_ledger = ledger_bytes(ledger)?;
    exchange_journal(
        workspace,
        ExchangeJournalRequest {
            scope_id: ledger.scope_id.as_str(),
            operation: "exchange-verification",
            contact_name: &intent.contact_name,
            contact_id: &intent.contact_id,
            offer_id: &intent.offer_id,
            peer_contact_id: None,
            transcript: Some(&intent.transcript),
            generation: intent.generation,
            peer_generation: 0,
            peer_artifact: None,
            old_config: Some(old_config),
            old_ledger: Some(old_ledger),
            new_config: old_config,
            new_ledger: &new_ledger,
            operation_kind: "exchange-verification",
            rollback_contact_toml_hash: Some(&context.rollback_hash),
            confirmed_peer_fingerprint: Some(&intent.peer_fingerprint),
            rollback_tx_id: Some(&context.snapshot_tx_id),
            verification_challenge: &intent.challenge,
            verification_proof: proof,
            crash_point,
        },
    )?;
    if verified {
        workspace.remove_if_present(&format!("{ROLLBACK_DIR}/{}.toml", context.snapshot_tx_id))?;
    }
    let outcome = match state {
        ExchangeState::PeerVerified => VerificationOutcome::PeerVerified,
        ExchangeState::VerificationOverdue => VerificationOutcome::Overdue,
        ExchangeState::Cancelled => VerificationOutcome::Retired,
        _ => VerificationOutcome::Failed,
    };
    Ok((outcome, intent.status(state)))
}

/// Retire a verification intent and remove this contact from the
/// configuration.
///
/// This is the only path out of `VerificationOverdue` and
/// `VerificationFailed`, and it is deliberately an explicit operator decision:
/// nothing here ever restores a key a failed or overdue verification could not
/// attest. The contact is removed against the configuration as it stands, so a
/// contact installed during the verification window survives it.
pub fn retire_verification(
    paths: &TenantPaths,
    scope_id: &str,
    contact_name: &str,
    now: i64,
) -> Result<(VerificationOutcome, ExchangeStatus)> {
    retire_verification_with_crash(paths, scope_id, contact_name, now, None)
}

fn retire_verification_with_crash(
    paths: &TenantPaths,
    scope_id: &str,
    contact_name: &str,
    now: i64,
    crash_point: Option<CrashPoint>,
) -> Result<(VerificationOutcome, ExchangeStatus)> {
    validate_scope_id(scope_id)?;
    if now < 0 {
        return Err(KeyManagerError::InvalidExchangeState);
    }
    let workspace = Workspace::open(paths.clone())?;
    let _lock = workspace.lock()?;
    recover_locked(&workspace, scope_id)?;

    let old_ledger = workspace.read_required(LEDGER_FILE)?;
    let old_config = workspace.read_required(CONFIG_FILE)?;
    let mut ledger = parse_ledger(&old_ledger, scope_id)?;
    let (contact_name, contact) = retireable_verification_contact(&ledger, contact_name)?;
    let context = VerificationContext::open(
        &ledger,
        scope_id,
        &contact_name,
        &contact,
        &contact.rollback_tx_id,
        recorded_opened_at(&contact),
    )?;
    // The bounded snapshot must still be the one this intent recorded; a
    // mismatched or missing snapshot fails closed rather than reverting blind.
    rollback_snapshot_bytes(&workspace, &context.snapshot_tx_id, &contact)?;
    let reverted = config_without_contact(&old_config, &contact_name)?;
    let reservation = verification_reservation(&ledger, &contact_name, &contact)?;
    retire_verified_exchange(&mut ledger, &contact_name, reservation)?;
    contacts_agree_with_ledger(&reverted, &ledger)?;
    let new_ledger = ledger_bytes(&ledger)?;

    exchange_journal(
        &workspace,
        ExchangeJournalRequest {
            scope_id,
            operation: "exchange-verification",
            contact_name: &contact_name,
            contact_id: &contact.contact_id,
            offer_id: &context.intent.offer_id,
            peer_contact_id: None,
            transcript: Some(&context.intent.transcript),
            generation: contact.generation,
            peer_generation: 0,
            peer_artifact: None,
            old_config: Some(&old_config),
            old_ledger: Some(&old_ledger),
            new_config: &reverted,
            new_ledger: &new_ledger,
            operation_kind: "exchange-verification",
            rollback_contact_toml_hash: Some(&context.rollback_hash),
            confirmed_peer_fingerprint: Some(&contact.peer_fingerprint),
            rollback_tx_id: Some(&context.snapshot_tx_id),
            verification_challenge: &context.intent.challenge,
            verification_proof: "",
            crash_point,
        },
    )?;
    workspace.remove_if_present(&format!("{ROLLBACK_DIR}/{}.toml", context.snapshot_tx_id))?;
    Ok((
        VerificationOutcome::Retired,
        context.intent.status(ExchangeState::Cancelled),
    ))
}

/// Commit the retired contact's removal and both replay records in one ledger
/// update. Only the state changes on the reservation verified above.
fn retire_verified_exchange(
    ledger: &mut Ledger,
    contact_name: &str,
    mut reservation: ExchangeTombstone,
) -> Result<()> {
    if ledger.contacts.remove(contact_name).is_none() {
        return Err(KeyManagerError::ContactNotFound);
    }
    // The reservation was verified against both stored records before this
    // call, so both are overwritten in one update. Only the state changes; the
    // transcript and both fingerprints stay exactly as they were.
    reservation.state = ExchangeState::Cancelled.as_str().to_owned();
    for offer_id in [
        reservation.local_offer_id.clone(),
        reservation.peer_offer_id.clone(),
    ] {
        ledger
            .consumed_exchange_ids
            .insert(offer_id, reservation.clone());
    }
    Ok(())
}

/// Retire the snapshot a committed verification decision no longer references.
///
/// A committed `begin_verification` leaves its intent live — the ledger contact
/// still names this operation's snapshot — so there is nothing to retire yet. A
/// committed decision that cleared the columns, or removed the contact, retires
/// the snapshot here, so a crash between the commit and the cleanup converges.
fn finalize_verification_cleanup(workspace: &Workspace, journal: &JournalFile) -> Result<()> {
    if journal.operation_kind != "exchange-verification" || journal.rollback_tx_id.is_empty() {
        return Ok(());
    }
    validate_transaction_id(&journal.rollback_tx_id)?;
    let ledger = parse_ledger(&workspace.read_required(LEDGER_FILE)?, &journal.scope_id)?;
    if ledger
        .contacts
        .get(&journal.contact_name)
        .is_some_and(|contact| contact.rollback_tx_id == journal.rollback_tx_id)
    {
        return Ok(());
    }
    workspace.remove_if_present(&format!("{ROLLBACK_DIR}/{}.toml", journal.rollback_tx_id))
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::sync::{
        Arc, Barrier,
        atomic::{AtomicUsize, Ordering},
    };

    use tempfile::TempDir;

    use super::*;

    const SCOPE: &str = "00112233445566778899aabbccddeeff";

    fn fixture() -> (TempDir, TenantPaths) {
        let temp = tempfile::tempdir().expect("fixture tempdir");
        let darkirc = temp.path().join("darkirc");
        fs::create_dir(&darkirc).expect("create darkirc fixture");
        fs::set_permissions(&darkirc, fs::Permissions::from_mode(0o700))
            .expect("secure darkirc fixture");
        (temp, TenantPaths::from_darkirc_dir(darkirc))
    }

    fn write_config(paths: &TenantPaths, contents: &str) {
        let path = paths.darkirc_dir().join(CONFIG_FILE);
        fs::write(&path, contents).expect("write config fixture");
        fs::set_permissions(path, fs::Permissions::from_mode(0o600))
            .expect("secure config fixture");
    }

    fn create_state_directory(paths: &TenantPaths, relative: &str) {
        let mut path = paths.darkirc_dir().to_path_buf();
        for component in relative.split('/') {
            path.push(component);
            if !path.exists() {
                fs::create_dir(&path).expect("create state directory");
            }
            fs::set_permissions(&path, fs::Permissions::from_mode(0o700))
                .expect("secure state directory");
        }
    }

    #[cfg(unix)]
    #[test]
    fn read_only_open_rejects_non_exact_directory_mode() {
        let (_temp, paths) = fixture();
        write_config(&paths, "irc_listen = \"tcp://127.0.0.1:21001\"\n");
        fs::set_permissions(paths.darkirc_dir(), fs::Permissions::from_mode(0o500))
            .expect("make state directory read-only");

        let error = inspect_contacts(&paths, None).expect_err("mode 0500 must fail closed");

        assert!(matches!(error, KeyManagerError::UnsafePath));
    }

    #[test]
    fn read_only_legacy_snapshot_has_writer_coordination() {
        let (_temp, paths) = fixture();
        write_config(&paths, "irc_listen = \"tcp://127.0.0.1:21001\"\n");

        let workspace = Workspace::open_read_only(paths).expect("open legacy workspace");
        let snapshot = workspace
            .read_snapshot()
            .expect("legacy snapshot should be readable");

        assert!(snapshot.is_some(), "legacy reads must hold a shared lock");
    }

    #[test]
    fn production_tenant_paths_require_expected_owner() {
        let error = TenantPaths::for_tenant("tenant", None, None)
            .expect_err("production paths must require owner identity");

        assert!(matches!(error, KeyManagerError::UnsafePath));
    }

    #[test]
    fn config_capability_rejects_wrong_owner_mode_and_hard_links() {
        use std::os::unix::fs::MetadataExt;

        let (_owner_temp, mut owner_paths) = fixture();
        write_config(&owner_paths, "irc_listen = \"tcp://127.0.0.1:21001\"\n");
        let uid = fs::metadata(owner_paths.darkirc_dir())
            .expect("state metadata")
            .uid();
        owner_paths.expected_uid = Some(uid.saturating_add(1));
        assert!(matches!(
            inspect_contacts(&owner_paths, None),
            Err(KeyManagerError::UnsafePath)
        ));

        let (_mode_temp, mode_paths) = fixture();
        write_config(&mode_paths, "irc_listen = \"tcp://127.0.0.1:21001\"\n");
        fs::set_permissions(
            mode_paths.darkirc_dir().join(CONFIG_FILE),
            fs::Permissions::from_mode(0o640),
        )
        .expect("weaken config mode");
        assert!(matches!(
            inspect_contacts(&mode_paths, None),
            Err(KeyManagerError::UnsafePath)
        ));

        let (_link_temp, link_paths) = fixture();
        write_config(&link_paths, "irc_listen = \"tcp://127.0.0.1:21001\"\n");
        fs::hard_link(
            link_paths.darkirc_dir().join(CONFIG_FILE),
            link_paths.darkirc_dir().join("config-copy"),
        )
        .expect("create hard link");
        assert!(matches!(
            inspect_contacts(&link_paths, None),
            Err(KeyManagerError::UnsafePath)
        ));
    }

    fn valid_public(byte: u8) -> String {
        bs58::encode([byte; 32]).into_string()
    }

    fn valid_private(byte: u8) -> String {
        bs58::encode([byte; 32]).into_string()
    }

    fn indexed_key(index: usize, seed: u8) -> String {
        let mut bytes = [seed; 32];
        bytes[..8].copy_from_slice(&(index as u64).to_be_bytes());
        bs58::encode(bytes).into_string()
    }

    fn manifest_with_contacts(count: usize) -> Vec<u8> {
        let attestation = attestation('a');
        let mut contacts = String::new();
        let mut ledger = empty_ledger(SCOPE);
        for index in 0..count {
            let name = format!("contact-{index:04}");
            let public = indexed_key(index, 1);
            let private = indexed_key(index, 2);
            contacts.push_str(&format!(
                "[contact.\"{name}\"]\ndm_chacha_public = \"{public}\"\nmy_dm_chacha_secret = \"{private}\"\n\n"
            ));
            ledger.contacts.insert(
                name,
                LedgerContact {
                    state: "legacy-active".to_owned(),
                    peer_fingerprint: public_fingerprint(&public).expect("valid public key"),
                    generation: 0,
                    contact_id: String::new(),
                    local_fingerprint: String::new(),
                    activation_deadline: 0,
                    rollback_tx_id: String::new(),
                    rollback_contact_toml_hash: String::new(),
                    pending_offer_id: String::new(),
                    compromised: false,
                    revocation_generation: 0,
                },
            );
        }
        let ledger_rendered = ledger_bytes(&ledger).expect("render contact ledger");
        let manifest = MigrationManifest {
            schema: MIGRATION_SCHEMA.to_owned(),
            scope_id: SCOPE.to_owned(),
            generator_profile: attestation.generator_profile,
            binary_sha256: attestation.binary_sha256,
            key_format: attestation.key_format,
            source_revision: attestation.source_revision,
            contacts_hash: sha256(contacts.as_bytes()),
            contacts_toml: contacts.into(),
            ledger,
            ledger_hash: sha256(&ledger_rendered),
        };
        serde_json::to_vec(&manifest).expect("serialize contact manifest")
    }

    fn attestation(digit: char) -> CompatibilityAttestation {
        CompatibilityAttestation::new(
            MIGRATION_GENERATOR_PROFILE,
            &format!("sha256:{}", digit.to_string().repeat(64)),
            MIGRATION_KEY_FORMAT,
            MIGRATION_SOURCE_REVISION,
        )
        .expect("valid test attestation")
    }

    fn baseline(port: u16) -> String {
        format!(
            "irc_listen = \"tcp://127.0.0.1:{port}\"\n\n[rpc]\nrpc_listen = \"tcp://127.0.0.1:{}\"\n\n[net]\noutbound_connections = 7\n",
            port + 1
        )
    }

    fn assert_contact_field(config: &[u8], name: &str, field: &str, expected: &str) {
        let document = parse_document(config).expect("parse contact config");
        let contacts = document
            .table
            .get("contact")
            .and_then(Value::as_table)
            .expect("contact table");
        let contact = contacts
            .get(name)
            .and_then(Value::as_table)
            .expect("named contact");
        assert_eq!(contact.get(field).and_then(Value::as_str), Some(expected));
    }

    #[test]
    fn baseline_update_preserves_contacts_and_unknown_fields() {
        let (_temp, paths) = fixture();
        let public = valid_public(42);
        let private = valid_private(43);
        write_config(
            &paths,
            &format!(
                r#"irc_listen = "old"
operator_extension = "keep"

[rpc]
rpc_listen = "old"
operator_rpc_extension = true

[net]
contact = "keep-nested"

[contact."alice"]
dm_chacha_public = "{public}"
my_dm_chacha_secret = "{private}"
legacy_field = "keep"
"#
            ),
        );

        let result = update_baseline(&paths, SCOPE, baseline(21001).as_bytes())
            .expect("contact-preserving update");

        assert!(result.changed);
        let rendered = fs::read_to_string(paths.darkirc_dir().join(CONFIG_FILE))
            .expect("read rendered config");
        assert!(rendered.contains("tcp://127.0.0.1:21001"));
        assert!(rendered.contains("operator_extension = \"keep\""));
        assert!(rendered.contains("operator_rpc_extension = true"));
        assert!(rendered.contains("contact = \"keep-nested\""));
        assert_contact_field(rendered.as_bytes(), "alice", "dm_chacha_public", &public);
        assert!(rendered.contains(&private));
        assert!(rendered.contains("legacy_field = \"keep\""));
        assert_eq!(
            fs::metadata(paths.darkirc_dir().join(CONFIG_FILE))
                .expect("config metadata")
                .permissions()
                .mode()
                & 0o777,
            0o600
        );
    }

    #[test]
    fn baseline_rewrites_preserve_unadopted_contacts_before_adoption() {
        let (_temp, paths) = fixture();
        let public = valid_public(44);
        let private = valid_private(45);
        write_config(
            &paths,
            &format!(
                r#"irc_listen = "old"

[contact."alice"]
dm_chacha_public = "{public}"
my_dm_chacha_secret = "{private}"
"#
            ),
        );

        update_baseline(&paths, SCOPE, baseline(21001).as_bytes())
            .expect("first baseline update preserves legacy contact");
        update_baseline(&paths, SCOPE, baseline(22001).as_bytes())
            .expect("second baseline update must remain contact-preserving");

        let rendered = fs::read(paths.darkirc_dir().join(CONFIG_FILE)).expect("read config");
        assert!(
            rendered
                .windows(b"22001".len())
                .any(|window| window == b"22001")
        );
        assert_contact_field(&rendered, "alice", "dm_chacha_public", &public);
        assert_contact_field(&rendered, "alice", "my_dm_chacha_secret", &private);
    }

    #[test]
    fn concurrent_baseline_writers_serialize_without_losing_contacts() {
        let (_temp, paths) = fixture();
        let public = valid_public(45);
        let private = valid_private(46);
        write_config(
            &paths,
            &format!(
                "[contact.\"alice\"]\ndm_chacha_public = \"{public}\"\nmy_dm_chacha_secret = \"{private}\"\n"
            ),
        );
        let first_paths = paths.clone();
        let second_paths = paths.clone();
        let first = std::thread::spawn(move || {
            update_baseline(&first_paths, SCOPE, baseline(22001).as_bytes())
        });
        let second = std::thread::spawn(move || {
            update_baseline(&second_paths, SCOPE, baseline(23001).as_bytes())
        });
        first
            .join()
            .expect("first writer thread")
            .expect("first writer");
        second
            .join()
            .expect("second writer thread")
            .expect("second writer");

        let config = fs::read(paths.darkirc_dir().join(CONFIG_FILE)).expect("settled config");
        assert_contact_field(&config, "alice", "dm_chacha_public", &public);
        assert_contact_field(&config, "alice", "my_dm_chacha_secret", &private);
        assert!(parse_document(&config).is_ok());
        assert!(
            secure_directory_files(
                &Workspace::open(paths).expect("workspace"),
                TRANSACTIONS_DIR
            )
            .expect("transaction inventory")
            .is_empty()
        );
    }

    #[test]
    fn invalid_baseline_leaves_existing_files_untouched() {
        let (_temp, paths) = fixture();
        let original = "irc_listen = \"old\"\n";
        write_config(&paths, original);

        let error =
            update_baseline(&paths, SCOPE, b"not = [valid").expect_err("invalid TOML must fail");

        assert!(matches!(error, KeyManagerError::InvalidToml));
        assert_eq!(
            fs::read_to_string(paths.darkirc_dir().join(CONFIG_FILE)).expect("read original"),
            original
        );
        assert!(!paths.darkirc_dir().join(LEDGER_FILE).exists());
    }

    #[test]
    fn recovery_finishes_config_after_ledger_commit() {
        let (_temp, paths) = fixture();
        update_baseline(&paths, SCOPE, baseline(21001).as_bytes()).expect("initial update");

        let error = update_baseline_at(
            &paths,
            SCOPE,
            baseline(22001).as_bytes(),
            Some(CrashPoint::AfterLedger),
        )
        .expect_err("inject crash after ledger");
        assert!(matches!(&error, KeyManagerError::CrashInjected));
        let before = fs::read_to_string(paths.darkirc_dir().join(CONFIG_FILE))
            .expect("read pre-recovery config");
        assert!(before.contains("21001"));

        recover(&paths, SCOPE).expect("recover exact journaled config");

        let after = fs::read_to_string(paths.darkirc_dir().join(CONFIG_FILE))
            .expect("read recovered config");
        assert!(after.contains("22001"));
        assert_eq!(
            fs::read_dir(paths.darkirc_dir().join(TRANSACTIONS_DIR))
                .expect("read transactions")
                .count(),
            0
        );
    }

    #[test]
    fn recovery_finishes_cleanup_after_config_commit() {
        let (_temp, paths) = fixture();
        update_baseline(&paths, SCOPE, baseline(21001).as_bytes()).expect("initial update");

        let error = update_baseline_at(
            &paths,
            SCOPE,
            baseline(22001).as_bytes(),
            Some(CrashPoint::AfterConfig),
        )
        .expect_err("inject crash after config");
        assert!(matches!(error, KeyManagerError::CrashInjected));

        let installed = fs::read_to_string(paths.darkirc_dir().join(CONFIG_FILE))
            .expect("read installed config");
        assert!(installed.contains("22001"));

        recover(&paths, SCOPE).expect("finish committed transaction cleanup");

        let recovered = fs::read_to_string(paths.darkirc_dir().join(CONFIG_FILE))
            .expect("read recovered config");
        assert_eq!(installed, recovered);
        assert_eq!(
            fs::read_dir(paths.darkirc_dir().join(TRANSACTIONS_DIR))
                .expect("read transactions")
                .count(),
            0
        );
        assert_eq!(
            fs::read_dir(paths.darkirc_dir().join(CANDIDATES_DIR))
                .expect("read candidates")
                .count(),
            0
        );
    }

    #[test]
    fn recovery_completes_valid_interrupted_migration_export() {
        let (_temp, paths) = fixture();
        update_baseline(&paths, SCOPE, baseline(21001).as_bytes()).expect("initial update");
        export_migration(&paths, SCOPE, &attestation('a')).expect("export migration");
        let final_path = paths.darkirc_dir().join(MIGRATION_FILE);
        let candidate_path = paths.darkirc_dir().join(MIGRATION_FILE_NEXT);
        let expected = fs::read(&final_path).expect("read exported migration");
        fs::rename(&final_path, &candidate_path).expect("simulate crash before export rename");

        recover(&paths, SCOPE).expect("complete interrupted migration export");

        assert_eq!(
            fs::read(&final_path).expect("read recovered migration"),
            expected
        );
        assert!(!candidate_path.exists());
    }

    #[test]
    fn failed_journal_recovery_preserves_migration_candidate() {
        let (_temp, paths) = fixture();
        update_baseline(&paths, SCOPE, baseline(21001).as_bytes()).expect("initial update");
        let error = update_baseline_at(
            &paths,
            SCOPE,
            baseline(22001).as_bytes(),
            Some(CrashPoint::AfterLedger),
        )
        .expect_err("inject crash after ledger");
        assert!(matches!(error, KeyManagerError::CrashInjected));

        let migration_candidate = paths.darkirc_dir().join(MIGRATION_FILE_NEXT);
        let manifest: MigrationManifest =
            serde_json::from_slice(&manifest_with_contacts(0)).expect("parse migration manifest");
        let migration_bytes = migration_bytes(&manifest)
            .expect("render canonical migration manifest")
            .to_vec();
        fs::write(&migration_candidate, &migration_bytes).expect("write migration candidate");
        fs::set_permissions(&migration_candidate, fs::Permissions::from_mode(0o600))
            .expect("secure migration candidate");
        fs::write(paths.darkirc_dir().join(CONFIG_FILE), baseline(23001))
            .expect("write unexpected current config");

        let error = recover(&paths, SCOPE).expect_err("ambiguous hashes must fail closed");

        assert!(matches!(error, KeyManagerError::RecoveryRequired));
        assert_eq!(
            fs::read(&migration_candidate).expect("read preserved migration candidate"),
            migration_bytes
        );
        assert_eq!(
            fs::read_dir(paths.darkirc_dir().join(TRANSACTIONS_DIR))
                .expect("read preserved journal")
                .filter_map(std::result::Result::ok)
                .count(),
            1
        );
    }

    #[test]
    fn read_only_snapshots_fail_closed_without_recovering_transaction() {
        let (_temp, paths) = fixture();
        update_baseline(&paths, SCOPE, baseline(21001).as_bytes()).expect("initial update");
        let error = update_baseline_at(
            &paths,
            SCOPE,
            baseline(22001).as_bytes(),
            Some(CrashPoint::AfterJournal),
        )
        .expect_err("inject crash after journal");
        assert!(matches!(error, KeyManagerError::CrashInjected));

        let config_before = fs::read(paths.darkirc_dir().join(CONFIG_FILE)).expect("config before");
        let ledger_before = fs::read(paths.darkirc_dir().join(LEDGER_FILE)).expect("ledger before");
        let candidate_count = fs::read_dir(paths.darkirc_dir().join(CANDIDATES_DIR))
            .expect("candidate directory")
            .count();
        let journal_count = fs::read_dir(paths.darkirc_dir().join(TRANSACTIONS_DIR))
            .expect("transaction directory")
            .count();

        let inspect_error = inspect_contacts(&paths, Some(SCOPE))
            .expect_err("inspection must not expose an unfinished transaction");
        let doctor_error = doctor_contacts(&paths, Some(SCOPE))
            .expect_err("doctor must not expose an unfinished transaction");
        let ledger_error =
            read_ledger(&paths, SCOPE).expect_err("ledger read must require recovery");

        assert!(matches!(inspect_error, KeyManagerError::RecoveryRequired));
        assert!(matches!(doctor_error, KeyManagerError::RecoveryRequired));
        assert!(matches!(ledger_error, KeyManagerError::RecoveryRequired));
        assert_eq!(
            fs::read(paths.darkirc_dir().join(CONFIG_FILE)).expect("config after"),
            config_before
        );
        assert_eq!(
            fs::read(paths.darkirc_dir().join(LEDGER_FILE)).expect("ledger after"),
            ledger_before
        );
        assert_eq!(
            fs::read_dir(paths.darkirc_dir().join(CANDIDATES_DIR))
                .expect("candidate directory after")
                .count(),
            candidate_count
        );
        assert_eq!(
            fs::read_dir(paths.darkirc_dir().join(TRANSACTIONS_DIR))
                .expect("transaction directory after")
                .count(),
            journal_count
        );
    }

    #[test]
    fn recovery_rejects_deferred_future_stage_journal() {
        let (_temp, paths) = fixture();
        update_baseline(&paths, SCOPE, baseline(21001).as_bytes()).expect("initial update");
        let error = update_baseline_at(
            &paths,
            SCOPE,
            baseline(22001).as_bytes(),
            Some(CrashPoint::AfterJournal),
        )
        .expect_err("inject crash after journal");
        assert!(matches!(error, KeyManagerError::CrashInjected));

        let journal_path = fs::read_dir(paths.darkirc_dir().join(TRANSACTIONS_DIR))
            .expect("transaction directory")
            .next()
            .expect("journal entry")
            .expect("journal path")
            .path();
        let mut journal: JournalFile =
            serde_json::from_slice(&fs::read(&journal_path).expect("read journal"))
                .expect("parse journal");
        journal.operation = "exchange-activation".to_owned();
        journal.operation_kind = "exchange-activation".to_owned();
        journal.phase = JournalPhase::ActivationStarted.as_str().to_owned();
        fs::write(
            &journal_path,
            journal_bytes(&journal).expect("render journal"),
        )
        .expect("write future-stage journal");
        let config_before = fs::read(paths.darkirc_dir().join(CONFIG_FILE)).expect("config before");
        let ledger_before = fs::read(paths.darkirc_dir().join(LEDGER_FILE)).expect("ledger before");

        let error = recover(&paths, SCOPE).expect_err("future-stage journal must fail closed");

        assert!(matches!(error, KeyManagerError::RecoveryRequired));
        assert_eq!(
            fs::read(paths.darkirc_dir().join(CONFIG_FILE)).expect("config after"),
            config_before
        );
        assert_eq!(
            fs::read(paths.darkirc_dir().join(LEDGER_FILE)).expect("ledger after"),
            ledger_before
        );
        assert!(journal_path.exists());
    }

    #[test]
    fn read_only_snapshot_rejects_interrupted_manifest_candidate() {
        let (_temp, paths) = fixture();
        update_baseline(&paths, SCOPE, baseline(21001).as_bytes()).expect("initial update");
        let candidate = paths.darkirc_dir().join(format!("{MIGRATION_FILE}.next"));
        fs::write(&candidate, b"partial manifest").expect("write manifest candidate");
        fs::set_permissions(&candidate, fs::Permissions::from_mode(0o600))
            .expect("secure manifest candidate");

        let error = inspect_contacts(&paths, Some(SCOPE))
            .expect_err("read-only inspection must reject an interrupted manifest write");

        assert!(matches!(error, KeyManagerError::RecoveryRequired));
        assert!(candidate.exists());
    }

    #[test]
    fn crash_after_journal_keeps_old_state_and_replay_succeeds() {
        let (_temp, paths) = fixture();
        update_baseline(&paths, SCOPE, baseline(21001).as_bytes()).expect("initial update");

        let error = update_baseline_at(
            &paths,
            SCOPE,
            baseline(22001).as_bytes(),
            Some(CrashPoint::AfterJournal),
        )
        .expect_err("inject crash after journal");
        assert!(matches!(error, KeyManagerError::CrashInjected));

        recover(&paths, SCOPE).expect("discard uncommitted candidates");
        let old =
            fs::read_to_string(paths.darkirc_dir().join(CONFIG_FILE)).expect("read old config");
        assert!(old.contains("21001"));
        update_baseline(&paths, SCOPE, baseline(22001).as_bytes()).expect("replay update");
        let new = fs::read_to_string(paths.darkirc_dir().join(CONFIG_FILE))
            .expect("read replayed config");
        assert!(new.contains("22001"));
    }

    #[test]
    fn repeated_identical_update_does_not_create_a_transaction() {
        let (_temp, paths) = fixture();
        update_baseline(&paths, SCOPE, baseline(21001).as_bytes()).expect("initial update");

        let replay =
            update_baseline(&paths, SCOPE, baseline(21001).as_bytes()).expect("idempotent replay");

        assert!(!replay.changed);
        assert!(replay.transaction_id.is_none());
        assert_eq!(
            fs::read_dir(paths.darkirc_dir().join(TRANSACTIONS_DIR))
                .expect("read transactions")
                .count(),
            0
        );
    }

    #[test]
    fn adoption_writes_metadata_only_and_marks_unattested_contacts_noncompliant() {
        let (_temp, paths) = fixture();
        let alice_public = valid_public(1);
        let bob_public = valid_public(2);
        let alice_private = valid_private(3);
        let bob_private = valid_private(4);
        write_config(
            &paths,
            &format!(
                r#"[contact."alice"]
dm_chacha_public = "{alice_public}"
my_dm_chacha_secret = "{alice_private}"

[contact."bob"]
dm_chacha_public = "{bob_public}"
my_dm_chacha_secret = "{bob_private}"
"#
            ),
        );

        adopt_contacts(&paths, SCOPE).expect("adopt legacy contacts");

        let ledger_bytes =
            fs::read(paths.darkirc_dir().join(LEDGER_FILE)).expect("read adopted ledger");
        let ledger_text = std::str::from_utf8(&ledger_bytes).expect("ledger utf8");
        assert!(!ledger_text.contains(&alice_private));
        assert!(!ledger_text.contains(&bob_private));
        assert!(!ledger_text.contains(&alice_public));
        let ledger = parse_ledger(&ledger_bytes, SCOPE).expect("parse adopted ledger");
        assert_eq!(ledger.contacts["alice"].state, "legacy-noncompliant");
        assert_eq!(ledger.contacts["bob"].state, "legacy-noncompliant");
        assert!(
            ledger.contacts["alice"]
                .peer_fingerprint
                .starts_with("sha256:")
        );
    }

    #[test]
    fn adoption_is_idempotent_and_scope_conflicts_do_not_mutate() {
        let (_temp, paths) = fixture();
        write_config(
            &paths,
            &format!(
                "[contact.\"alice\"]\ndm_chacha_public = \"{}\"\nmy_dm_chacha_secret = \"{}\"\n",
                valid_public(3),
                valid_private(5)
            ),
        );
        adopt_contacts(&paths, SCOPE).expect("first adoption");
        let before = fs::read(paths.darkirc_dir().join(LEDGER_FILE)).expect("read ledger");

        let replay = adopt_contacts(&paths, SCOPE).expect("idempotent adoption");
        assert!(!replay.changed);
        let error =
            adopt_contacts(&paths, "ffeeddccbbaa99887766554433221100").expect_err("scope conflict");
        assert!(matches!(error, KeyManagerError::ScopeConflict));
        let after = fs::read(paths.darkirc_dir().join(LEDGER_FILE)).expect("read ledger again");
        assert_eq!(before, after);
    }

    #[test]
    fn inspection_reports_adopted_ledger_state() {
        let (_temp, paths) = fixture();
        write_config(
            &paths,
            &format!(
                "[contact.\"alice\"]\ndm_chacha_public = \"{}\"\nmy_dm_chacha_secret = \"{}\"\n",
                valid_public(6),
                valid_private(7)
            ),
        );
        adopt_contacts(&paths, SCOPE).expect("adopt contact");

        let contacts = inspect_contacts(&paths, Some(SCOPE)).expect("inspect adopted contact");
        assert_eq!(contacts.len(), 1);
        assert_eq!(contacts[0].state, "legacy-noncompliant");
    }

    #[test]
    fn inspection_rejects_foreign_scope_ledger() {
        let (_temp, paths) = fixture();
        write_config(
            &paths,
            &format!(
                "[contact.\"alice\"]\ndm_chacha_public = \"{}\"\nmy_dm_chacha_secret = \"{}\"\n",
                valid_public(6),
                valid_private(7)
            ),
        );
        adopt_contacts(&paths, SCOPE).expect("adopt contact");

        let error = inspect_contacts(&paths, Some("ffeeddccbbaa99887766554433221100"))
            .expect_err("foreign ledger scope must fail closed");

        assert!(matches!(error, KeyManagerError::ScopeConflict));
    }

    #[test]
    fn doctor_reports_reuse_unknown_fields_and_missing_ledger_read_only() {
        let (_temp, paths) = fixture();
        write_config(
            &paths,
            &format!(
                "[contact.\"alice\"]\ndm_chacha_public = \"{}\"\nmy_dm_chacha_secret = \"{private}\"\nlegacy_field = \"keep\"\n\n[contact.\"bob\"]\ndm_chacha_public = \"{}\"\nmy_dm_chacha_secret = \"{private}\"\n",
                valid_public(21),
                valid_public(22),
                private = valid_private(23)
            ),
        );

        let report = doctor_contacts(&paths, None).expect("read-only legacy doctor");
        let codes = report
            .issues
            .iter()
            .map(|issue| issue.code.as_str())
            .collect::<HashSet<_>>();

        assert!(codes.contains("private-key-reuse"));
        assert!(codes.contains("unknown-contact-fields"));
        assert!(codes.contains("ledger-missing"));
        assert!(!paths.darkirc_dir().join(LEDGER_FILE).exists());
    }

    #[test]
    fn doctor_allows_missing_transaction_directories() {
        let (_temp, paths) = fixture();
        write_config(&paths, "irc_listen = \"tcp://127.0.0.1:21001\"\n");

        let report = doctor_contacts(&paths, None).expect("doctor missing directories");

        assert!(report.issues.is_empty());
        assert!(!paths.darkirc_dir().join(KEY_EXCHANGE_DIR).exists());
    }

    #[test]
    fn doctor_ignores_empty_transaction_directory() {
        let (_temp, paths) = fixture();
        write_config(&paths, "irc_listen = \"tcp://127.0.0.1:21001\"\n");
        create_state_directory(&paths, PENDING_DIR);

        let report = doctor_contacts(&paths, None).expect("doctor empty directory");

        assert!(report.issues.is_empty());
    }

    #[test]
    fn doctor_reports_nonempty_transaction_directory() {
        let (_temp, paths) = fixture();
        write_config(&paths, "irc_listen = \"tcp://127.0.0.1:21001\"\n");
        create_state_directory(&paths, PENDING_DIR);
        fs::write(
            paths.darkirc_dir().join(PENDING_DIR).join("pending.json"),
            b"pending",
        )
        .expect("write pending marker");

        let report = doctor_contacts(&paths, None).expect("doctor nonempty directory");

        assert!(report.issues.iter().any(|issue| {
            issue.code == "transactional-state-present" && issue.contacts == [PENDING_DIR]
        }));
    }

    #[cfg(unix)]
    #[test]
    fn doctor_rejects_symlink_transaction_directory() {
        use std::os::unix::fs::symlink;

        let (temp, paths) = fixture();
        write_config(&paths, "irc_listen = \"tcp://127.0.0.1:21001\"\n");
        create_state_directory(&paths, KEY_EXCHANGE_DIR);
        let outside = temp.path().join("outside");
        fs::create_dir(&outside).expect("create symlink target");
        symlink(&outside, paths.darkirc_dir().join(PENDING_DIR)).expect("create state symlink");

        let error = doctor_contacts(&paths, None).expect_err("symlink must fail closed");

        assert!(matches!(error, KeyManagerError::UnsafePath));
    }

    #[test]
    fn doctor_rejects_non_directory_transaction_path() {
        let (_temp, paths) = fixture();
        write_config(&paths, "irc_listen = \"tcp://127.0.0.1:21001\"\n");
        create_state_directory(&paths, KEY_EXCHANGE_DIR);
        fs::write(paths.darkirc_dir().join(PENDING_DIR), b"not a directory")
            .expect("write transaction path");

        let error = doctor_contacts(&paths, None).expect_err("file must fail closed");

        assert!(matches!(error, KeyManagerError::UnsafePath));
    }

    #[cfg(unix)]
    #[test]
    fn doctor_rejects_bad_transaction_directory_mode() {
        let (_temp, paths) = fixture();
        write_config(&paths, "irc_listen = \"tcp://127.0.0.1:21001\"\n");
        create_state_directory(&paths, PENDING_DIR);
        fs::set_permissions(
            paths.darkirc_dir().join(PENDING_DIR),
            fs::Permissions::from_mode(0o755),
        )
        .expect("weaken transaction directory mode");

        let error = doctor_contacts(&paths, None).expect_err("bad mode must fail closed");

        assert!(matches!(error, KeyManagerError::UnsafePath));
    }

    #[test]
    fn doctor_transaction_inspection_is_read_only() {
        let (_temp, paths) = fixture();
        write_config(&paths, "irc_listen = \"tcp://127.0.0.1:21001\"\n");
        create_state_directory(&paths, PENDING_DIR);
        let marker = paths.darkirc_dir().join(PENDING_DIR).join("pending.json");
        fs::write(&marker, b"unchanged").expect("write pending marker");

        doctor_contacts(&paths, None).expect("read-only doctor");

        assert_eq!(fs::read(marker).expect("read pending marker"), b"unchanged");
        assert!(!paths.darkirc_dir().join(LEDGER_FILE).exists());
        assert!(!paths.darkirc_dir().join(CANDIDATES_DIR).exists());
        assert!(!paths.darkirc_dir().join(TRANSACTIONS_DIR).exists());
        assert!(!paths.darkirc_dir().join(ROLLBACK_DIR).exists());
    }

    #[test]
    fn adoption_rejects_private_reuse_without_creating_ledger() {
        let (_temp, paths) = fixture();
        write_config(
            &paths,
            &format!(
                "[contact.\"alice\"]\ndm_chacha_public = \"{}\"\nmy_dm_chacha_secret = \"{private}\"\n\n[contact.\"bob\"]\ndm_chacha_public = \"{}\"\nmy_dm_chacha_secret = \"{private}\"\n",
                valid_public(1),
                valid_public(2),
                private = valid_private(24)
            ),
        );

        let error = adopt_contacts(&paths, SCOPE).expect_err("private reuse must block adoption");

        assert!(matches!(error, KeyManagerError::ContactConflict));
        assert!(!paths.darkirc_dir().join(LEDGER_FILE).exists());
    }

    #[test]
    fn adoption_rejects_duplicate_peer_keys_without_creating_ledger() {
        let (_temp, paths) = fixture();
        let public = valid_public(12);
        let alice_private = valid_private(25);
        let bob_private = valid_private(26);
        write_config(
            &paths,
            &format!(
                "[contact.\"alice\"]\ndm_chacha_public = \"{public}\"\nmy_dm_chacha_secret = \"{alice_private}\"\n\n[contact.\"bob\"]\ndm_chacha_public = \"{public}\"\nmy_dm_chacha_secret = \"{bob_private}\"\n"
            ),
        );

        let error = adopt_contacts(&paths, SCOPE).expect_err("peer key reuse must block adoption");

        assert!(matches!(error, KeyManagerError::ContactConflict));
        assert!(!paths.darkirc_dir().join(LEDGER_FILE).exists());
    }

    #[test]
    fn adoption_rejects_malformed_private_key_without_creating_ledger() {
        let (_temp, paths) = fixture();
        write_config(
            &paths,
            &format!(
                "[contact.\"alice\"]\ndm_chacha_public = \"{}\"\nmy_dm_chacha_secret = \"not-base58!\"\n",
                valid_public(14)
            ),
        );

        let error = adopt_contacts(&paths, SCOPE).expect_err("private key format must be checked");

        assert!(matches!(error, KeyManagerError::InvalidToml));
        assert!(!paths.darkirc_dir().join(LEDGER_FILE).exists());
    }

    #[test]
    fn recovery_cleans_unjournaled_candidate_after_precommit_crash() {
        let (_temp, paths) = fixture();
        update_baseline(&paths, SCOPE, baseline(21001).as_bytes()).expect("initial update");
        let candidate = paths
            .darkirc_dir()
            .join(CANDIDATES_DIR)
            .join("0123456789abcdef0123456789abcdef.toml");
        fs::write(&candidate, b"uncommitted").expect("write orphan candidate");
        fs::set_permissions(&candidate, fs::Permissions::from_mode(0o600))
            .expect("secure orphan candidate");

        recover(&paths, SCOPE).expect("orphan candidate is safe to discard");

        assert!(!candidate.exists());
    }

    #[test]
    fn recovery_rejects_foreign_scope_before_mutation() {
        let (_temp, paths) = fixture();
        update_baseline(&paths, SCOPE, baseline(21001).as_bytes()).expect("initial update");
        let error = update_baseline_at(
            &paths,
            SCOPE,
            baseline(22001).as_bytes(),
            Some(CrashPoint::AfterLedger),
        )
        .expect_err("inject crash after ledger");
        assert!(matches!(error, KeyManagerError::CrashInjected));
        let config_before = fs::read(paths.darkirc_dir().join(CONFIG_FILE)).expect("config before");

        let error = recover(&paths, "ffeeddccbbaa99887766554433221100")
            .expect_err("foreign scope recovery must fail closed");

        assert!(matches!(error, KeyManagerError::ScopeConflict));
        assert_eq!(
            fs::read(paths.darkirc_dir().join(CONFIG_FILE)).expect("config after"),
            config_before
        );
    }

    #[cfg(unix)]
    #[test]
    fn config_symlink_is_rejected_without_touching_target() {
        use std::os::unix::fs::symlink;

        let (_temp, paths) = fixture();
        let outside = paths
            .darkirc_dir()
            .parent()
            .expect("fixture parent")
            .join("outside");
        fs::write(&outside, "unchanged").expect("write outside target");
        fs::set_permissions(&outside, fs::Permissions::from_mode(0o600))
            .expect("secure outside target");
        symlink(&outside, paths.darkirc_dir().join(CONFIG_FILE)).expect("create config symlink");

        let error = update_baseline(&paths, SCOPE, baseline(21001).as_bytes())
            .expect_err("reject config symlink");

        assert!(matches!(error, KeyManagerError::UnsafePath));
        assert_eq!(
            fs::read_to_string(outside).expect("read outside target"),
            "unchanged"
        );
    }

    #[test]
    fn nickname_path_injection_is_rejected_without_mutation() {
        let (_temp, paths) = fixture();
        let original = format!(
            "[contact.\"../escape\"]\ndm_chacha_public = \"{}\"\nmy_dm_chacha_secret = \"{}\"\n",
            valid_public(4),
            valid_private(27)
        );
        write_config(&paths, &original);

        let error = update_baseline(&paths, SCOPE, baseline(21001).as_bytes())
            .expect_err("reject nickname path injection");

        assert!(matches!(error, KeyManagerError::InvalidContact));
        assert_eq!(
            fs::read_to_string(paths.darkirc_dir().join(CONFIG_FILE)).expect("read original"),
            original
        );
    }

    #[test]
    fn structured_migration_preserves_contacts_but_keeps_target_ports() {
        let (_source_temp, source) = fixture();
        let public = valid_public(5);
        let private = valid_private(28);
        write_config(
            &source,
            &format!(
                "irc_listen = \"tcp://127.0.0.1:21001\"\n\n[contact.\"alice\"]\ndm_chacha_public = \"{public}\"\nmy_dm_chacha_secret = \"{private}\"\n"
            ),
        );
        adopt_contacts(&source, SCOPE).expect("source adoption");

        export_migration(&source, SCOPE, &attestation('a')).expect("settled source export");
        let manifest =
            fs::read(source.darkirc_dir().join(MIGRATION_FILE)).expect("read migration manifest");
        let manifest_json: serde_json::Value =
            serde_json::from_slice(&manifest).expect("parse migration manifest");
        assert_eq!(manifest_json["schema"], MIGRATION_SCHEMA);
        assert_eq!(manifest_json["scope_id"], SCOPE);
        assert_eq!(
            manifest_json["generator_profile"],
            MIGRATION_GENERATOR_PROFILE
        );
        assert!(
            manifest_json["contacts_toml"]
                .as_str()
                .is_some_and(|contacts| {
                    contacts.contains(&format!("my_dm_chacha_secret = \"{private}\""))
                        && !contacts.contains("tcp://127.0.0.1:21001")
                })
        );
        assert!(
            manifest_json["contacts_hash"]
                .as_str()
                .is_some_and(|hash| hash.starts_with("sha256:"))
        );
        assert!(
            manifest_json["ledger_hash"]
                .as_str()
                .is_some_and(|hash| hash.starts_with("sha256:"))
        );
        assert_eq!(
            fs::metadata(source.darkirc_dir().join(MIGRATION_FILE))
                .expect("migration manifest metadata")
                .permissions()
                .mode()
                & 0o777,
            0o600
        );

        let (_target_temp, target) = fixture();
        update_baseline(&target, SCOPE, baseline(31001).as_bytes()).expect("fresh target baseline");
        stage_migration(&target, SCOPE, &manifest, &attestation('a'))
            .expect("stage target manifest");
        import_migration(&target, SCOPE, &attestation('a')).expect("import settled contacts");

        let target_config =
            fs::read_to_string(target.darkirc_dir().join(CONFIG_FILE)).expect("read target config");
        assert!(target_config.contains("tcp://127.0.0.1:31001"));
        assert!(target_config.contains("tcp://127.0.0.1:31002"));
        assert!(!target_config.contains("tcp://127.0.0.1:21001"));
        assert!(!target_config.contains("tcp://127.0.0.1:21002"));
        assert_contact_field(
            target_config.as_bytes(),
            "alice",
            "my_dm_chacha_secret",
            &private,
        );
        assert!(target_config.contains(&private));
        assert_eq!(
            read_ledger(&target, SCOPE)
                .expect("target ledger")
                .contacts
                .len(),
            1
        );
        assert!(!target.darkirc_dir().join(MIGRATION_FILE).exists());
    }

    #[test]
    fn migration_attestation_is_bound_and_mismatch_does_not_stage() {
        let (_source_temp, source) = fixture();
        write_config(
            &source,
            &format!(
                "[contact.\"alice\"]\ndm_chacha_public = \"{}\"\nmy_dm_chacha_secret = \"{}\"\n",
                valid_public(36),
                valid_private(37)
            ),
        );
        adopt_contacts(&source, SCOPE).expect("source adoption");
        let source_attestation = attestation('a');
        export_migration(&source, SCOPE, &source_attestation).expect("source export");
        let manifest =
            fs::read(source.darkirc_dir().join(MIGRATION_FILE)).expect("read migration manifest");
        let manifest_json: serde_json::Value =
            serde_json::from_slice(&manifest).expect("parse migration manifest");
        assert_eq!(
            manifest_json["binary_sha256"],
            source_attestation.binary_sha256()
        );
        assert_eq!(manifest_json["key_format"], MIGRATION_KEY_FORMAT);
        assert_eq!(manifest_json["source_revision"], MIGRATION_SOURCE_REVISION);

        let (_target_temp, target) = fixture();
        update_baseline(&target, SCOPE, baseline(31001).as_bytes()).expect("target baseline");
        let target_attestation = attestation('b');
        let error = stage_migration(&target, SCOPE, &manifest, &target_attestation)
            .expect_err("different binary digest must fail before staging");

        assert!(matches!(error, KeyManagerError::InvalidCompatibility));
        assert!(!target.darkirc_dir().join(MIGRATION_FILE).exists());
    }

    #[test]
    fn migration_merges_nonconflicting_target_contacts_and_ledger() {
        let (_source_temp, source) = fixture();
        let alice_private = valid_private(29);
        write_config(
            &source,
            &format!(
                "irc_listen = \"tcp://127.0.0.1:21001\"\n\n[contact.\"alice\"]\ndm_chacha_public = \"{}\"\nmy_dm_chacha_secret = \"{alice_private}\"\n",
                valid_public(5)
            ),
        );
        adopt_contacts(&source, SCOPE).expect("source adoption");
        export_migration(&source, SCOPE, &attestation('a')).expect("source export");
        let manifest =
            fs::read(source.darkirc_dir().join(MIGRATION_FILE)).expect("read migration manifest");

        let (_target_temp, target) = fixture();
        let bob_private = valid_private(30);
        write_config(
            &target,
            &format!(
                "irc_listen = \"tcp://127.0.0.1:31001\"\n\n[contact.\"bob\"]\ndm_chacha_public = \"{}\"\nmy_dm_chacha_secret = \"{bob_private}\"\n",
                valid_public(6)
            ),
        );
        adopt_contacts(&target, SCOPE).expect("target adoption");
        stage_migration(&target, SCOPE, &manifest, &attestation('a'))
            .expect("stage target manifest");
        import_migration(&target, SCOPE, &attestation('a')).expect("merge settled contacts");

        let target_config =
            fs::read_to_string(target.darkirc_dir().join(CONFIG_FILE)).expect("read target config");
        assert_contact_field(
            target_config.as_bytes(),
            "alice",
            "my_dm_chacha_secret",
            &alice_private,
        );
        assert_contact_field(
            target_config.as_bytes(),
            "bob",
            "my_dm_chacha_secret",
            &bob_private,
        );
        let ledger = read_ledger(&target, SCOPE).expect("merged target ledger");
        assert!(ledger.contacts.contains_key("alice"));
        assert!(ledger.contacts.contains_key("bob"));
    }

    #[test]
    fn migration_rejects_unsettled_transaction_state() {
        let (_temp, paths) = fixture();
        update_baseline(&paths, SCOPE, baseline(21001).as_bytes()).expect("baseline");
        fs::write(
            paths.darkirc_dir().join(CANDIDATES_DIR).join("orphan.toml"),
            "private",
        )
        .expect("write orphan candidate");
        fs::set_permissions(
            paths.darkirc_dir().join(CANDIDATES_DIR).join("orphan.toml"),
            fs::Permissions::from_mode(0o600),
        )
        .expect("secure orphan candidate");

        let error = export_migration(&paths, SCOPE, &attestation('a'))
            .expect_err("unsettled state must block");
        assert!(matches!(error, KeyManagerError::RecoveryRequired));
        assert!(!paths.darkirc_dir().join(MIGRATION_FILE).exists());
    }

    #[test]
    fn staged_manifest_blocks_readers_and_new_writes_until_import() {
        let (_temp, paths) = fixture();
        update_baseline(&paths, SCOPE, baseline(21001).as_bytes()).expect("baseline");
        let manifest = manifest_with_contacts(1);
        stage_migration(&paths, SCOPE, &manifest, &attestation('a')).expect("stage manifest");

        let inspect_error = inspect_contacts(&paths, Some(SCOPE))
            .expect_err("read-only inspection must not hide staged migration state");
        assert!(matches!(inspect_error, KeyManagerError::RecoveryRequired));

        let update_error =
            update_baseline(&paths, SCOPE, baseline(22001).as_bytes()).expect_err("block write");
        assert!(matches!(update_error, KeyManagerError::RecoveryRequired));
        assert!(paths.darkirc_dir().join(STAGED_MIGRATION_FILE).exists());
    }

    #[test]
    fn migration_preflight_preserves_valid_orphan_candidate() {
        let (_temp, paths) = fixture();
        update_baseline(&paths, SCOPE, baseline(21001).as_bytes()).expect("baseline");
        let candidate = paths
            .darkirc_dir()
            .join(CANDIDATES_DIR)
            .join("0123456789abcdef0123456789abcdef.toml");
        fs::write(&candidate, b"orphan candidate").expect("write orphan candidate");
        fs::set_permissions(&candidate, fs::Permissions::from_mode(0o600))
            .expect("secure orphan candidate");

        let error = export_migration(&paths, SCOPE, &attestation('a'))
            .expect_err("valid orphan candidate must block migration");

        assert!(matches!(error, KeyManagerError::RecoveryRequired));
        assert!(candidate.exists(), "preflight must not discard candidate");
        assert!(!paths.darkirc_dir().join(MIGRATION_FILE).exists());
    }

    #[test]
    fn migration_rejects_pending_journal_and_rollback_state() {
        for (directory, file_name) in [
            (TRANSACTIONS_DIR, "unfinished.json"),
            (PENDING_DIR, "offer.json"),
            (ROLLBACK_DIR, "old-config.toml"),
        ] {
            let (_temp, paths) = fixture();
            update_baseline(&paths, SCOPE, baseline(21001).as_bytes()).expect("baseline");
            let state_dir = paths.darkirc_dir().join(directory);
            if !state_dir.exists() {
                fs::create_dir(&state_dir).expect("create excluded state directory");
                fs::set_permissions(&state_dir, fs::Permissions::from_mode(0o700))
                    .expect("secure excluded state directory");
            }
            let state_file = state_dir.join(file_name);
            fs::write(&state_file, "secret state").expect("write excluded state");
            fs::set_permissions(&state_file, fs::Permissions::from_mode(0o600))
                .expect("secure excluded state");

            let error = export_migration(&paths, SCOPE, &attestation('a'))
                .expect_err("unsettled state must block");
            assert!(matches!(error, KeyManagerError::RecoveryRequired));
            assert!(!paths.darkirc_dir().join(MIGRATION_FILE).exists());
        }
    }

    #[test]
    fn staging_invalid_or_tampered_manifest_does_not_write_state() {
        let (_target_temp, target) = fixture();
        update_baseline(&target, SCOPE, baseline(31001).as_bytes()).expect("target baseline");

        let invalid = stage_migration(&target, SCOPE, b"not-json", &attestation('a'))
            .expect_err("invalid manifest");
        assert!(matches!(invalid, KeyManagerError::InvalidLedger));
        assert!(!target.darkirc_dir().join(MIGRATION_FILE).exists());
        assert!(!target.darkirc_dir().join(STAGED_MIGRATION_FILE).exists());

        let (_source_temp, source) = fixture();
        update_baseline(&source, SCOPE, baseline(21001).as_bytes()).expect("source baseline");
        export_migration(&source, SCOPE, &attestation('a')).expect("source export");
        let mut manifest: serde_json::Value = serde_json::from_slice(
            &fs::read(source.darkirc_dir().join(MIGRATION_FILE)).expect("read source manifest"),
        )
        .expect("parse source manifest");
        manifest["contacts_toml"] = serde_json::Value::String(
            "[contact.\"mallory\"]\ndm_chacha_public = \"bad\"\nmy_dm_chacha_secret = \"stolen\"\n"
                .to_owned(),
        );
        let tampered = serde_json::to_vec(&manifest).expect("encode tampered manifest");

        let error = stage_migration(&target, SCOPE, &tampered, &attestation('a'))
            .expect_err("checksum mismatch");
        assert!(matches!(error, KeyManagerError::InvalidLedger));
        assert!(!target.darkirc_dir().join(MIGRATION_FILE).exists());
        assert!(!target.darkirc_dir().join(STAGED_MIGRATION_FILE).exists());
    }

    #[test]
    fn staging_recovers_orphaned_manifest_candidate_before_retry() {
        let (_source_temp, source) = fixture();
        write_config(
            &source,
            &format!(
                "[contact.\"alice\"]\ndm_chacha_public = \"{}\"\nmy_dm_chacha_secret = \"{}\"\n",
                valid_public(13),
                valid_private(31)
            ),
        );
        adopt_contacts(&source, SCOPE).expect("source adoption");
        export_migration(&source, SCOPE, &attestation('a')).expect("source export");
        let manifest =
            fs::read(source.darkirc_dir().join(MIGRATION_FILE)).expect("read source manifest");

        let (_target_temp, target) = fixture();
        update_baseline(&target, SCOPE, baseline(31001).as_bytes()).expect("target baseline");
        let candidate = target.darkirc_dir().join(STAGED_MIGRATION_FILE_NEXT);
        fs::write(&candidate, &manifest).expect("write complete manifest candidate");
        fs::set_permissions(&candidate, fs::Permissions::from_mode(0o600))
            .expect("secure interrupted manifest candidate");

        stage_migration(&target, SCOPE, &manifest, &attestation('a'))
            .expect("retry after interrupted staging");

        assert_eq!(
            fs::read(target.darkirc_dir().join(STAGED_MIGRATION_FILE))
                .expect("read staged manifest"),
            manifest
        );
        assert!(!candidate.exists());
    }

    #[test]
    fn staging_preserves_malformed_candidate_without_mutation() {
        let (_target_temp, target) = fixture();
        update_baseline(&target, SCOPE, baseline(31001).as_bytes()).expect("target baseline");
        let candidate = target.darkirc_dir().join(STAGED_MIGRATION_FILE_NEXT);
        fs::write(&candidate, b"partial secret-bearing manifest")
            .expect("write interrupted manifest candidate");
        fs::set_permissions(&candidate, fs::Permissions::from_mode(0o600))
            .expect("secure interrupted manifest candidate");
        let before = fs::read(&candidate).expect("read candidate before retry");

        let error = stage_migration(
            &target,
            SCOPE,
            &manifest_with_contacts(1),
            &attestation('a'),
        )
        .expect_err("malformed staged candidate must block retry");

        assert!(matches!(error, KeyManagerError::InvalidLedger));
        assert_eq!(
            fs::read(&candidate).expect("read candidate after retry"),
            before
        );
        assert!(!target.darkirc_dir().join(STAGED_MIGRATION_FILE).exists());
    }

    #[test]
    fn migration_validation_rejects_unknown_fields_and_oversized_payloads() {
        let (_source_temp, source) = fixture();
        update_baseline(&source, SCOPE, baseline(21001).as_bytes()).expect("source baseline");
        export_migration(&source, SCOPE, &attestation('a')).expect("source export");
        let mut manifest: serde_json::Value = serde_json::from_slice(
            &fs::read(source.darkirc_dir().join(MIGRATION_FILE)).expect("read source manifest"),
        )
        .expect("parse source manifest");
        manifest["unexpected"] = serde_json::Value::Bool(true);
        let unknown_field = serde_json::to_vec(&manifest).expect("encode unknown field");

        let error =
            validate_migration(&unknown_field, &attestation('a')).expect_err("deny unknown field");
        assert!(matches!(error, KeyManagerError::InvalidLedger));

        let oversized = vec![b' '; MAX_MIGRATION_BYTES + 1];
        let error =
            validate_migration(&oversized, &attestation('a')).expect_err("deny oversized manifest");
        assert!(matches!(error, KeyManagerError::InvalidLedger));
    }

    #[test]
    fn migration_validation_rejects_nonzero_legacy_generation() {
        let mut manifest: MigrationManifest = serde_json::from_slice(&manifest_with_contacts(1))
            .expect("parse valid contact manifest");
        manifest
            .ledger
            .contacts
            .values_mut()
            .next()
            .expect("manifest contact")
            .generation = 1;
        let rendered_ledger = ledger_bytes(&manifest.ledger).expect("render mutated ledger");
        manifest.ledger_hash = sha256(&rendered_ledger);
        let bytes = serde_json::to_vec(&manifest).expect("serialize mutated manifest");

        let error = validate_migration(&bytes, &attestation('a'))
            .expect_err("legacy contacts must have generation zero");

        assert!(matches!(error, KeyManagerError::InvalidLedger));

        let (_temp, paths) = fixture();
        let error = stage_migration(&paths, SCOPE, &bytes, &attestation('a'))
            .expect_err("legacy generation must fail before staging");
        assert!(matches!(error, KeyManagerError::InvalidLedger));
        assert!(!paths.darkirc_dir().join(MIGRATION_FILE).exists());
        assert!(!paths.darkirc_dir().join(STAGED_MIGRATION_FILE).exists());
    }

    #[test]
    fn recovery_cleans_orphan_candidate_without_scope_anchor() {
        let (_temp, paths) = fixture();
        let exchange = paths.darkirc_dir().join(KEY_EXCHANGE_DIR);
        let candidates = exchange.join("candidates");
        fs::create_dir_all(&candidates).expect("create candidate directory");
        fs::set_permissions(&exchange, fs::Permissions::from_mode(0o700))
            .expect("secure exchange directory");
        fs::set_permissions(&candidates, fs::Permissions::from_mode(0o700))
            .expect("secure candidate directory");
        let candidate = candidates.join("0123456789abcdef0123456789abcdef.toml");
        fs::write(&candidate, b"orphan candidate").expect("write orphan candidate");
        fs::set_permissions(&candidate, fs::Permissions::from_mode(0o600))
            .expect("secure orphan candidate");

        recover(&paths, SCOPE).expect("tenant-local pre-journal candidate is safe to discard");

        assert!(!candidate.exists());
    }

    #[test]
    fn recovery_rejects_foreign_scope_before_unjournaled_cleanup() {
        let (_temp, paths) = fixture();
        update_baseline(&paths, SCOPE, baseline(21001).as_bytes()).expect("initial update");
        let candidate = paths
            .darkirc_dir()
            .join(CANDIDATES_DIR)
            .join("0123456789abcdef0123456789abcdef.toml");
        fs::write(&candidate, b"uncommitted").expect("write orphan candidate");
        fs::set_permissions(&candidate, fs::Permissions::from_mode(0o600))
            .expect("secure orphan candidate");

        let error = recover(&paths, "ffeeddccbbaa99887766554433221100")
            .expect_err("foreign scope must fail before orphan cleanup");

        assert!(matches!(error, KeyManagerError::ScopeConflict));
        assert!(candidate.exists());
    }

    #[cfg(unix)]
    #[test]
    fn special_permission_bits_are_rejected() {
        let (_temp, paths) = fixture();
        write_config(&paths, "irc_listen = \"tcp://127.0.0.1:21001\"\n");
        fs::set_permissions(paths.darkirc_dir(), fs::Permissions::from_mode(0o4700))
            .expect("setuid state directory");

        let error = inspect_contacts(&paths, None)
            .expect_err("setuid bit on state directory must fail closed");

        assert!(matches!(error, KeyManagerError::UnsafePath));

        let (_temp, paths) = fixture();
        write_config(&paths, "irc_listen = \"tcp://127.0.0.1:21001\"\n");
        fs::set_permissions(
            paths.darkirc_dir().join(CONFIG_FILE),
            fs::Permissions::from_mode(0o4600),
        )
        .expect("setgid config file");

        let error =
            inspect_contacts(&paths, None).expect_err("setgid bit on config file must fail closed");

        assert!(matches!(error, KeyManagerError::UnsafePath));

        let (_temp, paths) = fixture();
        update_baseline(&paths, SCOPE, baseline(21001).as_bytes()).expect("baseline");
        fs::set_permissions(
            paths.darkirc_dir().join(KEY_EXCHANGE_DIR),
            fs::Permissions::from_mode(0o4700),
        )
        .expect("setuid exchange directory");

        let error = inspect_contacts(&paths, None)
            .expect_err("setuid bit on exchange directory must fail closed");

        assert!(matches!(error, KeyManagerError::UnsafePath));
    }

    #[test]
    fn staging_rejects_manifest_over_contact_limit_before_mutation() {
        const EXPECTED_MAX_MIGRATION_CONTACTS: usize = 1024;
        let (_temp, paths) = fixture();
        let manifest = manifest_with_contacts(EXPECTED_MAX_MIGRATION_CONTACTS + 1);

        let error = stage_migration(&paths, SCOPE, &manifest, &attestation('a'))
            .expect_err("manifest contact limit must fail before staging");

        assert!(matches!(error, KeyManagerError::InvalidLedger));
        assert!(
            !paths.darkirc_dir().join(KEY_EXCHANGE_DIR).exists(),
            "rejected manifest must not create migration state"
        );
    }

    #[test]
    fn validation_accepts_manifest_at_contact_limit() {
        const EXPECTED_MAX_MIGRATION_CONTACTS: usize = 1024;
        let manifest = manifest_with_contacts(EXPECTED_MAX_MIGRATION_CONTACTS);

        validate_migration(&manifest, &attestation('a')).expect("maximum contact count is valid");
    }

    #[test]
    fn export_rejects_ledger_contact_mismatch_without_writing_manifest() {
        let (_temp, paths) = fixture();
        write_config(
            &paths,
            &format!(
                "[contact.\"alice\"]\ndm_chacha_public = \"{}\"\nmy_dm_chacha_secret = \"{}\"\n",
                valid_public(8),
                valid_private(32)
            ),
        );
        adopt_contacts(&paths, SCOPE).expect("adopt contact");
        let ledger_path = paths.darkirc_dir().join(LEDGER_FILE);
        let mut ledger = read_ledger(&paths, SCOPE).expect("read adopted ledger");
        ledger
            .contacts
            .get_mut("alice")
            .expect("alice ledger entry")
            .peer_fingerprint = sha256(&[9_u8; 32]);
        fs::write(
            &ledger_path,
            ledger_bytes(&ledger).expect("encode mismatched ledger"),
        )
        .expect("write mismatched ledger");

        let error = export_migration(&paths, SCOPE, &attestation('a'))
            .expect_err("reject fingerprint mismatch");
        assert!(matches!(error, KeyManagerError::ContactConflict));
        assert!(!paths.darkirc_dir().join(MIGRATION_FILE).exists());
    }

    #[test]
    fn export_rejects_missing_or_unsettled_ledger_contact() {
        for ledger_mutation in ["missing", "installing"] {
            let (_temp, paths) = fixture();
            write_config(
                &paths,
                &format!(
                    "[contact.\"alice\"]\ndm_chacha_public = \"{}\"\nmy_dm_chacha_secret = \"{}\"\n",
                    valid_public(9),
                    valid_private(33)
                ),
            );
            adopt_contacts(&paths, SCOPE).expect("adopt contact");
            let ledger_path = paths.darkirc_dir().join(LEDGER_FILE);
            let mut ledger = read_ledger(&paths, SCOPE).expect("read adopted ledger");
            if ledger_mutation == "missing" {
                ledger.contacts.remove("alice");
            } else {
                ledger
                    .contacts
                    .get_mut("alice")
                    .expect("alice ledger entry")
                    .state = "installing".to_owned();
            }
            fs::write(
                &ledger_path,
                ledger_bytes(&ledger).expect("encode invalid ledger"),
            )
            .expect("write invalid ledger");

            let error = export_migration(&paths, SCOPE, &attestation('a'))
                .expect_err("reject ledger mismatch");
            assert!(matches!(
                error,
                KeyManagerError::ContactConflict | KeyManagerError::InvalidLedger
            ));
            assert!(!paths.darkirc_dir().join(MIGRATION_FILE).exists());
        }
    }

    #[test]
    fn import_rejects_cross_contact_private_reuse_without_mutation() {
        let (_source_temp, source) = fixture();
        let reused_private = valid_private(34);
        write_config(
            &source,
            &format!(
                "[contact.\"alice\"]\ndm_chacha_public = \"{}\"\nmy_dm_chacha_secret = \"{reused_private}\"\n",
                valid_public(10)
            ),
        );
        adopt_contacts(&source, SCOPE).expect("source adoption");
        export_migration(&source, SCOPE, &attestation('a')).expect("source export");
        let manifest =
            fs::read(source.darkirc_dir().join(MIGRATION_FILE)).expect("read migration manifest");

        let (_target_temp, target) = fixture();
        write_config(
            &target,
            &format!(
                "[contact.\"bob\"]\ndm_chacha_public = \"{}\"\nmy_dm_chacha_secret = \"{reused_private}\"\n",
                valid_public(11)
            ),
        );
        adopt_contacts(&target, SCOPE).expect("target adoption");
        stage_migration(&target, SCOPE, &manifest, &attestation('a')).expect("stage manifest");
        let config_before =
            fs::read(target.darkirc_dir().join(CONFIG_FILE)).expect("config before");
        let ledger_before =
            fs::read(target.darkirc_dir().join(LEDGER_FILE)).expect("ledger before");

        let error = import_migration(&target, SCOPE, &attestation('a'))
            .expect_err("reject reused private key");
        assert!(matches!(error, KeyManagerError::ContactConflict));
        assert_eq!(
            fs::read(target.darkirc_dir().join(CONFIG_FILE)).expect("config after"),
            config_before
        );
        assert_eq!(
            fs::read(target.darkirc_dir().join(LEDGER_FILE)).expect("ledger after"),
            ledger_before
        );
        assert!(target.darkirc_dir().join(STAGED_MIGRATION_FILE).exists());
    }

    #[test]
    fn migration_validation_returns_only_public_scope_metadata() {
        let (_source_temp, source) = fixture();
        let private = valid_private(35);
        write_config(
            &source,
            &format!(
                "irc_listen = \"tcp://127.0.0.1:21001\"\n\n[contact.\"alice\"]\ndm_chacha_public = \"{}\"\nmy_dm_chacha_secret = \"{private}\"\n",
                valid_public(7)
            ),
        );
        adopt_contacts(&source, SCOPE).expect("source adoption");
        export_migration(&source, SCOPE, &attestation('a')).expect("source export");
        let manifest =
            fs::read(source.darkirc_dir().join(MIGRATION_FILE)).expect("read source manifest");

        let validation =
            validate_migration(&manifest, &attestation('a')).expect("validate manifest in memory");
        let public_json = serde_json::to_string(&validation).expect("serialize validation result");

        assert_eq!(validation.scope_id, SCOPE);
        assert_eq!(public_json, format!(r#"{{"scope_id":"{SCOPE}"}}"#));
        assert!(!public_json.contains("contacts_toml"));
        assert!(!public_json.contains(&private));
    }

    #[test]
    fn migration_scope_conflict_does_not_mutate_target() {
        let (_source_temp, source) = fixture();
        update_baseline(&source, SCOPE, baseline(21001).as_bytes()).expect("source baseline");
        export_migration(&source, SCOPE, &attestation('a')).expect("source export");
        let manifest =
            fs::read(source.darkirc_dir().join(MIGRATION_FILE)).expect("read source manifest");

        let (_target_temp, target) = fixture();
        let other_scope = "ffeeddccbbaa99887766554433221100";
        update_baseline(&target, other_scope, baseline(31001).as_bytes()).expect("target baseline");
        let before = fs::read(target.darkirc_dir().join(CONFIG_FILE)).expect("target before");
        let ledger_before =
            fs::read(target.darkirc_dir().join(LEDGER_FILE)).expect("target ledger before");

        let error = stage_migration(&target, other_scope, &manifest, &attestation('a'))
            .expect_err("scope conflict must fail before staging");
        assert!(matches!(error, KeyManagerError::ScopeConflict));
        assert_eq!(
            fs::read(target.darkirc_dir().join(CONFIG_FILE)).expect("target after"),
            before
        );
        assert_eq!(
            fs::read(target.darkirc_dir().join(LEDGER_FILE)).expect("target ledger after"),
            ledger_before
        );
        assert!(!target.darkirc_dir().join(MIGRATION_FILE).exists());
        assert!(!target.darkirc_dir().join(STAGED_MIGRATION_FILE).exists());
    }

    const EXCHANGE_NOW: i64 = 10_000;

    fn exchange_attestation() -> CompatibilityAttestation {
        attestation('a')
    }

    fn exchange_request<'a>(
        attestation: &'a CompatibilityAttestation,
        contact_name: &'a str,
        offer_id: &'a str,
        contact_id: &'a str,
        public: &'a str,
        private: &'a str,
    ) -> PrepareExchange<'a> {
        PrepareExchange {
            contact_name,
            offer_id,
            contact_id,
            local_public: public,
            local_private: private,
            intended_peer_contact_id: None,
            intended_peer_fingerprint: None,
            label: None,
            previous_fingerprint: None,
            generation: 1,
            created_at: EXCHANGE_NOW,
            expires_at: EXCHANGE_NOW + DEFAULT_OFFER_TTL_SECONDS,
            now: EXCHANGE_NOW,
            attestation,
        }
    }

    #[test]
    fn stage_a_artifact_is_typed_canonical_attested_and_secret_free() {
        let (_temp, paths) = fixture();
        let attestation = exchange_attestation();
        let public = valid_public(7);
        let private = valid_private(8);
        let request = exchange_request(
            &attestation,
            "bob",
            "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
            "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
            &public,
            &private,
        );

        let first = prepare_exchange(&paths, SCOPE, &request).expect("prepare");
        let replay = prepare_exchange(&paths, SCOPE, &request).expect("idempotent prepare");
        assert_eq!(first, replay);
        assert!(!first.public_artifact.contains(&private));
        assert_eq!(
            serde_json::to_vec(
                &serde_json::from_str::<PreparedExchange>(&first.public_artifact)
                    .expect("typed artifact"),
            )
            .expect("canonical artifact"),
            first.public_artifact.as_bytes()
        );
        let validated = validate_public_exchange_at(
            first.public_artifact.as_bytes(),
            ExchangeRole::InitiatorOffer,
            &attestation,
            EXCHANGE_NOW,
        )
        .expect("self validate");
        assert_eq!(validated.public_key, public);
        assert_eq!(
            validated.public_fingerprint.as_str(),
            first.public_fingerprint
        );
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&first.public_artifact).expect("json")["binary_sha256"],
            attestation.binary_sha256()
        );
    }

    #[test]
    fn stage_a_prepare_cli_style_retry_reuses_pending_exchange() {
        let (_temp, paths) = fixture();
        let attestation = exchange_attestation();
        let first_public = valid_public(7);
        let first_private = valid_private(8);
        let first_request = exchange_request(
            &attestation,
            "bob",
            "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
            "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
            &first_public,
            &first_private,
        );
        let first = prepare_exchange(&paths, SCOPE, &first_request).expect("first prepare");

        let retry_public = valid_public(9);
        let retry_private = valid_private(10);
        let mut retry_request = exchange_request(
            &attestation,
            "bob",
            "cccccccccccccccccccccccccccccccc",
            "dddddddddddddddddddddddddddddddd",
            &retry_public,
            &retry_private,
        );
        retry_request.created_at += 1;
        retry_request.now += 1;
        let retry = prepare_exchange(&paths, SCOPE, &retry_request).expect("semantic replay");

        assert_eq!(retry, first);
        let workspace = Workspace::open(paths).expect("workspace");
        assert_eq!(
            pending_inventory(&workspace, SCOPE)
                .expect("inventory")
                .entries
                .len(),
            1
        );
    }

    #[test]
    fn concurrent_semantic_prepare_retries_invoke_generator_once() {
        let (_temp, paths) = fixture();
        let barrier = Arc::new(Barrier::new(3));
        let invocations = Arc::new(AtomicUsize::new(0));
        let mut threads = Vec::new();
        for index in 0..2_u8 {
            let paths = paths.clone();
            let barrier = Arc::clone(&barrier);
            let invocations = Arc::clone(&invocations);
            threads.push(std::thread::spawn(move || {
                let attestation = exchange_attestation();
                let operation = PrepareExchangeOperation {
                    contact_name: "bob",
                    intended_peer_contact_id: None,
                    intended_peer_fingerprint: None,
                    label: None,
                    previous_fingerprint: None,
                    generation: INITIAL_EXCHANGE_GENERATION,
                    created_at: EXCHANGE_NOW,
                    expires_at: EXCHANGE_NOW + DEFAULT_OFFER_TTL_SECONDS,
                    now: EXCHANGE_NOW,
                    attestation: &attestation,
                };
                barrier.wait();
                prepare_exchange_with_generator(&paths, SCOPE, &operation, || {
                    invocations.fetch_add(1, Ordering::SeqCst);
                    std::thread::sleep(Duration::from_millis(100));
                    Ok(GeneratedExchangeMaterial {
                        offer_id: format!("{:032x}", u128::from(index) + 1),
                        contact_id: format!("{:032x}", u128::from(index) + 3),
                        local_public: valid_public(60 + index),
                        local_private: SecretString::from(valid_private(70 + index)),
                    })
                })
                .expect("concurrent semantic prepare")
            }));
        }
        barrier.wait();
        let first = threads.remove(0).join().expect("first prepare thread");
        let second = threads.remove(0).join().expect("second prepare thread");

        assert_eq!(first, second);
        assert_eq!(invocations.load(Ordering::SeqCst), 1);
        assert!(!first.public_artifact.contains(&valid_private(70)));
        assert!(!first.public_artifact.contains(&valid_private(71)));
        let workspace = Workspace::open(paths).expect("workspace");
        assert_eq!(
            pending_inventory(&workspace, SCOPE)
                .expect("pending inventory")
                .entries
                .len(),
            1
        );
    }

    #[test]
    fn concurrent_semantic_respond_retries_invoke_generator_once() {
        let (_initiator_temp, initiator) = fixture();
        let (_responder_temp, responder) = fixture();
        let attestation = exchange_attestation();
        let initiator_public = valid_public(80);
        let initiator_private = valid_private(81);
        let prepare = exchange_request(
            &attestation,
            "bob",
            "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
            "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
            &initiator_public,
            &initiator_private,
        );
        let offer = prepare_exchange(&initiator, SCOPE, &prepare).expect("prepare offer");
        let initiator_fingerprint =
            PublicFingerprint::from_encoded_public_key(&initiator_public).expect("fingerprint");
        let barrier = Arc::new(Barrier::new(3));
        let invocations = Arc::new(AtomicUsize::new(0));
        let mut threads = Vec::new();
        for index in 0..2_u8 {
            let responder = responder.clone();
            let offer = offer.public_artifact.clone();
            let initiator_fingerprint = initiator_fingerprint.clone();
            let barrier = Arc::clone(&barrier);
            let invocations = Arc::clone(&invocations);
            threads.push(std::thread::spawn(move || {
                let attestation = exchange_attestation();
                let operation = RespondExchangeOperation {
                    contact_name: "alice",
                    expected_initiator_fingerprint: &initiator_fingerprint,
                    label: None,
                    created_at: EXCHANGE_NOW + 1,
                    expires_at: EXCHANGE_NOW + DEFAULT_OFFER_TTL_SECONDS,
                    now: EXCHANGE_NOW + 1,
                    attestation: &attestation,
                };
                barrier.wait();
                respond_exchange_with_generator(
                    &responder,
                    SCOPE,
                    offer.as_bytes(),
                    &operation,
                    || {
                        invocations.fetch_add(1, Ordering::SeqCst);
                        std::thread::sleep(Duration::from_millis(100));
                        Ok(GeneratedExchangeMaterial {
                            offer_id: format!("{:032x}", u128::from(index) + 3),
                            contact_id: format!("{:032x}", u128::from(index) + 5),
                            local_public: valid_public(82 + index),
                            local_private: SecretString::from(valid_private(84 + index)),
                        })
                    },
                )
                .expect("concurrent semantic respond")
            }));
        }
        barrier.wait();
        let first = threads.remove(0).join().expect("first respond thread");
        let second = threads.remove(0).join().expect("second respond thread");

        assert_eq!(first, second);
        assert_eq!(invocations.load(Ordering::SeqCst), 1);
        assert!(!first.public_artifact.contains(&valid_private(84)));
        assert!(!first.public_artifact.contains(&valid_private(85)));
        let workspace = Workspace::open(responder).expect("workspace");
        assert_eq!(
            pending_inventory(&workspace, SCOPE)
                .expect("pending inventory")
                .entries
                .len(),
            1
        );
    }

    #[test]
    fn contact_toml_serialization_quotes_hostile_names() {
        let public = valid_public(11);
        let private = valid_private(12);
        for name in ["victim\"] #", "a.b", "[table]", "single'quote"] {
            let rendered =
                contact_toml_for_new_contact(name, &public, &private).expect("serialize contact");
            let document = parse_document(&rendered).expect("parse rendered contact");
            let contacts = document.table["contact"].as_table().expect("contact table");
            assert_eq!(contacts.len(), 1);
            assert!(contacts.contains_key(name));
        }
    }

    #[test]
    fn malformed_active_config_blocks_prepare_without_pending_mutation() {
        let (_temp, paths) = fixture();
        write_config(&paths, "contact = [invalid");
        let attestation = exchange_attestation();
        let public = valid_public(13);
        let private = valid_private(14);
        let request = exchange_request(
            &attestation,
            "bob",
            "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
            "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
            &public,
            &private,
        );

        assert!(matches!(
            prepare_exchange(&paths, SCOPE, &request),
            Err(KeyManagerError::InvalidToml)
        ));
        let pending = paths.darkirc_dir().join(PENDING_DIR);
        assert_eq!(fs::read_dir(pending).expect("pending directory").count(), 0);
    }

    #[test]
    fn local_private_key_reuse_is_rejected_across_pending_exchanges() {
        let (_temp, paths) = fixture();
        let attestation = exchange_attestation();
        let first_public = valid_public(15);
        let private = valid_private(16);
        let first = exchange_request(
            &attestation,
            "alice",
            "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
            "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
            &first_public,
            &private,
        );
        prepare_exchange(&paths, SCOPE, &first).expect("first prepare");

        let second_public = valid_public(17);
        let second = exchange_request(
            &attestation,
            "bob",
            "cccccccccccccccccccccccccccccccc",
            "dddddddddddddddddddddddddddddddd",
            &second_public,
            &private,
        );
        assert!(matches!(
            prepare_exchange(&paths, SCOPE, &second),
            Err(KeyManagerError::ContactConflict)
        ));
    }

    #[test]
    fn expired_pending_exchange_is_tombstoned_before_new_prepare() {
        let (_temp, paths) = fixture();
        let attestation = exchange_attestation();
        let first_public = valid_public(18);
        let first_private = valid_private(19);
        let mut first = exchange_request(
            &attestation,
            "alice",
            "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
            "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
            &first_public,
            &first_private,
        );
        first.expires_at = EXCHANGE_NOW + 1;
        prepare_exchange(&paths, SCOPE, &first).expect("first prepare");

        let second_public = valid_public(20);
        let second_private = valid_private(21);
        let mut second = exchange_request(
            &attestation,
            "bob",
            "cccccccccccccccccccccccccccccccc",
            "dddddddddddddddddddddddddddddddd",
            &second_public,
            &second_private,
        );
        second.created_at = EXCHANGE_NOW + 1;
        second.expires_at = second.created_at + DEFAULT_OFFER_TTL_SECONDS;
        second.now = second.created_at;
        prepare_exchange(&paths, SCOPE, &second).expect("prepare after cleanup");

        assert!(
            !paths
                .darkirc_dir()
                .join(PENDING_DIR)
                .join("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa.json")
                .exists()
        );
        let ledger = read_ledger(&paths, SCOPE).expect("ledger");
        assert_eq!(
            ledger.consumed_exchange_ids["aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"].state,
            "Expired"
        );
    }

    #[test]
    fn stage_a_artifact_rejects_unknown_fields_expiry_and_attestation_mismatch() {
        let (_temp, paths) = fixture();
        let measured_attestation = exchange_attestation();
        let public = valid_public(7);
        let private = valid_private(8);
        let request = exchange_request(
            &measured_attestation,
            "bob",
            "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
            "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
            &public,
            &private,
        );
        let result = prepare_exchange(&paths, SCOPE, &request).expect("prepare");
        let mut unknown: serde_json::Value =
            serde_json::from_str(&result.public_artifact).expect("json");
        unknown["unexpected"] = serde_json::json!(true);
        assert!(matches!(
            validate_public_exchange_at(
                &serde_json::to_vec(&unknown).expect("json"),
                ExchangeRole::InitiatorOffer,
                &measured_attestation,
                EXCHANGE_NOW,
            ),
            Err(KeyManagerError::InvalidExchangeArtifact)
        ));
        assert!(
            validate_public_exchange_at(
                result.public_artifact.as_bytes(),
                ExchangeRole::InitiatorOffer,
                &measured_attestation,
                EXCHANGE_NOW + DEFAULT_OFFER_TTL_SECONDS + MAX_CLOCK_SKEW_SECONDS + 1,
            )
            .is_err()
        );
        assert!(matches!(
            validate_public_exchange_at(
                result.public_artifact.as_bytes(),
                ExchangeRole::InitiatorOffer,
                &attestation('b'),
                EXCHANGE_NOW,
            ),
            Err(KeyManagerError::InvalidCompatibility)
        ));
    }

    struct PairFixture {
        _initiator_temp: TempDir,
        initiator: TenantPaths,
        _responder_temp: TempDir,
        responder: TenantPaths,
        attestation: CompatibilityAttestation,
        initiator_public: String,
        initiator_private: String,
        responder_public: String,
        responder_private: String,
        offer: PreparedResult,
        response: PreparedResult,
    }

    fn prepared_pair() -> PairFixture {
        let (initiator_temp, initiator) = fixture();
        let (responder_temp, responder) = fixture();
        let attestation = exchange_attestation();
        let initiator_public = valid_public(21);
        let initiator_private = valid_private(22);
        let responder_public = valid_public(23);
        let responder_private = valid_private(24);
        let responder_fingerprint = public_fingerprint(&responder_public).expect("fingerprint");
        let mut prepare = exchange_request(
            &attestation,
            "bob",
            "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
            "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
            &initiator_public,
            &initiator_private,
        );
        prepare.intended_peer_contact_id = Some("dddddddddddddddddddddddddddddddd");
        prepare.intended_peer_fingerprint = Some(&responder_fingerprint);
        let offer = prepare_exchange(&initiator, SCOPE, &prepare).expect("prepare initiator");
        let initiator_fingerprint =
            PublicFingerprint::from_encoded_public_key(&initiator_public).expect("fingerprint");
        let respond = RespondExchange {
            contact_name: "alice",
            offer_id: "cccccccccccccccccccccccccccccccc",
            contact_id: "dddddddddddddddddddddddddddddddd",
            local_public: &responder_public,
            local_private: &responder_private,
            initiator_offer_id: "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
            expected_initiator_fingerprint: &initiator_fingerprint,
            label: None,
            created_at: EXCHANGE_NOW + 1,
            expires_at: EXCHANGE_NOW + DEFAULT_OFFER_TTL_SECONDS,
            now: EXCHANGE_NOW + 1,
            attestation: &attestation,
        };
        let response = respond_exchange(
            &responder,
            SCOPE,
            offer.public_artifact.as_bytes(),
            &respond,
        )
        .expect("respond");
        let retry_public = valid_public(25);
        let retry_private = valid_private(26);
        let retry_request = RespondExchange {
            contact_name: "alice",
            offer_id: "eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee",
            contact_id: "ffffffffffffffffffffffffffffffff",
            local_public: &retry_public,
            local_private: &retry_private,
            initiator_offer_id: "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
            expected_initiator_fingerprint: &initiator_fingerprint,
            label: None,
            created_at: EXCHANGE_NOW + 2,
            expires_at: EXCHANGE_NOW + DEFAULT_OFFER_TTL_SECONDS,
            now: EXCHANGE_NOW + 2,
            attestation: &attestation,
        };
        let response_replay = respond_exchange(
            &responder,
            SCOPE,
            offer.public_artifact.as_bytes(),
            &retry_request,
        )
        .expect("semantic respond replay");
        assert_eq!(response, response_replay);
        assert!(!response.public_artifact.contains(&responder_private));
        PairFixture {
            _initiator_temp: initiator_temp,
            initiator,
            _responder_temp: responder_temp,
            responder,
            attestation,
            initiator_public,
            initiator_private,
            responder_public,
            responder_private,
            offer,
            response,
        }
    }

    #[test]
    fn responder_rejects_remote_generation_as_local_authority() {
        let (_initiator_temp, initiator) = fixture();
        let (_responder_temp, responder) = fixture();
        let attestation = exchange_attestation();
        let initiator_public = valid_public(27);
        let initiator_private = valid_private(28);
        let prepare = exchange_request(
            &attestation,
            "bob",
            "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
            "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
            &initiator_public,
            &initiator_private,
        );
        let offer = prepare_exchange(&initiator, SCOPE, &prepare).expect("prepare");
        let mut artifact: PreparedExchange =
            serde_json::from_str(&offer.public_artifact).expect("offer artifact");
        artifact.generation = u64::MAX;
        let hostile_offer = canonical_artifact_bytes(&artifact).expect("hostile artifact");
        let responder_public = valid_public(29);
        let responder_private = valid_private(30);
        let initiator_fingerprint =
            PublicFingerprint::from_encoded_public_key(&initiator_public).expect("fingerprint");
        let request = RespondExchange {
            contact_name: "alice",
            offer_id: "cccccccccccccccccccccccccccccccc",
            contact_id: "dddddddddddddddddddddddddddddddd",
            local_public: &responder_public,
            local_private: &responder_private,
            initiator_offer_id: "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
            expected_initiator_fingerprint: &initiator_fingerprint,
            label: None,
            created_at: EXCHANGE_NOW + 1,
            expires_at: EXCHANGE_NOW + DEFAULT_OFFER_TTL_SECONDS,
            now: EXCHANGE_NOW + 1,
            attestation: &attestation,
        };

        assert!(matches!(
            respond_exchange(&responder, SCOPE, &hostile_offer, &request),
            Err(KeyManagerError::InvalidExchangeArtifact)
        ));
        assert_eq!(
            pending_inventory(&Workspace::open(responder).expect("workspace"), SCOPE)
                .expect("inventory")
                .entries
                .len(),
            0
        );
    }

    #[test]
    fn responder_rejects_offer_at_exact_expiry() {
        let (_initiator_temp, initiator) = fixture();
        let (_responder_temp, responder) = fixture();
        let attestation = exchange_attestation();
        let initiator_public = valid_public(31);
        let initiator_private = valid_private(32);
        let prepare = exchange_request(
            &attestation,
            "bob",
            "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
            "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
            &initiator_public,
            &initiator_private,
        );
        let offer = prepare_exchange(&initiator, SCOPE, &prepare).expect("prepare");
        let responder_public = valid_public(33);
        let responder_private = valid_private(34);
        let initiator_fingerprint =
            PublicFingerprint::from_encoded_public_key(&initiator_public).expect("fingerprint");
        let request = RespondExchange {
            contact_name: "alice",
            offer_id: "cccccccccccccccccccccccccccccccc",
            contact_id: "dddddddddddddddddddddddddddddddd",
            local_public: &responder_public,
            local_private: &responder_private,
            initiator_offer_id: "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
            expected_initiator_fingerprint: &initiator_fingerprint,
            label: None,
            created_at: EXCHANGE_NOW + DEFAULT_OFFER_TTL_SECONDS - 1,
            expires_at: EXCHANGE_NOW + DEFAULT_OFFER_TTL_SECONDS,
            now: EXCHANGE_NOW + DEFAULT_OFFER_TTL_SECONDS,
            attestation: &attestation,
        };

        assert!(matches!(
            respond_exchange(
                &responder,
                SCOPE,
                offer.public_artifact.as_bytes(),
                &request,
            ),
            Err(KeyManagerError::InvalidExchangeArtifact)
        ));
    }

    #[test]
    fn stage_a_wrong_response_binding_mutates_nothing() {
        let pair = prepared_pair();
        let mut response: ResponderExchange =
            serde_json::from_str(&pair.response.public_artifact).expect("response");
        response.intended_peer_contact_id = "eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee".to_owned();
        let request = CompleteExchange {
            exchange_id: "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
            contact_name: "bob",
            expected_peer_fingerprint: &PublicFingerprint::from_encoded_public_key(
                &pair.responder_public,
            )
            .expect("fingerprint"),
            defer_apply: true,
            now: EXCHANGE_NOW + 1,
            attestation: &pair.attestation,
        };
        assert!(
            complete_exchange(
                &pair.initiator,
                SCOPE,
                &canonical_artifact_bytes(&response).expect("artifact"),
                &request,
            )
            .is_err()
        );
        let wrong_contact = CompleteExchange {
            contact_name: "mallory",
            ..request
        };
        assert!(matches!(
            complete_exchange(
                &pair.initiator,
                SCOPE,
                pair.response.public_artifact.as_bytes(),
                &wrong_contact,
            ),
            Err(KeyManagerError::ContactConflict)
        ));
        assert!(!pair.initiator.darkirc_dir().join(CONFIG_FILE).exists());
        assert!(!pair.initiator.darkirc_dir().join(LEDGER_FILE).exists());
    }

    #[test]
    fn stage_a_both_roles_complete_with_peer_public_and_local_private() {
        let pair = prepared_pair();
        let responder_fingerprint =
            PublicFingerprint::from_encoded_public_key(&pair.responder_public)
                .expect("fingerprint");
        let initiator_complete = CompleteExchange {
            exchange_id: "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
            contact_name: "bob",
            expected_peer_fingerprint: &responder_fingerprint,
            defer_apply: true,
            now: EXCHANGE_NOW + 1,
            attestation: &pair.attestation,
        };
        let first = complete_exchange(
            &pair.initiator,
            SCOPE,
            pair.response.public_artifact.as_bytes(),
            &initiator_complete,
        )
        .expect("complete initiator");
        let initiator_workspace = Workspace::open(pair.initiator.clone()).expect("workspace");
        let mut confirmed_pending = read_pending_secret(
            &initiator_workspace,
            "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
            SCOPE,
        )
        .expect("pending exchange");
        confirmed_pending.state = ExchangeState::Confirmed.as_str().to_owned();
        replace_pending_secret(&initiator_workspace, &confirmed_pending)
            .expect("simulate crash before final pending-state update");
        recover(&pair.initiator, SCOPE).expect("recover confirmed pending exchange");
        assert_eq!(
            read_pending_secret(
                &initiator_workspace,
                "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
                SCOPE,
            )
            .expect("recovered pending exchange")
            .state,
            ExchangeState::Installed.as_str()
        );
        let mut stale_pending = read_pending_secret(
            &initiator_workspace,
            "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
            SCOPE,
        )
        .expect("pending exchange");
        stale_pending.state = ExchangeState::Prepared.as_str().to_owned();
        stale_pending.peer_public = None;
        stale_pending.peer_fingerprint = None;
        stale_pending.peer_contact_id = None;
        stale_pending.peer_artifact = None;
        stale_pending.transcript = None;
        replace_pending_secret(&initiator_workspace, &stale_pending)
            .expect("simulate crash before pending-state update");
        let committed_ledger = read_ledger(&pair.initiator, SCOPE).expect("committed ledger");
        assert!(
            installed_reservation_matches(&stale_pending, &committed_ledger)
                .expect("validate installed reservation")
        );
        let recovered_status = inspect_exchanges(&pair.initiator, SCOPE)
            .expect("inspect committed exchange with stale pending state");
        assert_eq!(recovered_status[0].state, ExchangeState::Installed.as_str());
        let retry_after_expiry = CompleteExchange {
            now: EXCHANGE_NOW + DEFAULT_OFFER_TTL_SECONDS,
            ..initiator_complete
        };
        let retry = complete_exchange(
            &pair.initiator,
            SCOPE,
            pair.response.public_artifact.as_bytes(),
            &retry_after_expiry,
        )
        .expect("idempotent complete after pending expiry");
        assert_eq!(first, retry);

        let initiator_fingerprint =
            PublicFingerprint::from_encoded_public_key(&pair.initiator_public)
                .expect("fingerprint");
        let responder_complete = CompleteExchange {
            exchange_id: "cccccccccccccccccccccccccccccccc",
            contact_name: "alice",
            expected_peer_fingerprint: &initiator_fingerprint,
            defer_apply: true,
            now: EXCHANGE_NOW + 1,
            attestation: &pair.attestation,
        };
        complete_exchange(
            &pair.responder,
            SCOPE,
            pair.offer.public_artifact.as_bytes(),
            &responder_complete,
        )
        .expect("complete responder");

        let initiator_ledger = read_ledger(&pair.initiator, SCOPE).expect("initiator ledger");
        let responder_ledger = read_ledger(&pair.responder, SCOPE).expect("responder ledger");
        for exchange_id in [
            "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
            "cccccccccccccccccccccccccccccccc",
        ] {
            assert_eq!(
                initiator_ledger.consumed_exchange_ids[exchange_id].state,
                "Installed"
            );
            assert_eq!(
                responder_ledger.consumed_exchange_ids[exchange_id].state,
                "Installed"
            );
        }

        let initiator_config =
            fs::read(pair.initiator.darkirc_dir().join(CONFIG_FILE)).expect("initiator config");
        assert_contact_field(
            &initiator_config,
            "bob",
            "dm_chacha_public",
            &pair.responder_public,
        );
        assert_contact_field(
            &initiator_config,
            "bob",
            "my_dm_chacha_secret",
            &pair.initiator_private,
        );
        let responder_config =
            fs::read(pair.responder.darkirc_dir().join(CONFIG_FILE)).expect("responder config");
        assert_contact_field(
            &responder_config,
            "alice",
            "dm_chacha_public",
            &pair.initiator_public,
        );
        assert_contact_field(
            &responder_config,
            "alice",
            "my_dm_chacha_secret",
            &pair.responder_private,
        );
    }

    #[test]
    fn recovery_finishes_exchange_without_peer_artifact_after_config_commit() {
        let pair = prepared_pair();
        let responder_fingerprint =
            PublicFingerprint::from_encoded_public_key(&pair.responder_public)
                .expect("responder fingerprint");
        let request = CompleteExchange {
            exchange_id: "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
            contact_name: "bob",
            expected_peer_fingerprint: &responder_fingerprint,
            defer_apply: true,
            now: EXCHANGE_NOW + 1,
            attestation: &pair.attestation,
        };

        assert!(matches!(
            complete_exchange_with_crash(
                &pair.initiator,
                SCOPE,
                pair.response.public_artifact.as_bytes(),
                &request,
                Some(CrashPoint::AfterConfig),
            ),
            Err(KeyManagerError::CrashInjected)
        ));
        recover(&pair.initiator, SCOPE).expect("artifact-free recovery");

        let workspace = Workspace::open(pair.initiator.clone()).expect("workspace");
        let pending = read_pending_secret(&workspace, "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa", SCOPE)
            .expect("recovered pending exchange");
        assert_eq!(pending.state, ExchangeState::Installed.as_str());
        assert_eq!(
            pending.peer_artifact.as_deref(),
            Some(pair.response.public_artifact.as_str())
        );
        assert!(
            secure_directory_files(&workspace, TRANSACTIONS_DIR)
                .expect("transaction directory")
                .is_empty()
        );
    }

    fn assert_bytes_exclude_secrets(bytes: &[u8], secrets: &[&str], surface: &str) {
        for secret in secrets {
            assert!(
                !bytes
                    .windows(secret.len())
                    .any(|window| window == secret.as_bytes()),
                "{surface} exposed private key material"
            );
        }
    }

    fn assert_completed_initiator_state(pair: &PairFixture, status: &ExchangeStatus) {
        let workspace = Workspace::open(pair.initiator.clone()).expect("workspace");
        let pending = read_pending_secret(&workspace, "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa", SCOPE)
            .expect("installed pending exchange");
        let responder_fingerprint =
            public_fingerprint(&pair.responder_public).expect("responder fingerprint");
        let initiator_fingerprint =
            public_fingerprint(&pair.initiator_public).expect("initiator fingerprint");
        assert_eq!(status.state, ExchangeState::Installed.as_str());
        assert_eq!(status.offer_id, "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa");
        assert_eq!(status.contact_id, "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb");
        assert_eq!(status.peer_fingerprint, responder_fingerprint);
        assert_eq!(pending.state, ExchangeState::Installed.as_str());
        assert_eq!(
            pending.peer_public.as_deref(),
            Some(pair.responder_public.as_str())
        );
        assert_eq!(
            pending.peer_fingerprint.as_deref(),
            Some(responder_fingerprint.as_str())
        );
        assert_eq!(
            pending.peer_contact_id.as_deref(),
            Some("dddddddddddddddddddddddddddddddd")
        );
        assert_eq!(
            pending.peer_artifact.as_deref(),
            Some(pair.response.public_artifact.as_str())
        );
        let transcript = pending.transcript.as_deref().expect("installed transcript");
        assert!(valid_hash(transcript));

        let config = fs::read(pair.initiator.darkirc_dir().join(CONFIG_FILE)).expect("config");
        assert_contact_field(&config, "bob", "dm_chacha_public", &pair.responder_public);
        assert_contact_field(
            &config,
            "bob",
            "my_dm_chacha_secret",
            &pair.initiator_private,
        );
        let ledger = read_ledger(&pair.initiator, SCOPE).expect("ledger");
        let contact = &ledger.contacts["bob"];
        assert_eq!(contact.state, ExchangeState::Installed.as_str());
        assert_eq!(contact.contact_id, "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb");
        assert_eq!(contact.peer_fingerprint, responder_fingerprint);
        assert_eq!(contact.local_fingerprint, initiator_fingerprint);
        assert_eq!(contact.generation, INITIAL_EXCHANGE_GENERATION);
        for exchange_id in [
            "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
            "cccccccccccccccccccccccccccccccc",
        ] {
            let tombstone = &ledger.consumed_exchange_ids[exchange_id];
            assert_eq!(tombstone.state, ExchangeState::Installed.as_str());
            assert_eq!(tombstone.contact_name, "bob");
            assert_eq!(tombstone.contact_id, "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb");
            assert_eq!(tombstone.peer_fingerprint, responder_fingerprint);
            assert_eq!(tombstone.local_fingerprint, initiator_fingerprint);
            assert_eq!(tombstone.local_offer_id, "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa");
            assert_eq!(tombstone.peer_offer_id, "cccccccccccccccccccccccccccccccc");
            assert_eq!(
                tombstone.peer_contact_id,
                "dddddddddddddddddddddddddddddddd"
            );
            assert_eq!(tombstone.transcript, transcript);
        }
        let secrets = [&pair.initiator_private[..], &pair.responder_private[..]];
        assert_bytes_exclude_secrets(
            &ledger_bytes(&ledger).expect("ledger bytes"),
            &secrets,
            "ledger",
        );
        assert_bytes_exclude_secrets(
            &serde_json::to_vec(status).expect("status JSON"),
            &secrets,
            "status",
        );
        assert!(
            secure_directory_files(&workspace, CANDIDATES_DIR)
                .expect("candidate directory")
                .is_empty()
        );
        assert!(
            secure_directory_files(&workspace, TRANSACTIONS_DIR)
                .expect("transaction directory")
                .is_empty()
        );
    }

    fn exercise_completion_crash_boundary(crash_point: CrashPoint) {
        let pair = prepared_pair();
        let responder_fingerprint =
            PublicFingerprint::from_encoded_public_key(&pair.responder_public)
                .expect("responder fingerprint");
        let request = CompleteExchange {
            exchange_id: "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
            contact_name: "bob",
            expected_peer_fingerprint: &responder_fingerprint,
            defer_apply: true,
            now: EXCHANGE_NOW + 2,
            attestation: &pair.attestation,
        };
        let error = complete_exchange_with_crash(
            &pair.initiator,
            SCOPE,
            pair.response.public_artifact.as_bytes(),
            &request,
            Some(crash_point),
        )
        .expect_err("completion crash boundary");
        assert!(matches!(&error, KeyManagerError::CrashInjected));

        let secrets = [&pair.initiator_private[..], &pair.responder_private[..]];
        assert_bytes_exclude_secrets(pair.offer.public_artifact.as_bytes(), &secrets, "offer");
        assert_bytes_exclude_secrets(
            pair.response.public_artifact.as_bytes(),
            &secrets,
            "response",
        );
        for artifact in [
            pair.offer.public_artifact.as_bytes(),
            pair.response.public_artifact.as_bytes(),
        ] {
            assert!(
                !artifact
                    .windows(b"local_private".len())
                    .any(|window| { window == b"local_private" })
            );
            assert!(
                !artifact
                    .windows(b"my_dm_chacha_secret".len())
                    .any(|window| window == b"my_dm_chacha_secret")
            );
        }
        assert_bytes_exclude_secrets(error.to_string().as_bytes(), &secrets, "error display");
        assert_bytes_exclude_secrets(format!("{error:?}").as_bytes(), &secrets, "error debug");

        let workspace = Workspace::open(pair.initiator.clone()).expect("crashed workspace");
        let (journal_phase, candidate_count, rolls_back, ledger_exists, config_exists) =
            match crash_point {
                CrashPoint::AfterCandidates => (None, 2, true, false, false),
                CrashPoint::AfterJournal => (Some(JournalPhase::Prepared), 2, true, false, false),
                CrashPoint::AfterLedgerRename => {
                    (Some(JournalPhase::Prepared), 1, false, true, false)
                }
                CrashPoint::AfterLedgerCommit => {
                    (Some(JournalPhase::LedgerCommitted), 1, false, true, false)
                }
                CrashPoint::AfterConfigRename => {
                    (Some(JournalPhase::LedgerCommitted), 0, false, true, true)
                }
                CrashPoint::AfterConfig => {
                    (Some(JournalPhase::ConfigCommitted), 0, false, true, true)
                }
                _ => panic!("unsupported completion crash boundary"),
            };
        let candidates = secure_directory_files(&workspace, CANDIDATES_DIR)
            .expect("crashed candidate directory");
        assert_eq!(candidates.len(), candidate_count);
        for name in &candidates {
            if name.ends_with(".ledger.json") {
                let candidate = workspace
                    .read_required(&format!("{CANDIDATES_DIR}/{name}"))
                    .expect("candidate ledger");
                assert_bytes_exclude_secrets(&candidate, &secrets, "candidate ledger");
            }
        }
        assert_eq!(
            pair.initiator.darkirc_dir().join(LEDGER_FILE).exists(),
            ledger_exists
        );
        assert_eq!(
            pair.initiator.darkirc_dir().join(CONFIG_FILE).exists(),
            config_exists
        );
        let transactions = secure_directory_files(&workspace, TRANSACTIONS_DIR)
            .expect("crashed transaction directory");
        if let Some(expected_phase) = journal_phase {
            assert_eq!(transactions.len(), 1);
            let journal_path = format!("{TRANSACTIONS_DIR}/{}", transactions[0]);
            let journal_data = workspace
                .read_required(&journal_path)
                .expect("crash journal");
            assert_bytes_exclude_secrets(&journal_data, &secrets, "journal");
            let journal = parse_journal_file(&journal_data, &journal_path, SCOPE).expect("journal");
            assert_eq!(journal.operation_kind, "exchange-complete");
            assert_eq!(journal.peer_artifact, pair.response.public_artifact);
            assert_eq!(journal.phase().expect("journal phase"), expected_phase);
            assert!(
                !journal_data
                    .windows(b"local_private".len())
                    .any(|window| { window == b"local_private" })
            );
            assert!(
                !journal_data
                    .windows(b"my_dm_chacha_secret".len())
                    .any(|window| window == b"my_dm_chacha_secret")
            );
        } else {
            assert!(transactions.is_empty());
        }
        if let Some(ledger) = workspace
            .read_optional(LEDGER_FILE)
            .expect("crashed ledger")
        {
            assert_bytes_exclude_secrets(&ledger, &secrets, "crash ledger");
        }

        {
            let _lock = workspace.lock().expect("recovery lock");
            recover_locked(&workspace, SCOPE).expect("recover completion crash");
        }
        assert!(
            secure_directory_files(&workspace, CANDIDATES_DIR)
                .expect("recovered candidate directory")
                .is_empty()
        );
        assert!(
            secure_directory_files(&workspace, TRANSACTIONS_DIR)
                .expect("recovered transaction directory")
                .is_empty()
        );
        if rolls_back {
            assert!(!pair.initiator.darkirc_dir().join(CONFIG_FILE).exists());
            assert!(!pair.initiator.darkirc_dir().join(LEDGER_FILE).exists());
            let pending =
                read_pending_secret(&workspace, "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa", SCOPE)
                    .expect("rolled-back pending exchange");
            assert_eq!(pending.state, ExchangeState::Prepared.as_str());
        } else {
            assert!(pair.initiator.darkirc_dir().join(CONFIG_FILE).exists());
            assert!(pair.initiator.darkirc_dir().join(LEDGER_FILE).exists());
            let pending =
                read_pending_secret(&workspace, "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa", SCOPE)
                    .expect("recovered installed pending exchange");
            assert_eq!(pending.state, ExchangeState::Installed.as_str());
        }
        let first = complete_exchange(
            &pair.initiator,
            SCOPE,
            pair.response.public_artifact.as_bytes(),
            &request,
        )
        .expect("retry recovered completion");
        let replay = complete_exchange(
            &pair.initiator,
            SCOPE,
            pair.response.public_artifact.as_bytes(),
            &request,
        )
        .expect("idempotent completion replay");
        assert_eq!(first, replay);
        assert_completed_initiator_state(&pair, &first);
    }

    #[test]
    fn completion_recovers_after_candidates_then_retry_installs_deterministically() {
        exercise_completion_crash_boundary(CrashPoint::AfterCandidates);
    }

    #[test]
    fn completion_recovers_after_journal_then_retry_installs_deterministically() {
        exercise_completion_crash_boundary(CrashPoint::AfterJournal);
    }

    #[test]
    fn completion_recovers_after_ledger_rename_then_retry_is_installed() {
        exercise_completion_crash_boundary(CrashPoint::AfterLedgerRename);
    }

    #[test]
    fn completion_recovers_after_ledger_commit_then_retry_is_installed() {
        exercise_completion_crash_boundary(CrashPoint::AfterLedgerCommit);
    }

    #[test]
    fn completion_recovers_after_config_rename_then_retry_is_installed() {
        exercise_completion_crash_boundary(CrashPoint::AfterConfigRename);
    }

    #[test]
    fn completion_recovers_after_config_phase_then_retry_is_installed() {
        exercise_completion_crash_boundary(CrashPoint::AfterConfig);
    }

    #[test]
    fn stage_a_cancel_is_idempotent_and_tombstones_replay() {
        let (_temp, paths) = fixture();
        let attestation = exchange_attestation();
        let public = valid_public(31);
        let private = valid_private(32);
        let request = exchange_request(
            &attestation,
            "bob",
            "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
            "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
            &public,
            &private,
        );
        prepare_exchange(&paths, SCOPE, &request).expect("prepare");
        let first =
            cancel_exchange_at(&paths, SCOPE, request.offer_id, EXCHANGE_NOW).expect("cancel");
        let retry = cancel_exchange_at(&paths, SCOPE, request.offer_id, EXCHANGE_NOW)
            .expect("cancel retry");
        assert_eq!(first, retry);
        assert!(matches!(
            prepare_exchange(&paths, SCOPE, &request),
            Err(KeyManagerError::OfferConflict)
        ));
        let ledger = read_ledger(&paths, SCOPE).expect("ledger");
        assert!(ledger.consumed_exchange_ids.contains_key(request.offer_id));
        assert_eq!(
            ledger.consumed_exchange_ids[request.offer_id].local_fingerprint,
            public_fingerprint(&public).expect("local fingerprint")
        );
        let reused = exchange_request(
            &attestation,
            "carol",
            "dddddddddddddddddddddddddddddddd",
            "eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee",
            &public,
            &private,
        );
        assert!(matches!(
            prepare_exchange(&paths, SCOPE, &reused),
            Err(KeyManagerError::ContactConflict)
        ));
        let ledger_text =
            fs::read_to_string(paths.darkirc_dir().join(LEDGER_FILE)).expect("ledger text");
        assert!(!ledger_text.contains(request.local_private));
    }

    #[test]
    fn initiator_confirmed_cancel_tombstones_responder_offer() {
        let pair = prepared_pair();
        let workspace = Workspace::open(pair.initiator.clone()).expect("workspace");
        let mut secret = read_pending_secret(&workspace, "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa", SCOPE)
            .expect("initiator pending exchange");
        let local = validate_stored_public_exchange(
            secret.public_artifact.as_bytes(),
            ExchangeRole::InitiatorOffer,
        )
        .expect("local artifact");
        let peer = validate_stored_public_exchange(
            pair.response.public_artifact.as_bytes(),
            ExchangeRole::ResponderResponse,
        )
        .expect("peer artifact");
        secret.peer_public = Some(peer.public_key);
        secret.peer_fingerprint = Some(peer.public_fingerprint.as_str().to_owned());
        secret.peer_contact_id = Some(peer.sender_contact_id);
        secret.peer_artifact = Some(pair.response.public_artifact.clone());
        secret.transcript = Some(
            compute_transcript(&local.canonical, &peer.canonical).expect("exchange transcript"),
        );
        secret.state = ExchangeState::Confirmed.as_str().to_owned();
        replace_pending_secret(&workspace, &secret).expect("store confirmed exchange");

        cancel_exchange_at(
            &pair.initiator,
            SCOPE,
            "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
            EXCHANGE_NOW + 2,
        )
        .expect("cancel confirmed initiator");

        let ledger = read_ledger(&pair.initiator, SCOPE).expect("ledger");
        assert_eq!(
            ledger.consumed_exchange_ids["cccccccccccccccccccccccccccccccc"].state,
            ExchangeState::Cancelled.as_str()
        );
    }

    #[test]
    fn cancel_recovers_after_tombstone_commit_before_pending_removal() {
        let (_temp, paths) = fixture();
        let attestation = exchange_attestation();
        let public = valid_public(41);
        let private = valid_private(42);
        let request = exchange_request(
            &attestation,
            "bob",
            "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
            "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
            &public,
            &private,
        );
        prepare_exchange(&paths, SCOPE, &request).expect("prepare");
        let workspace = Workspace::open(paths.clone()).expect("workspace");
        let secret = read_pending_secret(&workspace, request.offer_id, SCOPE).expect("pending");
        let mut ledger = empty_ledger(SCOPE);
        let tombstone =
            exchange_tombstone(&secret, ExchangeState::Cancelled, "").expect("cancel tombstone");
        insert_exchange_tombstone(&mut ledger, request.offer_id, &tombstone)
            .expect("insert tombstone");
        replace_file(
            &workspace,
            LEDGER_FILE,
            &ledger_bytes(&ledger).expect("ledger bytes"),
        )
        .expect("commit tombstone while retaining pending file");

        let status = cancel_exchange_at(&paths, SCOPE, request.offer_id, request.expires_at)
            .expect("retry cancellation after expiry");

        assert_eq!(status.state, ExchangeState::Cancelled.as_str());
        assert!(
            !paths
                .darkirc_dir()
                .join(PENDING_DIR)
                .join(format!("{}.json", request.offer_id))
                .exists()
        );
    }

    #[test]
    fn ledger_rejects_peer_key_bound_to_multiple_contacts() {
        let peer_fingerprint = public_fingerprint(&valid_public(51)).expect("peer fingerprint");
        let mut ledger = empty_ledger(SCOPE);
        ledger.contacts.insert(
            "alice".to_owned(),
            build_install_ledger_contact(
                &peer_fingerprint,
                "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
                1,
                &public_fingerprint(&valid_public(52)).expect("alice local fingerprint"),
            ),
        );
        ledger.contacts.insert(
            "bob".to_owned(),
            build_install_ledger_contact(
                &peer_fingerprint,
                "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
                1,
                &public_fingerprint(&valid_public(53)).expect("bob local fingerprint"),
            ),
        );

        assert!(matches!(
            validate_ledger(&ledger),
            Err(KeyManagerError::InvalidLedger)
        ));
    }

    // A state reserved for a later stage stays unreadable. `LocallyActivated`
    // and `PeerVerified` are no longer among them — Stages B and C write them —
    // but every remaining Stage D state still must fail closed rather than pass
    // as a merely unexportable ledger.
    #[test]
    fn ledger_rejects_deferred_future_stage_state() {
        let peer_fingerprint = public_fingerprint(&valid_public(54)).expect("peer fingerprint");
        for state in [
            ExchangeState::Expired,
            ExchangeState::Cancelled,
            ExchangeState::Revoked,
        ] {
            let mut ledger = empty_ledger(SCOPE);
            let mut contact = build_install_ledger_contact(
                &peer_fingerprint,
                "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
                1,
                &public_fingerprint(&valid_public(55)).expect("local fingerprint"),
            );
            contact.state = state.as_str().to_owned();
            ledger.contacts.insert("alice".to_owned(), contact);
            assert!(
                matches!(
                    validate_ledger(&ledger),
                    Err(KeyManagerError::InvalidLedger)
                ),
                "{} must stay unreadable until its stage lands",
                state.as_str()
            );
        }
    }

    // WI#1111: one fixture table drives both layers. Every state a Stage B-D
    // transition can write into a ledger contact is pinned here so the Rust
    // validator and the export shell preflight (which reads the same names via
    // test-darkirc-migration-safeguards.sh) cannot drift apart again.
    //
    // The settled half is the production vocabulary, not a copy of it: a test
    // that restates the list can only prove the copy matches itself.
    const SETTLED_LEDGER_STATES: [&str; SETTLED_LEDGER_CONTACT_STATES.len()] =
        SETTLED_LEDGER_CONTACT_STATES;

    fn deferred_stage_contact(index: usize, state: &str) -> LedgerContact {
        let mut contact = build_install_ledger_contact(
            &public_fingerprint(&valid_public(60 + index as u8)).expect("peer fingerprint"),
            "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
            1,
            &public_fingerprint(&valid_public(70 + index as u8)).expect("local fingerprint"),
        );
        contact.state = state.to_owned();
        contact
    }

    // The allowlist itself must stay closed: the shell preflight copies these
    // names out of this arm, so adding a state here without a stage behind it
    // would silently widen what a migration bundle may carry. The expected
    // vocabulary is pinned here as an independent literal on purpose — the
    // fixture alias above is only a convenience, and a test that asserted the
    // const against itself would pass no matter what the const said.
    #[test]
    fn settled_ledger_states_are_exactly_the_implemented_vocabulary() {
        assert_eq!(
            SETTLED_LEDGER_STATES,
            [
                "legacy-active",
                "legacy-noncompliant",
                ExchangeState::Installed.as_str(),
                ExchangeState::LocallyActivated.as_str(),
                ExchangeState::PeerVerified.as_str()
            ]
        );
        assert_eq!(
            SETTLED_LEDGER_STATES.len(),
            SETTLED_LEDGER_CONTACT_STATES.len(),
            "fixture alias must cover the whole production vocabulary"
        );
        for state in SETTLED_LEDGER_STATES {
            let mut ledger = empty_ledger(SCOPE);
            if state.starts_with("legacy-") {
                ledger.contacts.insert(
                    "alice".to_owned(),
                    LedgerContact {
                        state: state.to_owned(),
                        peer_fingerprint: public_fingerprint(&valid_public(61))
                            .expect("legacy peer fingerprint"),
                        generation: 0,
                        contact_id: String::new(),
                        local_fingerprint: String::new(),
                        activation_deadline: 0,
                        rollback_tx_id: String::new(),
                        rollback_contact_toml_hash: String::new(),
                        pending_offer_id: String::new(),
                        compromised: false,
                        revocation_generation: 0,
                    },
                );
            } else {
                ledger.contacts.insert(
                    "alice".to_owned(),
                    build_install_ledger_contact(
                        &public_fingerprint(&valid_public(61)).expect("peer fingerprint"),
                        "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
                        1,
                        &public_fingerprint(&valid_public(62)).expect("local fingerprint"),
                    ),
                );
            }
            validate_ledger(&ledger).expect("settled state validates");
        }
    }

    // Every state no implemented path can write must fail closed through the
    // validator, which is what keeps a ledger claiming one unreadable rather
    // than merely unexportable.
    #[test]
    fn unwritable_stage_states_fail_closed_through_the_validator() {
        for (index, state) in ALL_EXCHANGE_STATES.iter().enumerate() {
            if classify_ledger_state(*state) != LedgerStateClass::Unwritable {
                continue;
            }
            let mut ledger = empty_ledger(SCOPE);
            ledger.contacts.insert(
                "alice".to_owned(),
                deferred_stage_contact(index, state.as_str()),
            );
            assert!(
                matches!(
                    validate_ledger(&ledger),
                    Err(KeyManagerError::InvalidLedger)
                ),
                "{} must stay unreadable until its stage lands",
                state.as_str()
            );
        }
    }

    // WI#1111 note 30812 asked for the classification to be pinned rather than
    // implied by two allowlists. Every state the ExchangeState enum can render
    // must land in exactly one bucket, and the classifier — not a hand-kept
    // list — is what decides which one. A test that restated the buckets would
    // still pass if a new variant and a new renderer arm arrived together.
    #[test]
    fn every_exchange_state_is_classified_for_migration() {
        for state in ALL_EXCHANGE_STATES {
            let name = state.as_str();
            let class = classify_ledger_state(state);
            let settled = ledger_contact_state_permits_migration(name);
            let writable = ledger_contact_state_is_writable(name);
            match class {
                LedgerStateClass::Settled => {
                    assert!(settled, "{name} is settled, so it must permit migration");
                    assert!(writable, "{name} is settled, so it must be writable");
                }
                LedgerStateClass::Deferred => {
                    assert!(!settled, "{name} is deferred, so it must not migrate");
                    assert!(
                        writable,
                        "{name} is deferred, so an implemented path writes it"
                    );
                }
                LedgerStateClass::Unwritable => {
                    assert!(!settled, "{name} is unwritable, so it must not migrate");
                    assert!(!writable, "{name} is reserved for a later stage");
                }
                LedgerStateClass::InFlight => {
                    assert!(!settled, "{name} never reaches a ledger contact");
                    assert!(!writable, "{name} never reaches a ledger contact");
                }
            }
        }
        // The classifier must cover the whole enum: every variant renders to a
        // name that parses back to itself, so a variant added without a
        // renderer arm or a parse arm fails here rather than silently passing
        // as unclassified.
        for state in ALL_EXCHANGE_STATES {
            assert_eq!(
                parse_exchange_state(state.as_str()),
                Some(state),
                "{} must round-trip through its rendered name",
                state.as_str()
            );
        }
    }

    // BIO-2: the vocabulary tests above only cover what `ALL_EXCHANGE_STATES`
    // names, so a list that silently fell behind the enum would leave every one
    // of them green while a new state went unexercised. `exchange_state_slot`
    // is exhaustive with no wildcard arm, which makes a new variant a compile
    // error rather than a silent gap; this test is what consumes that guard at
    // runtime, proving the coverage list is a bijection onto the enum's slots
    // rather than a duplicate of one variant with another dropped.
    #[test]
    fn coverage_list_covers_every_exchange_state_slot_exactly_once() {
        let mut seen = [false; ALL_EXCHANGE_STATES.len()];
        for state in ALL_EXCHANGE_STATES {
            let slot = exchange_state_slot(state);
            assert!(
                slot < seen.len(),
                "{} maps to slot {slot}, outside the coverage list",
                state.as_str()
            );
            assert!(
                !seen[slot],
                "{} shares slot {slot} with another state",
                state.as_str()
            );
            seen[slot] = true;
            assert_eq!(
                ALL_EXCHANGE_STATES[slot],
                state,
                "{} must sit at the slot it claims",
                state.as_str()
            );
        }
        assert!(
            seen.iter().all(|covered| *covered),
            "every exchange state slot must be covered"
        );
    }

    // The converse of the deferred check: a state the production vocabulary
    // declares settled must not be rejected by the validator. Without this, a
    // tightening that broke `Installed` would still leave every deferred test
    // green while wedging every completed tenant.
    #[test]
    fn settled_states_are_never_refused_by_the_validator() {
        for state in SETTLED_LEDGER_STATES {
            let mut ledger = empty_ledger(SCOPE);
            let contact = if state.starts_with("legacy-") {
                LedgerContact {
                    state: state.to_owned(),
                    peer_fingerprint: public_fingerprint(&valid_public(91))
                        .expect("legacy peer fingerprint"),
                    generation: 0,
                    contact_id: String::new(),
                    local_fingerprint: String::new(),
                    activation_deadline: 0,
                    rollback_tx_id: String::new(),
                    rollback_contact_toml_hash: String::new(),
                    pending_offer_id: String::new(),
                    compromised: false,
                    revocation_generation: 0,
                }
            } else {
                build_install_ledger_contact(
                    &public_fingerprint(&valid_public(91)).expect("peer fingerprint"),
                    "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
                    1,
                    &public_fingerprint(&valid_public(92)).expect("local fingerprint"),
                )
            };
            ledger.contacts.insert("alice".to_owned(), contact);
            assert!(
                ledger_contact_state_permits_migration(state),
                "{state} is declared migration-permitting"
            );
            validate_ledger(&ledger).unwrap_or_else(|error| {
                panic!("{state} must validate: {error}");
            });
        }
    }

    // A settled state is only settled while its stage-owned columns are empty.
    // Stage B populates the rollback columns for a bounded window while it
    // holds an activation intent, so the columns are structurally valid but
    // must still refuse migration for the whole transition.
    #[test]
    fn settled_state_with_unfinished_stage_columns_is_refused_for_migration() {
        let peer_fingerprint = public_fingerprint(&valid_public(80)).expect("peer fingerprint");
        let local_fingerprint = public_fingerprint(&valid_public(81)).expect("local fingerprint");
        type StageColumnMutation = (&'static str, fn(&mut LedgerContact));
        let mutations: [StageColumnMutation; 2] = [
            ("activation_deadline", |contact| {
                contact.activation_deadline = 1
            }),
            ("rollback_tx_id", |contact| {
                contact.rollback_tx_id = "b".repeat(32);
                contact.rollback_contact_toml_hash = format!("sha256:{}", "c".repeat(64));
            }),
        ];
        for (column, mutate) in mutations {
            let mut ledger = empty_ledger(SCOPE);
            let mut contact = build_install_ledger_contact(
                &peer_fingerprint,
                "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
                1,
                &local_fingerprint,
            );
            mutate(&mut contact);
            ledger.contacts.insert("alice".to_owned(), contact);
            // Structurally readable: Stage B writes exactly these columns.
            validate_ledger(&ledger).expect("in-flight activation is readable");
            assert!(
                !ledger_contacts_permit_migration(&ledger),
                "settled Installed contact with {column} set must not migrate"
            );
        }

        // Columns no implemented path writes stay unreadable, not merely
        // unexportable.
        for (column, mutate) in [
            (
                "pending_offer_id",
                (|contact: &mut LedgerContact| {
                    contact.pending_offer_id = "d".repeat(32);
                }) as fn(&mut LedgerContact),
            ),
            ("compromised", |contact: &mut LedgerContact| {
                contact.compromised = true
            }),
            ("revocation_generation", |contact: &mut LedgerContact| {
                contact.revocation_generation = 1
            }),
        ] {
            let mut ledger = empty_ledger(SCOPE);
            let mut contact = build_install_ledger_contact(
                &peer_fingerprint,
                "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
                1,
                &local_fingerprint,
            );
            mutate(&mut contact);
            ledger.contacts.insert("alice".to_owned(), contact);
            assert!(
                matches!(
                    validate_ledger(&ledger),
                    Err(KeyManagerError::InvalidLedger)
                ),
                "settled Installed contact with {column} set must fail closed"
            );
        }
    }

    #[test]
    fn completed_stage_a_is_settled_for_migration_until_installed_state_is_promoted() {
        let pair = prepared_pair();
        let responder_fingerprint =
            PublicFingerprint::from_encoded_public_key(&pair.responder_public)
                .expect("responder fingerprint");
        complete_exchange(
            &pair.initiator,
            SCOPE,
            pair.response.public_artifact.as_bytes(),
            &CompleteExchange {
                exchange_id: "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
                contact_name: "bob",
                expected_peer_fingerprint: &responder_fingerprint,
                defer_apply: true,
                now: EXCHANGE_NOW + 2,
                attestation: &pair.attestation,
            },
        )
        .expect("complete managed contact");
        let source_workspace = Workspace::open(pair.initiator.clone()).expect("source workspace");
        let inventory = pending_inventory(&source_workspace, SCOPE).expect("installed inventory");
        assert_eq!(inventory.entries.len(), 1);
        assert_eq!(inventory.active_count, 0);
        assert_eq!(inventory.active_bytes, 0);
        ensure_pending_capacity(&inventory, MAX_PENDING_EXCHANGES, 0)
            .expect("installed record does not consume active exchange count quota");

        // Stage A's terminal state is settled: the durable reservation and the
        // active config both match the pending record, so no caller of
        // ensure_migration_settled may refuse it.
        migration_ready(&pair.initiator, SCOPE).expect("completed stage A is migration-ready");
        export_migration(&pair.initiator, SCOPE, &pair.attestation)
            .expect("completed stage A exports");
        update_baseline(&pair.initiator, SCOPE, baseline(24001).as_bytes())
            .expect("completed stage A rewrites baseline");
        // Adopt reaches the same gate; the completed contact is already
        // ledger-owned, so it must get past settlement and stop at its own
        // conflict check rather than at RecoveryRequired.
        assert!(!matches!(
            adopt_contacts(&pair.initiator, SCOPE),
            Err(KeyManagerError::RecoveryRequired)
        ));
        fs::remove_file(pair.initiator.darkirc_dir().join(MIGRATION_FILE))
            .expect("remove exported manifest");

        // Stage B removes this record only after health-gated activation. Drive
        // the real transition rather than simulating it by hand, so this test
        // can no longer pass against an activation that does not exist.
        begin_activation(
            &pair.initiator,
            SCOPE,
            "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
            EXCHANGE_NOW + 10,
        )
        .expect("record activation intent");
        let (outcome, _) = confirm_activation(
            &pair.initiator,
            SCOPE,
            "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
            ActivationHealth::Healthy,
            EXCHANGE_NOW + 20,
        )
        .expect("confirm healthy activation");
        assert_eq!(outcome, ActivationOutcome::Activated);
        export_migration(&pair.initiator, SCOPE, &pair.attestation)
            .expect("export managed contact");
        let manifest = fs::read(pair.initiator.darkirc_dir().join(MIGRATION_FILE))
            .expect("migration manifest");

        let (_target_temp, target) = fixture();
        update_baseline(&target, SCOPE, baseline(24001).as_bytes()).expect("target baseline");
        stage_migration(&target, SCOPE, &manifest, &pair.attestation).expect("stage migration");
        import_migration(&target, SCOPE, &pair.attestation).expect("import migration");

        let ledger = read_ledger(&target, SCOPE).expect("target ledger");
        assert_eq!(
            ledger.contacts["bob"].state,
            ExchangeState::LocallyActivated.as_str()
        );
        for exchange_id in [
            "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
            "cccccccccccccccccccccccccccccccc",
        ] {
            assert_eq!(
                ledger.consumed_exchange_ids[exchange_id].state,
                ExchangeState::Installed.as_str()
            );
        }
        let config = fs::read(target.darkirc_dir().join(CONFIG_FILE)).expect("target config");
        assert_contact_field(&config, "bob", "dm_chacha_public", &pair.responder_public);
    }

    fn installed_pair() -> (PairFixture, String) {
        let pair = prepared_pair();
        let responder_fingerprint =
            PublicFingerprint::from_encoded_public_key(&pair.responder_public)
                .expect("responder fingerprint");
        complete_exchange(
            &pair.initiator,
            SCOPE,
            pair.response.public_artifact.as_bytes(),
            &CompleteExchange {
                exchange_id: "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
                contact_name: "bob",
                expected_peer_fingerprint: &responder_fingerprint,
                defer_apply: true,
                now: EXCHANGE_NOW + 2,
                attestation: &pair.attestation,
            },
        )
        .expect("complete managed contact");
        (pair, responder_fingerprint.as_str().to_owned())
    }

    // Stage B owns the transition out of Stage A's terminal state. Until an
    // activation is confirmed healthy, the `Installed` record must not be
    // retirable by any other verb: cancellation is the operator's only manual
    // retirement path and it must keep refusing a record Stage A installed.
    #[test]
    fn installed_pending_record_cannot_be_retired_before_stage_b_activation() {
        let (pair, _) = installed_pair();
        let workspace = Workspace::open(pair.initiator.clone()).expect("workspace");

        assert!(matches!(
            cancel_exchange_at(
                &pair.initiator,
                SCOPE,
                "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
                EXCHANGE_NOW + 3,
            ),
            Err(KeyManagerError::InvalidExchangeState)
        ));

        // Expiry collects live exchanges only; the terminal record survives.
        let inventory = pending_inventory(&workspace, SCOPE).expect("inventory");
        assert_eq!(inventory.entries.len(), 1);
        assert_eq!(
            inventory.entries[0].secret.state,
            ExchangeState::Installed.as_str()
        );
        assert_eq!(inventory.active_count, 0);

        // The record is still on disk and still settled for maintenance.
        assert!(
            workspace
                .read_optional(&format!(
                    "{PENDING_DIR}/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa.json"
                ))
                .expect("read pending")
                .is_some()
        );
        migration_ready(&pair.initiator, SCOPE).expect("settled before activation");
    }

    // A pending record may not claim a Stage B state: those states describe a
    // ledger contact, never a secret-bearing pending record. Only the real
    // transition may write them, and it writes them to the ledger.
    #[test]
    fn stage_b_states_are_not_writable_into_a_pending_record() {
        let (pair, _) = installed_pair();
        let workspace = Workspace::open(pair.initiator.clone()).expect("workspace");
        let mut secret = read_pending_secret(&workspace, "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa", SCOPE)
            .expect("installed pending secret");

        for state in [ExchangeState::LocallyActivated, ExchangeState::RolledBack] {
            secret.state = state.as_str().to_owned();
            assert!(
                matches!(
                    pending_secret_bytes(&secret),
                    Err(KeyManagerError::InvalidExchangeArtifact)
                ),
                "pending record must not claim {}",
                state.as_str()
            );
        }
    }

    // The journal phases reserved for Stages C and D stay unrecoverable, so a
    // forged journal cannot finish a verification or revocation decision on its
    // own. Stage B drives the standard commit phases and recovers through them.
    #[test]
    fn later_stage_journal_phases_stay_unrecoverable() {
        let transaction_id = "0".repeat(32);
        let path = format!("{TRANSACTIONS_DIR}/{transaction_id}.json");
        let mut journal = serde_json::json!({
            "schema": "lunarwing.darkirc-transaction/v1",
            "transaction_id": transaction_id,
            "operation": "exchange-complete",
            "operation_kind": "exchange-complete",
            "scope_id": SCOPE,
            "new_config_hash": format!("sha256:{}", "a".repeat(64)),
            "new_ledger_hash": format!("sha256:{}", "b".repeat(64)),
            "config_candidate": format!("{CANDIDATES_DIR}/{transaction_id}.toml"),
            "ledger_candidate": format!("{CANDIDATES_DIR}/{transaction_id}.ledger.json"),
            "phase": JournalPhase::Prepared.as_str(),
        });
        let control = serde_json::to_vec(&journal).expect("render prepared journal");
        parse_journal_unbound(&control, &path).expect("prepared exchange journal is accepted");
        for phase in [
            JournalPhase::ActivationStarted.as_str(),
            JournalPhase::LocallyActivated.as_str(),
            JournalPhase::RollbackStarted.as_str(),
            JournalPhase::RolledBack.as_str(),
            JournalPhase::RevocationTombstoneCommitted.as_str(),
            JournalPhase::RevocationRemovalCommitted.as_str(),
            JournalPhase::PairLocalCoordinator.as_str(),
        ] {
            JournalPhase::parse(phase).expect("recognized future phase");
            journal["phase"] = phase.into();
            let bytes = serde_json::to_vec(&journal).expect("render journal");
            assert!(
                matches!(
                    parse_journal_unbound(&bytes, &path),
                    Err(KeyManagerError::RecoveryRequired)
                ),
                "journal phase {phase} must stay unrecoverable until its stage lands"
            );
        }
    }

    // WI#1111 note 32618: the real transition out of Stage A. An activation is
    // only ever confirmed against a strict health verdict, and a healthy one
    // must retire the pending record and leave a contact that migration accepts.
    #[test]
    fn health_confirmed_activation_retires_the_record_and_settles_the_contact() {
        let (pair, responder_fingerprint) = installed_pair();
        let intent = begin_activation(
            &pair.initiator,
            SCOPE,
            "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
            EXCHANGE_NOW + 10,
        )
        .expect("record activation intent");

        assert_eq!(intent.contact_name, "bob");
        assert_eq!(intent.peer_fingerprint, responder_fingerprint);
        assert_eq!(
            intent.activation_deadline,
            EXCHANGE_NOW + 10 + ACTIVATION_WINDOW_SECONDS
        );
        // The intent holds a bounded previous-config snapshot, so the whole
        // transition window is unsettled even though the state name has not
        // moved yet.
        assert!(
            migration_ready(&pair.initiator, SCOPE).is_err(),
            "an in-flight activation must block migration"
        );
        assert!(matches!(
            export_migration(&pair.initiator, SCOPE, &pair.attestation),
            Err(KeyManagerError::RecoveryRequired)
        ));

        let (outcome, status) = confirm_activation(
            &pair.initiator,
            SCOPE,
            "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
            ActivationHealth::Healthy,
            EXCHANGE_NOW + 20,
        )
        .expect("confirm healthy activation");
        assert_eq!(outcome, ActivationOutcome::Activated);
        assert_eq!(status.state, ExchangeState::LocallyActivated.as_str());

        // The pending record is gone: Stage B is what finally releases Stage
        // A's secret-bearing state.
        let workspace = Workspace::open(pair.initiator.clone()).expect("workspace");
        assert!(
            workspace
                .read_optional(&format!(
                    "{PENDING_DIR}/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa.json"
                ))
                .expect("read pending")
                .is_none()
        );
        // The rollback snapshot is retired with the decision it protected.
        assert!(
            secure_directory_files(&workspace, ROLLBACK_DIR)
                .expect("rollback directory")
                .is_empty()
        );

        // A healthy activation leaves a settled contact ready for migration.
        let ledger = read_ledger(&pair.initiator, SCOPE).expect("activated ledger");
        let contact = &ledger.contacts["bob"];
        assert_eq!(contact.state, ExchangeState::LocallyActivated.as_str());
        assert_eq!(contact.activation_deadline, 0);
        assert!(contact.rollback_tx_id.is_empty());
        assert!(contact.rollback_contact_toml_hash.is_empty());
        migration_ready(&pair.initiator, SCOPE).expect("activated contact is settled");
        export_migration(&pair.initiator, SCOPE, &pair.attestation)
            .expect("activated contact exports");

        // The contact still works: activation must not rewrite the active key.
        let config = fs::read(pair.initiator.darkirc_dir().join(CONFIG_FILE)).expect("config");
        assert_contact_field(&config, "bob", "dm_chacha_public", &pair.responder_public);
    }

    // The converse boundary: a failed health check rolls back. It must restore
    // a config that never carried the unverified contact, keep the pending
    // record for an explicit retry, and never loop.
    #[test]
    fn failed_health_check_rolls_back_without_retiring_the_record() {
        let (pair, _) = installed_pair();
        begin_activation(
            &pair.initiator,
            SCOPE,
            "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
            EXCHANGE_NOW + 10,
        )
        .expect("record activation intent");

        let (outcome, status) = confirm_activation(
            &pair.initiator,
            SCOPE,
            "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
            ActivationHealth::Unhealthy,
            EXCHANGE_NOW + 20,
        )
        .expect("confirm failed activation");
        assert_eq!(outcome, ActivationOutcome::RolledBack);
        assert_eq!(status.state, ExchangeState::RolledBack.as_str());

        // The active config must no longer carry the unverified contact.
        let config = fs::read(pair.initiator.darkirc_dir().join(CONFIG_FILE)).expect("config");
        let document = parse_document(&config).expect("parse active config");
        let present = document
            .table
            .get("contact")
            .and_then(Value::as_table)
            .is_some_and(|contacts| contacts.contains_key("bob"));
        assert!(!present, "rollback must remove the unverified contact");

        // The pending record survives: the same transcript may be retried
        // explicitly, and the local private key must never be regenerated.
        let workspace = Workspace::open(pair.initiator.clone()).expect("workspace");
        let secret = read_pending_secret(&workspace, "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa", SCOPE)
            .expect("pending record survives rollback");
        assert_eq!(secret.state, ExchangeState::Installed.as_str());
        let exchanges = inspect_exchanges(&pair.initiator, SCOPE).expect("inspect rollback");
        assert_eq!(exchanges[0].state, ExchangeState::RolledBack.as_str());
        assert!(
            secure_directory_files(&workspace, ROLLBACK_DIR)
                .expect("rollback directory")
                .is_empty()
        );

        // A rolled-back contact carries an unfinished decision, so it must not
        // travel in a migration bundle.
        let ledger = read_ledger(&pair.initiator, SCOPE).expect("rolled back ledger");
        assert_eq!(
            ledger.contacts["bob"].state,
            ExchangeState::RolledBack.as_str()
        );
        assert!(migration_ready(&pair.initiator, SCOPE).is_err());
        assert!(matches!(
            export_migration(&pair.initiator, SCOPE, &pair.attestation),
            Err(KeyManagerError::RecoveryRequired)
        ));

        // No retry loop: a second confirmation of a resolved intent is refused
        // rather than re-running the transition.
        assert!(matches!(
            confirm_activation(
                &pair.initiator,
                SCOPE,
                "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
                ActivationHealth::Unhealthy,
                EXCHANGE_NOW + 30,
            ),
            Err(KeyManagerError::InvalidExchangeState)
        ));
    }

    // An intent may only be confirmed inside its own window. Past the deadline
    // a healthy verdict must be refused rather than silently accepted.
    #[test]
    fn activation_past_its_deadline_may_not_confirm_healthy() {
        let (pair, _) = installed_pair();
        let intent = begin_activation(
            &pair.initiator,
            SCOPE,
            "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
            EXCHANGE_NOW + 10,
        )
        .expect("record activation intent");

        assert!(matches!(
            confirm_activation(
                &pair.initiator,
                SCOPE,
                "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
                ActivationHealth::Healthy,
                intent.activation_deadline + 1,
            ),
            Err(KeyManagerError::VerificationOverdue)
        ));
        // The refusal must not have mutated the intent. The snapshot is still
        // held, so a read-only ledger snapshot refuses — which is the same
        // unsettled window the migration gate refuses.
        assert!(matches!(
            read_ledger(&pair.initiator, SCOPE),
            Err(KeyManagerError::RecoveryRequired)
        ));
        assert!(migration_ready(&pair.initiator, SCOPE).is_err());
        let workspace = Workspace::open(pair.initiator.clone()).expect("workspace");
        let ledger = parse_ledger(
            &workspace.read_required(LEDGER_FILE).expect("ledger bytes"),
            SCOPE,
        )
        .expect("intent ledger");
        assert_eq!(
            ledger.contacts["bob"].state,
            ExchangeState::Installed.as_str()
        );
        assert_eq!(
            ledger.contacts["bob"].activation_deadline,
            intent.activation_deadline
        );
        assert_eq!(ledger.contacts["bob"].rollback_tx_id, intent.transaction_id);

        // An overdue intent may still be rolled back.
        let (outcome, _) = confirm_activation(
            &pair.initiator,
            SCOPE,
            "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
            ActivationHealth::Unhealthy,
            intent.activation_deadline + 1,
        )
        .expect("overdue intent rolls back");
        assert_eq!(outcome, ActivationOutcome::RolledBack);
    }

    // Activation requires Stage A's terminal state. A record that never reached
    // `Installed`, and a second intent for a contact already in flight, must
    // both be refused rather than opening a second transition.
    #[test]
    fn activation_refuses_non_terminal_and_already_in_flight_records() {
        let pair = prepared_pair();
        assert!(matches!(
            begin_activation(
                &pair.initiator,
                SCOPE,
                "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
                EXCHANGE_NOW + 10,
            ),
            Err(KeyManagerError::InvalidExchangeState)
        ));

        let (installed, _) = installed_pair();
        begin_activation(
            &installed.initiator,
            SCOPE,
            "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
            EXCHANGE_NOW + 10,
        )
        .expect("first intent");
        assert!(matches!(
            begin_activation(
                &installed.initiator,
                SCOPE,
                "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
                EXCHANGE_NOW + 11,
            ),
            Err(KeyManagerError::InvalidExchangeState)
        ));
        // Confirming without a recorded intent is refused too.
        let (unconfirmed, _) = installed_pair();
        assert!(matches!(
            confirm_activation(
                &unconfirmed.initiator,
                SCOPE,
                "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
                ActivationHealth::Healthy,
                EXCHANGE_NOW + 20,
            ),
            Err(KeyManagerError::InvalidExchangeState)
        ));
    }

    #[test]
    fn activation_refuses_a_second_contact_intent_until_the_first_resolves() {
        const FIRST: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
        const SECOND: &str = "11111111111111111111111111111111";
        let (pair, _) = installed_pair();
        install_second_contact(&pair);

        let _first = begin_activation(&pair.initiator, SCOPE, FIRST, EXCHANGE_NOW + 10)
            .expect("first intent");
        let first_digest = activation_config_digest(&pair.initiator, SCOPE, FIRST)
            .expect("the only intent's digest is readable");
        assert!(matches!(
            begin_activation(&pair.initiator, SCOPE, SECOND, EXCHANGE_NOW + 11),
            Err(KeyManagerError::InvalidExchangeState)
        ));
        let workspace = Workspace::open(pair.initiator.clone()).expect("workspace");
        assert_eq!(
            secure_directory_files(&workspace, ROLLBACK_DIR)
                .expect("rollback directory")
                .len(),
            1,
            "the refused second intent must not leave a snapshot"
        );
        let ledger = parse_ledger(
            &workspace.read_required(LEDGER_FILE).expect("ledger"),
            SCOPE,
        )
        .expect("ledger");
        assert_eq!(ledger.contacts["carol"].activation_deadline, 0);

        let (outcome, _) = confirm_activation_verified(
            &pair.initiator,
            SCOPE,
            FIRST,
            ActivationHealth::Healthy,
            &first_digest,
            EXCHANGE_NOW + 20,
        )
        .expect("the open intent still confirms normally");
        assert_eq!(outcome, ActivationOutcome::Activated);

        begin_activation(&pair.initiator, SCOPE, SECOND, EXCHANGE_NOW + 30)
            .expect("a second contact activates after the first intent resolves");
        let second_digest =
            activation_config_digest(&pair.initiator, SCOPE, SECOND).expect("second intent digest");
        assert_eq!(
            confirm_activation_verified(
                &pair.initiator,
                SCOPE,
                SECOND,
                ActivationHealth::Healthy,
                &second_digest,
                EXCHANGE_NOW + 40,
            )
            .expect("confirm second contact")
            .0,
            ActivationOutcome::Activated
        );
    }

    // The rollback snapshot is secret-bearing state: it must never appear in a
    // migration payload, and its presence must block one.
    #[test]
    fn rollback_snapshot_never_reaches_a_migration_payload() {
        let (pair, _) = installed_pair();
        let intent = begin_activation(
            &pair.initiator,
            SCOPE,
            "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
            EXCHANGE_NOW + 10,
        )
        .expect("record activation intent");
        let workspace = Workspace::open(pair.initiator.clone()).expect("workspace");
        let snapshot = workspace
            .read_optional(&format!("{ROLLBACK_DIR}/{}.toml", intent.transaction_id))
            .expect("read snapshot")
            .expect("snapshot exists");
        assert!(!snapshot.is_empty());
        // The snapshot excludes the contact being activated and its key.
        let secrets = [&pair.initiator_private[..], &pair.responder_private[..]];
        assert_bytes_exclude_secrets(&snapshot, &secrets, "rollback snapshot");

        assert!(export_migration(&pair.initiator, SCOPE, &pair.attestation).is_err());
        assert!(
            !pair.initiator.darkirc_dir().join(MIGRATION_FILE).exists(),
            "no manifest may be written while a snapshot is held"
        );
    }

    #[test]
    fn unsettled_pending_records_still_block_every_migration_caller() {
        let pair = prepared_pair();
        // A live Prepared offer is genuine transaction state: every caller of
        // ensure_migration_settled must still refuse it.
        assert!(matches!(
            migration_ready(&pair.initiator, SCOPE),
            Err(KeyManagerError::RecoveryRequired)
        ));
        assert!(matches!(
            export_migration(&pair.initiator, SCOPE, &pair.attestation),
            Err(KeyManagerError::RecoveryRequired)
        ));
        assert!(matches!(
            update_baseline(&pair.initiator, SCOPE, baseline(24001).as_bytes()),
            Err(KeyManagerError::RecoveryRequired)
        ));
        assert!(matches!(
            adopt_contacts(&pair.initiator, SCOPE),
            Err(KeyManagerError::RecoveryRequired)
        ));

        // An unreadable pending record must not become a silent pass: the
        // settlement check itself has to keep failing closed.
        let workspace = Workspace::open(pair.initiator.clone()).expect("workspace");
        let path = format!("{PENDING_DIR}/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa.json");
        replace_file(&workspace, &path, b"{ not a pending record").expect("corrupt record");
        assert!(migration_ready(&pair.initiator, SCOPE).is_err());
        assert!(export_migration(&pair.initiator, SCOPE, &pair.attestation).is_err());
    }

    // BJC-4: the outgoing side refuses an in-flight activation because it
    // checks settlement, so the incoming side must refuse the same ledger and
    // contact data too. A readable ledger is not a settled one.
    #[test]
    fn incoming_manifest_requires_settled_ledger_contacts() {
        let (pair, _) = installed_pair();
        let workspace = Workspace::open(pair.initiator.clone()).expect("workspace");
        let installed_config = fs::read(pair.initiator.darkirc_dir().join(CONFIG_FILE))
            .expect("read installed config");
        let contacts = contacts_toml(&installed_config).expect("contacts toml");
        let installed = parse_ledger(
            &workspace.read_required(LEDGER_FILE).expect("ledger bytes"),
            SCOPE,
        )
        .expect("installed ledger");

        // The settled Stage A contact still passes: this is the ordinary
        // migration path and the new check must not break it.
        let settled = migration_manifest(contacts.expose_secret(), installed.clone());
        let settled_bytes = migration_bytes(&settled).expect("settled manifest bytes");
        parse_migration_manifest(&settled_bytes, &pair.attestation)
            .expect("settled manifest parses");

        // The same contact carrying an in-flight activation intent is readable
        // but unsettled, so no manifest may be accepted for it.
        let mut in_flight = installed;
        let contact = in_flight
            .contacts
            .get_mut("bob")
            .expect("installed bob contact");
        contact.activation_deadline = EXCHANGE_NOW + ACTIVATION_WINDOW_SECONDS;
        contact.rollback_tx_id = "b".repeat(32);
        contact.rollback_contact_toml_hash = format!("sha256:{}", "c".repeat(64));
        validate_ledger(&in_flight).expect("in-flight activation stays readable");
        assert!(!ledger_contacts_permit_migration(&in_flight));

        let unsettled = migration_manifest(contacts.expose_secret(), in_flight);
        let unsettled_bytes = migration_bytes(&unsettled).expect("unsettled manifest bytes");
        assert!(matches!(
            parse_migration_manifest(&unsettled_bytes, &pair.attestation),
            Err(KeyManagerError::InvalidLedger)
        ));
        assert!(matches!(
            parse_migration_manifest_unbound(&unsettled_bytes),
            Err(KeyManagerError::InvalidLedger)
        ));
        assert!(matches!(
            validate_migration(&unsettled_bytes, &pair.attestation),
            Err(KeyManagerError::InvalidLedger)
        ));

        // Ordinary recovery still reads in-flight state: the settlement rule
        // belongs to the migration path, not to reading the ledger. The
        // read-only snapshot refuses a held rollback snapshot, so read the
        // committed bytes through the workspace instead.
        let (pending_pair, _) = installed_pair();
        begin_activation(
            &pending_pair.initiator,
            SCOPE,
            "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
            EXCHANGE_NOW + 10,
        )
        .expect("record activation intent");
        let pending_workspace = Workspace::open(pending_pair.initiator.clone()).expect("workspace");
        let intent_ledger = parse_ledger(
            &pending_workspace
                .read_required(LEDGER_FILE)
                .expect("intent ledger bytes"),
            SCOPE,
        )
        .expect("in-flight ledger parses for ordinary recovery");
        assert_eq!(
            intent_ledger.contacts["bob"].rollback_tx_id.len(),
            32,
            "the recorded intent must survive an ordinary read"
        );
    }

    // Install a second managed contact on an already-installed tenant, so a
    // test can prove a rollback reverts only the contact it names.
    fn install_second_contact(pair: &PairFixture) -> String {
        let attestation = exchange_attestation();
        let carol_public = valid_public(61);
        let carol_private = valid_private(62);
        let peer_public = valid_public(63);
        let peer_private = valid_private(64);
        let peer_fingerprint =
            PublicFingerprint::from_encoded_public_key(&peer_public).expect("peer fingerprint");
        let prepare = exchange_request(
            &attestation,
            "carol",
            "11111111111111111111111111111111",
            "22222222222222222222222222222222",
            &carol_public,
            &carol_private,
        );
        let offer = prepare_exchange(&pair.initiator, SCOPE, &prepare).expect("prepare carol");
        let (_temp, peer_paths) = fixture();
        let carol_fingerprint =
            PublicFingerprint::from_encoded_public_key(&carol_public).expect("carol fingerprint");
        let respond = RespondExchange {
            contact_name: "dave",
            offer_id: "33333333333333333333333333333333",
            contact_id: "44444444444444444444444444444444",
            local_public: &peer_public,
            local_private: &peer_private,
            initiator_offer_id: "11111111111111111111111111111111",
            expected_initiator_fingerprint: &carol_fingerprint,
            label: None,
            created_at: EXCHANGE_NOW + 3,
            expires_at: EXCHANGE_NOW + DEFAULT_OFFER_TTL_SECONDS,
            now: EXCHANGE_NOW + 3,
            attestation: &attestation,
        };
        let response = respond_exchange(
            &peer_paths,
            SCOPE,
            offer.public_artifact.as_bytes(),
            &respond,
        )
        .expect("respond for carol");
        complete_exchange(
            &pair.initiator,
            SCOPE,
            response.public_artifact.as_bytes(),
            &CompleteExchange {
                exchange_id: "11111111111111111111111111111111",
                contact_name: "carol",
                expected_peer_fingerprint: &peer_fingerprint,
                defer_apply: true,
                now: EXCHANGE_NOW + 4,
                attestation: &attestation,
            },
        )
        .expect("complete carol");
        peer_public
    }

    // BJC-1: a rollback must not undo an unrelated contact change. Both orders
    // are exercised, and after each rollback every other contact must still
    // agree with the ledger.
    #[test]
    fn rollback_reverts_only_the_intended_contact_in_both_orders() {
        for roll_back_first in [true, false] {
            let (pair, _) = installed_pair();
            let carol_peer_public = install_second_contact(&pair);

            let first = if roll_back_first {
                "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"
            } else {
                "11111111111111111111111111111111"
            };
            let second = if roll_back_first {
                "11111111111111111111111111111111"
            } else {
                "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"
            };
            begin_activation(&pair.initiator, SCOPE, first, EXCHANGE_NOW + 10)
                .expect("first intent");
            let (outcome, _) = confirm_activation(
                &pair.initiator,
                SCOPE,
                first,
                ActivationHealth::Unhealthy,
                EXCHANGE_NOW + 20,
            )
            .expect("roll back the first contact");
            assert_eq!(outcome, ActivationOutcome::RolledBack);

            // The intervening install must survive the rollback.
            let config = fs::read(pair.initiator.darkirc_dir().join(CONFIG_FILE)).expect("config");
            let document = parse_document(&config).expect("parse config");
            let contacts = document
                .table
                .get("contact")
                .and_then(Value::as_table)
                .expect("contact table");
            let first_name = if roll_back_first { "bob" } else { "carol" };
            let second_name = if roll_back_first { "carol" } else { "bob" };
            assert!(
                !contacts.contains_key(first_name),
                "the rolled-back contact must be removed"
            );
            assert!(
                contacts.contains_key(second_name),
                "the other contact must survive the rollback"
            );

            // The ledger must agree with the config, in both directions.
            let workspace = Workspace::open(pair.initiator.clone()).expect("workspace");
            let ledger = parse_ledger(
                &workspace.read_required(LEDGER_FILE).expect("ledger"),
                SCOPE,
            )
            .expect("parse ledger");
            assert_eq!(
                ledger.contacts[first_name].state,
                ExchangeState::RolledBack.as_str()
            );
            assert_eq!(
                ledger.contacts[second_name].state,
                ExchangeState::Installed.as_str()
            );
            contacts_agree_with_ledger(&config, &ledger)
                .expect("config and ledger agree after a targeted rollback");
            if !roll_back_first {
                assert_contact_field(&config, "bob", "dm_chacha_public", &pair.responder_public);
            } else {
                assert_contact_field(&config, "carol", "dm_chacha_public", &carol_peer_public);
            }

            // A second intent on the surviving contact still resolves.
            begin_activation(&pair.initiator, SCOPE, second, EXCHANGE_NOW + 30)
                .expect("second intent on the surviving contact");
            let (outcome, _) = confirm_activation(
                &pair.initiator,
                SCOPE,
                second,
                ActivationHealth::Healthy,
                EXCHANGE_NOW + 40,
            )
            .expect("activate the surviving contact");
            assert_eq!(outcome, ActivationOutcome::Activated);
        }
    }

    // BJC-2: a rollback must leave the operator a next action. The record and
    // its original transcript survive, so the same exchange can be retried.
    #[test]
    fn rolled_back_activation_can_be_retried_with_the_same_transcript() {
        let (pair, _) = installed_pair();
        begin_activation(
            &pair.initiator,
            SCOPE,
            "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
            EXCHANGE_NOW + 10,
        )
        .expect("record intent");
        let (outcome, _) = confirm_activation(
            &pair.initiator,
            SCOPE,
            "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
            ActivationHealth::Unhealthy,
            EXCHANGE_NOW + 20,
        )
        .expect("roll back");
        assert_eq!(outcome, ActivationOutcome::RolledBack);

        // Recovery must not wedge on the retained record, and a fresh intent
        // must not be refused as a conflict. `recover_locked` is used rather
        // than `recover` because the public entry point runs the expiry pass
        // against wall-clock time, and this fixture's window is in the past.
        let recovery_workspace = Workspace::open(pair.initiator.clone()).expect("workspace");
        recover_locked(&recovery_workspace, SCOPE).expect("recovery converges after a rollback");
        let status = resolve_rolled_back_activation(
            &pair.initiator,
            SCOPE,
            "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
            RolledBackResolution::Retried,
            EXCHANGE_NOW + 30,
        )
        .expect("retry the rolled-back activation");
        assert_eq!(status.state, ExchangeState::Installed.as_str());

        // The same transcript is reinstalled: the contact is back in the
        // config with the peer key and the original local private key.
        let config = fs::read(pair.initiator.darkirc_dir().join(CONFIG_FILE)).expect("config");
        assert_contact_field(&config, "bob", "dm_chacha_public", &pair.responder_public);
        assert_contact_field(
            &config,
            "bob",
            "my_dm_chacha_secret",
            &pair.initiator_private,
        );
        let workspace = Workspace::open(pair.initiator.clone()).expect("workspace");
        let secret = read_pending_secret(&workspace, "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa", SCOPE)
            .expect("record survives the retry");
        assert_eq!(secret.state, ExchangeState::Installed.as_str());

        // The contact is settled again, so a fresh activation can open and
        // migration readiness is restored by resolving the decision.
        begin_activation(
            &pair.initiator,
            SCOPE,
            "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
            EXCHANGE_NOW + 40,
        )
        .expect("a retried contact can activate again");
        let (outcome, _) = confirm_activation(
            &pair.initiator,
            SCOPE,
            "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
            ActivationHealth::Healthy,
            EXCHANGE_NOW + 50,
        )
        .expect("activate the retried contact");
        assert_eq!(outcome, ActivationOutcome::Activated);
        migration_ready(&pair.initiator, SCOPE).expect("resolved contact is settled");
    }

    fn exchange_sides(pair: &PairFixture) -> [(&TenantPaths, &PreparedResult); 2] {
        [
            (&pair.initiator, &pair.offer),
            (&pair.responder, &pair.response),
        ]
    }

    fn rolled_back_pair() -> PairFixture {
        let (pair, _) = installed_pair();
        let initiator_fingerprint =
            PublicFingerprint::from_encoded_public_key(&pair.initiator_public)
                .expect("initiator fingerprint");
        complete_exchange(
            &pair.responder,
            SCOPE,
            pair.offer.public_artifact.as_bytes(),
            &CompleteExchange {
                exchange_id: &pair.response.offer_id,
                contact_name: "alice",
                expected_peer_fingerprint: &initiator_fingerprint,
                defer_apply: true,
                now: EXCHANGE_NOW + 2,
                attestation: &pair.attestation,
            },
        )
        .expect("complete responder");
        // One side has unrelated reservations; the other will have no contacts.
        install_second_contact(&pair);
        for (paths, offer) in exchange_sides(&pair) {
            migration_ready(paths, SCOPE).expect("settled before activation");
            begin_activation(paths, SCOPE, &offer.offer_id, EXCHANGE_NOW + 10)
                .expect("record intent");
            confirm_activation(
                paths,
                SCOPE,
                &offer.offer_id,
                ActivationHealth::Unhealthy,
                EXCHANGE_NOW + 20,
            )
            .expect("roll back");
            assert!(matches!(
                migration_ready(paths, SCOPE),
                Err(KeyManagerError::RecoveryRequired)
            ));
        }
        pair
    }

    fn assert_rollback_retired(
        paths: &TenantPaths,
        offer: &PreparedResult,
        mut expected: Ledger,
        state: ExchangeState,
        attestation: &CompatibilityAttestation,
    ) {
        let reservation = expected.consumed_exchange_ids[&offer.offer_id].clone();
        expected
            .contacts
            .remove(&reservation.contact_name)
            .expect("reversed contact");
        for id in [&offer.offer_id, &reservation.peer_offer_id] {
            let entry = expected
                .consumed_exchange_ids
                .get_mut(id)
                .expect("reservation");
            assert_eq!(entry.state, ExchangeState::Installed.as_str());
            entry.state = state.as_str().to_owned();
        }

        let pending = paths
            .darkirc_dir()
            .join(PENDING_DIR)
            .join(format!("{}.json", offer.offer_id));
        assert!(!pending.exists());
        assert_eq!(
            read_ledger(paths, SCOPE).expect("terminal ledger"),
            expected
        );
        migration_ready(paths, SCOPE).expect("terminal exchange permits migration");
        recover(paths, SCOPE).expect("recover after retirement");
        recover(paths, SCOPE).expect("repeat recovery");
        migration_ready(paths, SCOPE).expect("still settled after recovery");
        export_migration(paths, SCOPE, attestation).expect("export after retirement");
        let bytes = fs::read(paths.darkirc_dir().join(MIGRATION_FILE)).expect("manifest");
        let manifest = parse_migration_manifest(&bytes, attestation).expect("valid export");
        assert_eq!(manifest.ledger, expected);
    }

    #[test]
    fn rolled_back_activation_can_be_cancelled_and_settles_migration() {
        let pair = rolled_back_pair();
        for (paths, offer) in exchange_sides(&pair) {
            let before = read_ledger(paths, SCOPE).expect("rollback ledger");
            let status = resolve_rolled_back_activation(
                paths,
                SCOPE,
                &offer.offer_id,
                RolledBackResolution::Cancelled,
                EXCHANGE_NOW + 30,
            )
            .expect("cancel the rolled-back activation");
            assert_eq!(status.state, ExchangeState::Cancelled.as_str());
            assert_rollback_retired(
                paths,
                offer,
                before,
                ExchangeState::Cancelled,
                &pair.attestation,
            );
        }
    }

    #[test]
    fn rolled_back_record_expires_instead_of_wedging_recovery() {
        let pair = rolled_back_pair();
        for (paths, offer) in exchange_sides(&pair) {
            let before = read_ledger(paths, SCOPE).expect("rollback ledger");
            let workspace = Workspace::open(paths.clone()).expect("workspace");
            expire_pending_locked(&workspace, SCOPE, offer.expires_at - 1).expect("inside window");
            read_pending_secret(&workspace, &offer.offer_id, SCOPE).expect("still retained");
            assert_eq!(read_ledger(paths, SCOPE).expect("retained ledger"), before);
            // The fixture's offer has expired by the time public recovery runs.
            recover(paths, SCOPE).expect("expire abandoned rollback");
            assert_rollback_retired(
                paths,
                offer,
                before,
                ExchangeState::Expired,
                &pair.attestation,
            );
        }
    }

    #[test]
    fn rolled_back_retry_observes_offer_deadline_with_or_without_expiry_first() {
        for offset in [-1, 0, 1] {
            for expire_first in [false, true] {
                let pair = rolled_back_pair();
                for (paths, offer) in exchange_sides(&pair) {
                    let before = read_ledger(paths, SCOPE).expect("rollback ledger");
                    let now = offer.expires_at + offset;
                    if expire_first {
                        let workspace = Workspace::open(paths.clone()).expect("workspace");
                        expire_pending_locked(&workspace, SCOPE, now).expect("run expiry first");
                        let ledger = read_ledger(paths, SCOPE).expect("ledger after expiry pass");
                        assert_eq!(
                            ledger.consumed_exchange_ids[&offer.offer_id].state,
                            if offset < 0 { "Installed" } else { "Expired" }
                        );
                    }
                    let retry = resolve_rolled_back_activation(
                        paths,
                        SCOPE,
                        &offer.offer_id,
                        RolledBackResolution::Retried,
                        now,
                    );
                    if offset < 0 {
                        assert_eq!(retry.expect("retry before expiry").state, "Installed");
                        migration_ready(paths, SCOPE).expect("reinstalled contact is settled");
                    } else {
                        assert!(matches!(retry, Err(KeyManagerError::InvalidExchangeState)));
                        assert_rollback_retired(
                            paths,
                            offer,
                            before,
                            ExchangeState::Expired,
                            &pair.attestation,
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn recovery_finishes_interrupted_rollback_retirement() {
        for (offset, state) in [(-1, ExchangeState::Cancelled), (0, ExchangeState::Expired)] {
            let pair = rolled_back_pair();
            for (paths, offer) in exchange_sides(&pair) {
                let workspace = Workspace::open(paths.clone()).expect("workspace");
                let before = read_ledger(paths, SCOPE).expect("rollback ledger");
                let pending = read_pending_secret(&workspace, &offer.offer_id, SCOPE)
                    .expect("retained exchange");
                let result = resolve_rolled_back_activation(
                    paths,
                    SCOPE,
                    &offer.offer_id,
                    RolledBackResolution::Cancelled,
                    offer.expires_at + offset,
                );
                if state == ExchangeState::Cancelled {
                    result.expect("cancel before expiry");
                } else {
                    assert!(matches!(result, Err(KeyManagerError::InvalidExchangeState)));
                }
                // Recreate the state just after the ledger commit, before unlink.
                replace_pending_secret(&workspace, &pending).expect("restore pending record");
                recover(paths, SCOPE).expect("finish pending removal");
                assert_rollback_retired(paths, offer, before, state, &pair.attestation);
            }
        }
    }

    /// Cancel a rolled-back activation inside its offer window, then recreate the
    /// state a crash leaves behind: the terminal ledger commit has landed and the
    /// pending record has not been unlinked yet.
    fn interrupted_cancellation(paths: &TenantPaths, offer: &PreparedResult) {
        let workspace = Workspace::open(paths.clone()).expect("workspace");
        let pending =
            read_pending_secret(&workspace, &offer.offer_id, SCOPE).expect("retained exchange");
        resolve_rolled_back_activation(
            paths,
            SCOPE,
            &offer.offer_id,
            RolledBackResolution::Cancelled,
            EXCHANGE_NOW + 30,
        )
        .expect("cancel inside the offer window");
        replace_pending_secret(&workspace, &pending).expect("restore pending record");
    }

    // A cancellation commits its terminal reservation and then unlinks the
    // pending record. If the process dies between those two steps, the retained
    // record still carries Stage A's `Installed` name while the ledger already
    // holds the cancelled outcome. The expiry sweep must treat the tombstone as
    // that record's terminal decision and finish the cleanup — at or after the
    // offer's own expiry, which is when the wall-clock sweep actually runs.
    #[test]
    fn interrupted_cancellation_converges_when_the_sweep_runs_after_expiry() {
        let pair = rolled_back_pair();
        for (paths, offer) in exchange_sides(&pair) {
            let before = read_ledger(paths, SCOPE).expect("rollback ledger");
            interrupted_cancellation(paths, offer);
            let workspace = Workspace::open(paths.clone()).expect("workspace");
            for now in [offer.expires_at, offer.expires_at + 1] {
                expire_pending_locked(&workspace, SCOPE, now)
                    .expect("sweep after expiry finishes the cleanup");
            }
            assert_rollback_retired(
                paths,
                offer,
                before,
                ExchangeState::Cancelled,
                &pair.attestation,
            );
        }
    }

    // Every Stage A verb runs the expiry sweep before it does anything else, so
    // none of them may turn an interrupted cancellation into a refusal. A hard
    // `OfferConflict` here would wedge the tenant with no operator remedy,
    // because retry and cancellation both route through the same sweep.
    #[test]
    fn interrupted_cancellation_does_not_wedge_later_verbs_after_expiry() {
        let pair = rolled_back_pair();
        for (paths, offer) in exchange_sides(&pair) {
            interrupted_cancellation(paths, offer);
            let now = offer.expires_at + 1;
            let activation = begin_activation(paths, SCOPE, &offer.offer_id, now);
            assert!(!matches!(activation, Err(KeyManagerError::OfferConflict)));
            migration_ready(paths, SCOPE).expect("settled after the activation attempt");
        }
        let pair = rolled_back_pair();
        for (paths, offer) in exchange_sides(&pair) {
            interrupted_cancellation(paths, offer);
            let now = offer.expires_at + 1;
            let cancelled = cancel_exchange_at(paths, SCOPE, &offer.offer_id, now);
            assert!(!matches!(cancelled, Err(KeyManagerError::OfferConflict)));
            migration_ready(paths, SCOPE).expect("settled after the cancellation attempt");
        }
    }

    #[test]
    fn rolled_back_resolution_preserves_conflicting_reservations() {
        let pair = rolled_back_pair();
        for (paths, offer) in exchange_sides(&pair) {
            let workspace = Workspace::open(paths.clone()).expect("workspace");
            let mut ledger = read_ledger(paths, SCOPE).expect("rollback ledger");
            // This is the initiator's local ID and the responder's peer ID.
            ledger
                .consumed_exchange_ids
                .get_mut(&pair.offer.offer_id)
                .expect("reserved offer")
                .transcript = sha256(b"different transcript");
            replace_file(
                &workspace,
                LEDGER_FILE,
                &ledger_bytes(&ledger).expect("ledger bytes"),
            )
            .expect("store conflict");
            assert!(matches!(
                resolve_rolled_back_activation(
                    paths,
                    SCOPE,
                    &offer.offer_id,
                    RolledBackResolution::Cancelled,
                    EXCHANGE_NOW + 30,
                ),
                Err(KeyManagerError::OfferConflict)
            ));
            assert!(matches!(
                expire_pending_locked(&workspace, SCOPE, offer.expires_at),
                Err(KeyManagerError::OfferConflict)
            ));
            assert_eq!(read_ledger(paths, SCOPE).expect("unchanged ledger"), ledger);
            read_pending_secret(&workspace, &offer.offer_id, SCOPE).expect("pending retained");
        }
    }

    // BJC-3: an interrupted activation must converge at every journal boundary.
    // A crash before the ledger commit leaves the pre-activation state with no
    // snapshot; a crash after it leaves the recorded intent, which recovery
    // must finish rather than strand. Either way the next decision is correct.
    #[test]
    fn interrupted_activation_recovers_and_cleans_up_at_every_boundary() {
        for crash_point in [
            CrashPoint::AfterCandidates,
            CrashPoint::AfterJournal,
            CrashPoint::AfterLedgerRename,
            CrashPoint::AfterLedger,
            CrashPoint::AfterConfigRename,
            CrashPoint::AfterConfig,
        ] {
            // The intent commits with the ledger rename; everything after it
            // must recover into the recorded intent, not the pre-activation
            // state.
            let committed = matches!(
                crash_point,
                CrashPoint::AfterLedgerRename
                    | CrashPoint::AfterLedger
                    | CrashPoint::AfterConfigRename
                    | CrashPoint::AfterConfig
            );
            let (pair, _) = installed_pair();
            let error = begin_activation_with_crash(
                &pair.initiator,
                SCOPE,
                "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
                EXCHANGE_NOW + 10,
                Some(crash_point),
            )
            .expect_err("inject crash during begin_activation");
            assert!(matches!(error, KeyManagerError::CrashInjected));

            let workspace = Workspace::open(pair.initiator.clone()).expect("workspace");
            recover_locked(&workspace, SCOPE)
                .expect("recovery converges after an interrupted begin");
            assert!(
                secure_directory_files(&workspace, TRANSACTIONS_DIR)
                    .expect("transactions directory")
                    .is_empty(),
                "{crash_point:?}: the journal must be retired"
            );
            let snapshots =
                secure_directory_files(&workspace, ROLLBACK_DIR).expect("rollback directory");
            let ledger = parse_ledger(
                &workspace.read_required(LEDGER_FILE).expect("ledger"),
                SCOPE,
            )
            .expect("parse ledger");
            assert_eq!(
                ledger.contacts["bob"].state,
                ExchangeState::Installed.as_str()
            );

            if committed {
                // The intent survives: its snapshot is still referenced, so it
                // must be retained and the contact stays unsettled.
                assert_eq!(
                    snapshots.len(),
                    1,
                    "{crash_point:?}: a committed intent keeps its snapshot"
                );
                assert_ne!(
                    ledger.contacts["bob"].activation_deadline, 0,
                    "{crash_point:?}: a committed intent keeps its deadline"
                );
                assert!(migration_ready(&pair.initiator, SCOPE).is_err());
            } else {
                // Nothing committed, so the snapshot has no owner and recovery
                // must retire it rather than block every later caller.
                assert!(
                    snapshots.is_empty(),
                    "{crash_point:?}: an intent that never committed must leave no snapshot"
                );
                assert_eq!(ledger.contacts["bob"].activation_deadline, 0);
                migration_ready(&pair.initiator, SCOPE)
                    .expect("an interrupted begin leaves settled state");
                begin_activation(
                    &pair.initiator,
                    SCOPE,
                    "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
                    EXCHANGE_NOW + 20,
                )
                .expect("a fresh intent after recovery");
            }

            // The next activation decision still works and settles the contact.
            let (outcome, _) = confirm_activation(
                &pair.initiator,
                SCOPE,
                "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
                ActivationHealth::Healthy,
                EXCHANGE_NOW + 30,
            )
            .expect("activate after recovery");
            assert_eq!(outcome, ActivationOutcome::Activated);
            assert!(
                secure_directory_files(&workspace, ROLLBACK_DIR)
                    .expect("rollback directory")
                    .is_empty(),
                "{crash_point:?}: the resolved decision retires its snapshot"
            );
            migration_ready(&pair.initiator, SCOPE).expect("activated contact is settled");
        }
    }

    // BJC-3: a crash between a committed resolution and its cleanup must not
    // strand the snapshot or the pending record.
    #[test]
    fn interrupted_resolution_recovers_its_cleanup() {
        for (health, expected_state) in [
            (ActivationHealth::Healthy, ExchangeState::LocallyActivated),
            (ActivationHealth::Unhealthy, ExchangeState::RolledBack),
        ] {
            let (pair, _) = installed_pair();
            begin_activation(
                &pair.initiator,
                SCOPE,
                "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
                EXCHANGE_NOW + 10,
            )
            .expect("record intent");
            let error = confirm_activation_with_crash(
                &pair.initiator,
                SCOPE,
                "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
                health,
                None,
                EXCHANGE_NOW + 20,
                Some(CrashPoint::AfterConfig),
            )
            .expect_err("inject crash after the resolving commit");
            assert!(matches!(error, KeyManagerError::CrashInjected));

            let workspace = Workspace::open(pair.initiator.clone()).expect("workspace");
            recover_locked(&workspace, SCOPE).expect("recovery finishes the resolution cleanup");
            assert!(
                secure_directory_files(&workspace, ROLLBACK_DIR)
                    .expect("rollback directory")
                    .is_empty(),
                "{expected_state:?}: the snapshot must be retired by recovery"
            );
            assert!(
                secure_directory_files(&workspace, TRANSACTIONS_DIR)
                    .expect("transactions directory")
                    .is_empty(),
                "{expected_state:?}: the journal must be retired"
            );
            let ledger = parse_ledger(
                &workspace.read_required(LEDGER_FILE).expect("ledger"),
                SCOPE,
            )
            .expect("parse ledger");
            assert_eq!(ledger.contacts["bob"].state, expected_state.as_str());
            assert!(
                workspace
                    .read_optional(&format!(
                        "{PENDING_DIR}/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa.json"
                    ))
                    .expect("read pending")
                    .is_none()
                    == (health == ActivationHealth::Healthy),
                "{expected_state:?}: only a healthy activation retires the record"
            );
        }
    }

    // Build a manifest around an explicit ledger so a test can assert the
    // incoming settlement rule without an export that would refuse it.
    fn migration_manifest(contacts_toml: &str, ledger: Ledger) -> MigrationManifest {
        let ledger_bytes = ledger_bytes(&ledger).expect("ledger bytes");
        MigrationManifest {
            schema: MIGRATION_SCHEMA.to_owned(),
            scope_id: SCOPE.to_owned(),
            generator_profile: MIGRATION_GENERATOR_PROFILE.to_owned(),
            binary_sha256: exchange_attestation().binary_sha256().to_owned(),
            key_format: MIGRATION_KEY_FORMAT.to_owned(),
            source_revision: MIGRATION_SOURCE_REVISION.to_owned(),
            contacts_hash: sha256(contacts_toml.as_bytes()),
            contacts_toml: SecretString::from(contacts_toml.to_owned()),
            ledger_hash: sha256(&ledger_bytes),
            ledger,
        }
    }

    #[test]
    fn pending_exchange_count_and_bytes_are_bounded() {
        let (_temp, paths) = fixture();
        let attestation = exchange_attestation();
        let public = valid_public(35);
        let private = valid_private(36);
        let request = exchange_request(
            &attestation,
            "bob",
            "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
            "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
            &public,
            &private,
        );
        prepare_exchange(&paths, SCOPE, &request).expect("prepare");
        let workspace = Workspace::open(paths).expect("workspace");
        let secret = read_pending_secret(&workspace, request.offer_id, SCOPE).expect("pending");
        let count_limited = PendingInventory {
            entries: (0..MAX_PENDING_EXCHANGES)
                .map(|_| PendingEntry {
                    secret: secret.clone(),
                })
                .collect(),
            total_bytes: 0,
            active_count: MAX_PENDING_EXCHANGES,
            active_bytes: 0,
        };
        assert!(matches!(
            write_new_pending_secret(&workspace, &secret, &count_limited),
            Err(KeyManagerError::PendingLimit)
        ));
        let bytes_limited = PendingInventory {
            entries: Vec::new(),
            total_bytes: MAX_PENDING_TOTAL_BYTES,
            active_count: 0,
            active_bytes: MAX_PENDING_TOTAL_BYTES,
        };
        assert!(matches!(
            write_new_pending_secret(&workspace, &secret, &bytes_limited),
            Err(KeyManagerError::PendingLimit)
        ));
    }

    #[test]
    fn delayed_response_may_outlive_initiator_offer() {
        let (_initiator_temp, initiator) = fixture();
        let (_responder_temp, responder) = fixture();
        let attestation = exchange_attestation();
        let initiator_public = valid_public(41);
        let initiator_private = valid_private(42);
        let mut prepare = exchange_request(
            &attestation,
            "bob",
            "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
            "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
            &initiator_public,
            &initiator_private,
        );
        prepare.expires_at = EXCHANGE_NOW + 600;
        let offer = prepare_exchange(&initiator, SCOPE, &prepare).expect("prepare");

        let responder_public = valid_public(43);
        let responder_private = valid_private(44);
        let initiator_fingerprint =
            PublicFingerprint::from_encoded_public_key(&initiator_public).expect("fingerprint");
        let response = respond_exchange(
            &responder,
            SCOPE,
            offer.public_artifact.as_bytes(),
            &RespondExchange {
                contact_name: "alice",
                offer_id: "cccccccccccccccccccccccccccccccc",
                contact_id: "dddddddddddddddddddddddddddddddd",
                local_public: &responder_public,
                local_private: &responder_private,
                initiator_offer_id: "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
                expected_initiator_fingerprint: &initiator_fingerprint,
                label: None,
                created_at: EXCHANGE_NOW + 1,
                expires_at: EXCHANGE_NOW + DEFAULT_OFFER_TTL_SECONDS,
                now: EXCHANGE_NOW + 1,
                attestation: &attestation,
            },
        )
        .expect("delayed response");
        assert_eq!(
            response.expires_at,
            EXCHANGE_NOW + DEFAULT_OFFER_TTL_SECONDS
        );

        let responder_fingerprint =
            PublicFingerprint::from_encoded_public_key(&responder_public).expect("fingerprint");
        complete_exchange(
            &initiator,
            SCOPE,
            response.public_artifact.as_bytes(),
            &CompleteExchange {
                exchange_id: "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
                contact_name: "bob",
                expected_peer_fingerprint: &responder_fingerprint,
                defer_apply: true,
                now: EXCHANGE_NOW + 2,
                attestation: &attestation,
            },
        )
        .expect("complete initiator while offer is live");
        complete_exchange(
            &responder,
            SCOPE,
            offer.public_artifact.as_bytes(),
            &CompleteExchange {
                exchange_id: "cccccccccccccccccccccccccccccccc",
                contact_name: "alice",
                expected_peer_fingerprint: &initiator_fingerprint,
                defer_apply: true,
                now: EXCHANGE_NOW + 2,
                attestation: &attestation,
            },
        )
        .expect("complete responder while both artifacts are live");
    }

    #[test]
    fn recovery_promotes_valid_first_create_pending_candidate() {
        let (_temp, paths) = fixture();
        let attestation = exchange_attestation();
        let public = valid_public(47);
        let private = valid_private(48);
        let request = exchange_request(
            &attestation,
            "bob",
            "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
            "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
            &public,
            &private,
        );
        prepare_exchange(&paths, SCOPE, &request).expect("prepare");
        let workspace = Workspace::open(paths.clone()).expect("workspace");
        let final_path = format!("{PENDING_DIR}/{}.json", request.offer_id);
        let candidate_path = format!("{final_path}.next");
        workspace
            .rename(&final_path, &candidate_path)
            .expect("simulate crash before pending promotion");

        assert!(matches!(
            pending_inventory(&workspace, SCOPE),
            Err(KeyManagerError::RecoveryRequired)
        ));
        recover_locked(&workspace, SCOPE).expect("promote pending candidate");

        assert!(paths.darkirc_dir().join(&final_path).exists());
        assert!(!paths.darkirc_dir().join(&candidate_path).exists());
        let inventory = pending_inventory(&workspace, SCOPE).expect("settled inventory");
        assert_eq!(inventory.entries.len(), 1);
        assert_eq!(inventory.entries[0].secret.offer_id, request.offer_id);
    }

    #[test]
    fn recovery_discards_only_scope_bound_pending_candidate() {
        let (_temp, paths) = fixture();
        let attestation = exchange_attestation();
        let public = valid_public(45);
        let private = valid_private(46);
        let request = exchange_request(
            &attestation,
            "bob",
            "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
            "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
            &public,
            &private,
        );
        prepare_exchange(&paths, SCOPE, &request).expect("prepare");
        let workspace = Workspace::open(paths.clone()).expect("workspace");
        let pending = read_pending_secret(&workspace, request.offer_id, SCOPE).expect("pending");
        let candidate_path = format!("{PENDING_DIR}/{}.json.next", request.offer_id);
        workspace
            .write_new(
                &candidate_path,
                &pending_secret_bytes(&pending).expect("candidate bytes"),
            )
            .expect("stranded candidate");
        assert!(matches!(
            pending_inventory(&workspace, SCOPE),
            Err(KeyManagerError::RecoveryRequired)
        ));

        recover_locked(&workspace, SCOPE).expect("recover candidate");
        assert_eq!(
            pending_inventory(&workspace, SCOPE)
                .expect("settled inventory")
                .entries
                .len(),
            1
        );

        let mut foreign = pending;
        foreign.scope_id = "11112222333344445555666677778899".to_owned();
        workspace
            .write_new(
                &candidate_path,
                &pending_secret_bytes(&foreign).expect("foreign bytes"),
            )
            .expect("foreign candidate");
        assert!(matches!(
            recover_locked(&workspace, SCOPE),
            Err(KeyManagerError::RecoveryRequired)
        ));
        assert!(paths.darkirc_dir().join(candidate_path).exists());
    }

    #[test]
    fn stage_a_responder_cancel_tombstones_peer_offer() {
        let pair = prepared_pair();
        cancel_exchange_at(
            &pair.responder,
            SCOPE,
            "cccccccccccccccccccccccccccccccc",
            EXCHANGE_NOW + 1,
        )
        .expect("cancel response");
        let ledger = read_ledger(&pair.responder, SCOPE).expect("ledger");
        assert_eq!(
            ledger.consumed_exchange_ids["aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"].state,
            "Cancelled"
        );
        assert_eq!(
            ledger.consumed_exchange_ids["cccccccccccccccccccccccccccccccc"].state,
            "Cancelled"
        );
    }

    // BJG-1: the terminal ledger update commits before the pending file is
    // removed, so a crash in that window leaves a record that still carries
    // Stage A's `Installed` name. Inspection must report the committed decision
    // instead, or an operator reads a settled exchange as one still awaiting
    // activation.
    #[test]
    fn inspection_reports_the_committed_terminal_state_before_cleanup() {
        for (offset, state) in [(-1, ExchangeState::Cancelled), (0, ExchangeState::Expired)] {
            let pair = rolled_back_pair();
            for (paths, offer) in exchange_sides(&pair) {
                let workspace = Workspace::open(paths.clone()).expect("workspace");
                let retained = read_pending_secret(&workspace, &offer.offer_id, SCOPE)
                    .expect("retained exchange");
                let result = resolve_rolled_back_activation(
                    paths,
                    SCOPE,
                    &offer.offer_id,
                    RolledBackResolution::Cancelled,
                    offer.expires_at + offset,
                );
                if state == ExchangeState::Cancelled {
                    result.expect("cancel before expiry");
                } else {
                    assert!(matches!(result, Err(KeyManagerError::InvalidExchangeState)));
                }
                // Recreate the state just after the terminal ledger commit, before
                // the pending file is unlinked.
                replace_pending_secret(&workspace, &retained).expect("restore pending record");

                let exchanges = inspect_exchanges(paths, SCOPE).expect("inspect retained record");
                let status = exchanges
                    .iter()
                    .find(|entry| entry.offer_id == offer.offer_id)
                    .expect("retained exchange is still listed");
                assert_eq!(status.state, state.as_str());

                // The sweep still owns the cleanup, so migration stays blocked
                // until recovery removes the stale record.
                assert!(migration_ready(paths, SCOPE).is_err());
                recover(paths, SCOPE).expect("finish pending removal");
                migration_ready(paths, SCOPE).expect("settled after cleanup");
            }
        }
    }

    // WI#1276: cancelling a rolled-back activation retires the contact and
    // rewrites BOTH reservations to `Cancelled` before the pending record is
    // unlinked. A crash in that window — or any path that restores the record —
    // leaves a retained `Installed` secret whose tombstones are already terminal,
    // and the wall-clock sweep then runs at or after offer expiry.
    //
    // The retained record must settle rather than wedge: the committed terminal
    // tombstone is authoritative over the record's Stage A state name, so recovery
    // removes the stale file and every Stage A verb converges. These lock in the
    // exact shape the cancellation arm produces, for both roles and every verb.
    fn cancelled_wedge_shape(
        paths: &TenantPaths,
        offer: &PreparedResult,
    ) -> (Workspace, SecretExchange, Ledger) {
        let workspace = Workspace::open(paths.clone()).expect("workspace");
        let retained =
            read_pending_secret(&workspace, &offer.offer_id, SCOPE).expect("retained exchange");
        let before = read_ledger(paths, SCOPE).expect("rollback ledger");
        resolve_rolled_back_activation(
            paths,
            SCOPE,
            &offer.offer_id,
            RolledBackResolution::Cancelled,
            EXCHANGE_NOW + 30,
        )
        .expect("cancel the rolled-back activation");
        // Recreate the state just after the terminal ledger commit, before unlink.
        replace_pending_secret(&workspace, &retained).expect("restore pending record");

        let ledger = read_ledger(paths, SCOPE).expect("terminal ledger");
        let tombstone = &ledger.consumed_exchange_ids[&offer.offer_id];
        assert_eq!(tombstone.state, ExchangeState::Cancelled.as_str());
        assert!(!ledger.contacts.contains_key(&retained.contact_name));
        assert_eq!(retained.state, ExchangeState::Installed.as_str());
        assert!(!tombstone.peer_offer_id.is_empty());
        (workspace, retained, before)
    }

    /// The cancelled record itself must be gone once a verb has swept it.
    fn assert_record_settled(paths: &TenantPaths, offer: &PreparedResult) {
        assert!(
            !paths
                .darkirc_dir()
                .join(PENDING_DIR)
                .join(format!("{}.json", offer.offer_id))
                .exists()
        );
    }

    #[test]
    fn cancelled_rolled_back_activation_settles_at_offer_expiry() {
        let pair = rolled_back_pair();
        for (paths, offer) in exchange_sides(&pair) {
            let (_workspace, _retained, before) = cancelled_wedge_shape(paths, offer);

            // Wall-clock public recovery: this fixture's offer window is in the
            // past, so the sweep runs at or after expiry — past the point the
            // pre-expiry short-circuit would have covered.
            recover(paths, SCOPE).expect("recover converges on the cancelled shape");
            assert_record_settled(paths, offer);
            migration_ready(paths, SCOPE).expect("settled after recovery");
            assert_rollback_retired(
                paths,
                offer,
                before,
                ExchangeState::Cancelled,
                &pair.attestation,
            );
        }
    }

    // Row 3 of the WI#1276 verification table: no Stage A verb may return a bare
    // `OfferConflict` forever against the retained cancelled shape. Every verb
    // runs the expiry pass first, so each must converge or settle the record.
    // A fresh pair per case, because the first sweep settles the record.
    //
    // `prepare_exchange` and `respond_exchange` deliberately open a new live
    // exchange, which keeps migration gated on its own merits; only the cancelled
    // record's removal and the absence of `OfferConflict` are asserted there.
    #[test]
    fn cancelled_rolled_back_activation_does_not_wedge_any_stage_a_verb() {
        fn wedged<R>(
            side: usize,
            run: impl FnOnce(&PairFixture, &TenantPaths, &PreparedResult) -> R,
        ) -> R {
            let pair = rolled_back_pair();
            let (paths, offer) = exchange_sides(&pair)[side];
            let _ = cancelled_wedge_shape(paths, offer);
            run(&pair, paths, offer)
        }

        for side in 0..2 {
            wedged(side, |_pair, paths, offer| {
                let workspace = Workspace::open(paths.clone()).expect("workspace");
                let swept = expire_pending_locked(&workspace, SCOPE, offer.expires_at + 100);
                assert!(!matches!(swept, Err(KeyManagerError::OfferConflict)));
                assert_record_settled(paths, offer);
                migration_ready(paths, SCOPE).expect("settled after the sweep");
            });

            wedged(side, |_pair, paths, offer| {
                let recovered = recover(paths, SCOPE);
                assert!(!matches!(recovered, Err(KeyManagerError::OfferConflict)));
                assert_record_settled(paths, offer);
                migration_ready(paths, SCOPE).expect("settled after recovery");
            });

            wedged(side, |_pair, paths, offer| {
                let now = offer.expires_at + 100;
                let cancelled = cancel_exchange_at(paths, SCOPE, &offer.offer_id, now);
                assert!(!matches!(cancelled, Err(KeyManagerError::OfferConflict)));
                assert_record_settled(paths, offer);
                migration_ready(paths, SCOPE).expect("settled after cancellation");
            });

            wedged(side, |_pair, paths, offer| {
                let now = offer.expires_at + 100;
                let activated = begin_activation(paths, SCOPE, &offer.offer_id, now);
                assert!(!matches!(activated, Err(KeyManagerError::OfferConflict)));
                assert_record_settled(paths, offer);
                migration_ready(paths, SCOPE).expect("settled after the activation attempt");
            });

            wedged(side, |pair, paths, offer| {
                let now = offer.expires_at + 100;
                let workspace = Workspace::open(paths.clone()).expect("workspace");
                let retained =
                    read_pending_secret(&workspace, &offer.offer_id, SCOPE).expect("retained");
                let peer = retained.peer_artifact.as_deref().expect("peer artifact");
                let peer_fingerprint =
                    PublicFingerprint::from_encoded_public_key(&pair.initiator_public)
                        .expect("initiator fingerprint");
                let completed = complete_exchange(
                    paths,
                    SCOPE,
                    peer.as_bytes(),
                    &CompleteExchange {
                        exchange_id: &offer.offer_id,
                        contact_name: &retained.contact_name,
                        expected_peer_fingerprint: &peer_fingerprint,
                        defer_apply: true,
                        now,
                        attestation: &pair.attestation,
                    },
                );
                assert!(!matches!(completed, Err(KeyManagerError::OfferConflict)));
                assert_record_settled(paths, offer);
                migration_ready(paths, SCOPE).expect("settled after completion");
            });

            wedged(side, |_pair, paths, offer| {
                let now = offer.expires_at + 100;
                let attestation = exchange_attestation();
                let public = valid_public(31);
                let private = valid_private(32);
                let mut prepare = exchange_request(
                    &attestation,
                    "zed",
                    "99999999999999999999999999999999",
                    "88888888888888888888888888888888",
                    &public,
                    &private,
                );
                prepare.created_at = now;
                prepare.now = now;
                prepare.expires_at = now + DEFAULT_OFFER_TTL_SECONDS;
                let prepared = prepare_exchange(paths, SCOPE, &prepare);
                assert!(!matches!(prepared, Err(KeyManagerError::OfferConflict)));
                assert_record_settled(paths, offer);
            });

            // The responder verb validates its peer offer against `now` before it
            // reaches the sweep, so the driving offer must still be live at a
            // `now` that is already past the cancelled record's expiry.
            wedged(side, |_pair, paths, offer| {
                let now = offer.expires_at + 100;
                let (_peer_temp, peer_paths) = fixture();
                let attestation = exchange_attestation();
                let peer_public = valid_public(41);
                let peer_private = valid_private(42);
                let mut peer_prepare = exchange_request(
                    &attestation,
                    "quux",
                    "55555555555555555555555555555555",
                    "66666666666666666666666666666666",
                    &peer_public,
                    &peer_private,
                );
                peer_prepare.created_at = now;
                peer_prepare.now = now;
                peer_prepare.expires_at = now + DEFAULT_OFFER_TTL_SECONDS;
                let peer_offer =
                    prepare_exchange(&peer_paths, SCOPE, &peer_prepare).expect("live peer offer");

                let public = valid_public(31);
                let private = valid_private(32);
                let responded = respond_exchange(
                    paths,
                    SCOPE,
                    peer_offer.public_artifact.as_bytes(),
                    &RespondExchange {
                        contact_name: "zed",
                        offer_id: "99999999999999999999999999999999",
                        contact_id: "88888888888888888888888888888888",
                        local_public: &public,
                        local_private: &private,
                        initiator_offer_id: &peer_offer.offer_id,
                        expected_initiator_fingerprint: &PublicFingerprint::parse(
                            &peer_offer.public_fingerprint,
                        )
                        .expect("peer fingerprint"),
                        label: None,
                        created_at: now,
                        expires_at: now + DEFAULT_OFFER_TTL_SECONDS,
                        now,
                        attestation: &attestation,
                    },
                );
                assert!(!matches!(responded, Err(KeyManagerError::OfferConflict)));
                assert_record_settled(paths, offer);
            });
        }
    }

    #[test]
    fn cancelled_rolled_back_activation_keeps_both_reservations_terminal() {
        let pair = rolled_back_pair();
        for (paths, offer) in exchange_sides(&pair) {
            let (_workspace, retained, _before) = cancelled_wedge_shape(paths, offer);
            let ledger = read_ledger(paths, SCOPE).expect("terminal ledger");
            let local = &ledger.consumed_exchange_ids[&offer.offer_id];

            // The retained record's binding fields must still equal the committed
            // terminal decision on BOTH reservations, so the terminal tombstone —
            // not the record's Stage A state name — is what recovery trusts.
            for id in [&local.local_offer_id, &local.peer_offer_id] {
                let tombstone = &ledger.consumed_exchange_ids[id];
                assert_eq!(tombstone.state, ExchangeState::Cancelled.as_str());
                assert_eq!(tombstone, local);
                assert_eq!(tombstone.contact_id, retained.contact_id);
                assert_eq!(tombstone.contact_name, retained.contact_name);
                assert_eq!(tombstone.created_at, retained.created_at);
                assert_eq!(tombstone.expires_at, retained.expires_at);
                assert_eq!(
                    tombstone.transcript,
                    retained.transcript.clone().unwrap_or_default()
                );
                assert_eq!(
                    tombstone.peer_fingerprint,
                    retained.peer_fingerprint.clone().unwrap_or_default()
                );
                assert!(
                    terminal_reservation_matches(&retained, &ledger, tombstone)
                        .expect("terminal match")
                );
            }
        }
    }

    /// The digest the loaded-configuration gate compares against.
    ///
    /// It must track the configuration this manager reads, and it must refuse a
    /// configuration this module would not accept, so two readers can never
    /// agree on a digest of bytes neither would take.
    #[test]
    fn active_config_digest_tracks_the_active_configuration() {
        let (_temp, paths) = fixture();
        write_config(&paths, "irc_listen = \"tcp://127.0.0.1:21001\"\n");

        let first = active_config_digest(&paths, SCOPE).expect("first digest");
        assert_eq!(first, sha256(b"irc_listen = \"tcp://127.0.0.1:21001\"\n"));
        assert_eq!(
            active_config_digest(&paths, SCOPE).expect("stable digest"),
            first
        );

        write_config(&paths, "irc_listen = \"tcp://127.0.0.1:21002\"\n");
        assert_ne!(
            active_config_digest(&paths, SCOPE).expect("changed digest"),
            first
        );

        write_config(&paths, "this is not toml");
        assert!(matches!(
            active_config_digest(&paths, SCOPE),
            Err(KeyManagerError::InvalidToml)
        ));
        assert!(matches!(
            active_config_digest(&paths, "not-a-scope"),
            Err(KeyManagerError::InvalidScope)
        ));
    }

    /// BJR-1: an activation intent holds its own rollback snapshot, so the
    /// settlement read refuses the very configuration a healthy confirmation has
    /// to compare against. The intent-scoped read validates that intent instead
    /// and still refuses every unrelated recovery file.
    #[test]
    fn activation_config_digest_reads_through_its_own_intent_only() {
        const EXCHANGE: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
        let (pair, _) = installed_pair();
        let workspace = Workspace::open(pair.initiator.clone()).expect("workspace");

        // Before the intent there is no rollback file, so the settlement read
        // works and the intent-scoped read has no intent to validate.
        let settled = active_config_digest(&pair.initiator, SCOPE).expect("settled digest");
        assert!(matches!(
            activation_config_digest(&pair.initiator, SCOPE, EXCHANGE),
            Err(KeyManagerError::InvalidExchangeState)
        ));

        let intent =
            begin_activation(&pair.initiator, SCOPE, EXCHANGE, EXCHANGE_NOW + 10).expect("intent");
        let active = workspace.read_required(CONFIG_FILE).expect("config bytes");

        // The settlement read now refuses the window its own intent opened.
        assert!(matches!(
            active_config_digest(&pair.initiator, SCOPE),
            Err(KeyManagerError::RecoveryRequired)
        ));
        // The intent-scoped read validates the recorded intent and its expected
        // rollback snapshot, and reports the same unchanged active bytes the
        // settlement read saw before the intent opened.
        assert_eq!(
            activation_config_digest(&pair.initiator, SCOPE, EXCHANGE).expect("intent digest"),
            sha256(&active)
        );
        assert_eq!(settled, sha256(&active));

        // An unrelated recovery file must still fail safely.
        let unrelated = format!("{ROLLBACK_DIR}/{}.toml", "b".repeat(32));
        workspace
            .write_new(&unrelated, b"irc_listen = \"tcp://127.0.0.1:21009\"\n")
            .expect("unrelated rollback file");
        assert!(matches!(
            activation_config_digest(&pair.initiator, SCOPE, EXCHANGE),
            Err(KeyManagerError::RecoveryRequired)
        ));
        workspace
            .remove_if_present(&unrelated)
            .expect("remove unrelated rollback file");

        // A snapshot that no longer matches the recorded hash fails closed.
        let unfinished = format!("{TRANSACTIONS_DIR}/{}.toml", "c".repeat(32));
        workspace
            .write_new(&unfinished, b"unfinished")
            .expect("unfinished transaction");
        assert!(matches!(
            activation_config_digest(&pair.initiator, SCOPE, EXCHANGE),
            Err(KeyManagerError::RecoveryRequired)
        ));
        workspace
            .remove_if_present(&unfinished)
            .expect("remove unfinished transaction");

        // A foreign exchange has no pending record here, so the intent-scoped
        // read refuses with the module's existing missing-record error rather
        // than reading the active configuration for a record it cannot validate.
        assert!(matches!(
            activation_config_digest(&pair.initiator, SCOPE, &"d".repeat(32)),
            Err(KeyManagerError::InvalidLedger)
        ));

        // The healthy path really runs end to end on the real pending state:
        // Installed -> activate -> healthy confirm -> LocallyActivated.
        let loaded = activation_config_digest(&pair.initiator, SCOPE, EXCHANGE).expect("loaded");
        let (outcome, status) = confirm_activation_verified(
            &pair.initiator,
            SCOPE,
            EXCHANGE,
            ActivationHealth::Healthy,
            &loaded,
            EXCHANGE_NOW + 20,
        )
        .expect("confirm healthy activation");
        assert_eq!(outcome, ActivationOutcome::Activated);
        assert_eq!(status.state, ExchangeState::LocallyActivated.as_str());
        assert_eq!(
            active_config_digest(&pair.initiator, SCOPE).expect("settled again"),
            sha256(&active)
        );
        assert_eq!(intent.config_sha256, settled);
    }

    #[test]
    fn restart_evidence_cannot_cross_intents_or_extend_the_activation_window() {
        const EXCHANGE: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
        let (pair, _) = installed_pair();
        let paths = &pair.initiator;
        let intent = begin_activation(paths, SCOPE, EXCHANGE, EXCHANGE_NOW + 10).expect("intent");
        let loaded = || LoadedActivation {
            transaction_id: &intent.transaction_id,
            activation_deadline: intent.activation_deadline,
            config_sha256: &intent.config_sha256,
        };
        for stale in [
            LoadedActivation {
                transaction_id: "wrong transaction",
                ..loaded()
            },
            LoadedActivation {
                activation_deadline: intent.activation_deadline + 1,
                ..loaded()
            },
            LoadedActivation {
                config_sha256: "wrong digest",
                ..loaded()
            },
        ] {
            assert!(matches!(
                confirm_restarted_activation(paths, SCOPE, EXCHANGE, stale, EXCHANGE_NOW + 20),
                Err(KeyManagerError::ActivationFailed)
            ));
        }
        let (outcome, _) =
            confirm_restarted_activation(paths, SCOPE, EXCHANGE, loaded(), EXCHANGE_NOW + 20)
                .expect("original intent still confirmable");
        assert_eq!(outcome, ActivationOutcome::Activated);
    }

    #[test]
    fn verified_unhealthy_confirmation_needs_no_loaded_config_digest() {
        const EXCHANGE: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
        let (pair, _) = installed_pair();
        begin_activation(&pair.initiator, SCOPE, EXCHANGE, EXCHANGE_NOW + 10).expect("intent");
        let (outcome, status) = confirm_activation_verified(
            &pair.initiator,
            SCOPE,
            EXCHANGE,
            ActivationHealth::Unhealthy,
            "",
            EXCHANGE_NOW + 20,
        )
        .expect("an unhealthy verdict needs no digest");
        assert_eq!(outcome, ActivationOutcome::RolledBack);
        assert_eq!(status.state, ExchangeState::RolledBack.as_str());
    }

    /// BJR-1: the digest is rechecked under the confirmation lock, so a healthy
    /// verdict whose evidence no longer matches commits nothing at all — the
    /// intent stays exactly as it was and the operator keeps every choice.
    #[test]
    fn healthy_confirmation_rechecks_the_digest_under_its_own_lock() {
        const EXCHANGE: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
        let (pair, _) = installed_pair();
        let workspace = Workspace::open(pair.initiator.clone()).expect("workspace");
        begin_activation(&pair.initiator, SCOPE, EXCHANGE, EXCHANGE_NOW + 10).expect("intent");

        let stale = activation_config_digest(&pair.initiator, SCOPE, EXCHANGE).expect("digest");
        // The active bytes move after the caller read them, without touching the
        // contact, so the rollback this test needs later still has a ledger to
        // agree with.
        let mut mutated = workspace
            .read_required(CONFIG_FILE)
            .expect("config bytes")
            .to_vec();
        mutated.extend_from_slice(b"# recheck\n");
        write_config(
            &pair.initiator,
            &String::from_utf8(mutated).expect("utf-8 config"),
        );

        assert!(matches!(
            confirm_activation_verified(
                &pair.initiator,
                SCOPE,
                EXCHANGE,
                ActivationHealth::Healthy,
                &stale,
                EXCHANGE_NOW + 20,
            ),
            Err(KeyManagerError::ActivationFailed)
        ));
        // Nothing was committed: the intent still holds its snapshot, so the
        // rollback decision is still available.
        assert!(matches!(
            active_config_digest(&pair.initiator, SCOPE),
            Err(KeyManagerError::RecoveryRequired)
        ));

        // The plain library call still trusts its caller and settles the intent;
        // only the operator entry point carries and rechecks the evidence.
        let (outcome, _) = confirm_activation(
            &pair.initiator,
            SCOPE,
            EXCHANGE,
            ActivationHealth::Healthy,
            EXCHANGE_NOW + 20,
        )
        .expect("library confirmation");
        assert_eq!(outcome, ActivationOutcome::Activated);

        // The refused attempt committed nothing, so the contact reached
        // `LocallyActivated` only through the plain library call.
        let ledger_bytes = workspace
            .read_optional(LEDGER_FILE)
            .expect("ledger bytes")
            .expect("ledger present");
        let ledger = parse_ledger(&ledger_bytes, SCOPE).expect("ledger");
        assert_eq!(
            ledger.contacts["bob"].state,
            ExchangeState::LocallyActivated.as_str()
        );
    }

    // ── Stage C: peer verification ─────────────────────────────────────────
    //
    // Every test drives a contact that already passed Stage B, because Stage C
    // must never be reachable from a contact that only reached `Installed`.

    const VERIFY_CONTACT: &str = "bob";

    /// A contact that completed Stage A and passed a healthy Stage B activation.
    fn activated_pair() -> (PairFixture, String) {
        let (pair, peer_fingerprint) = installed_pair();
        begin_activation(&pair.initiator, SCOPE, EXCHANGE_ID, EXCHANGE_NOW + 10)
            .expect("record activation intent");
        let (outcome, _) = confirm_activation(
            &pair.initiator,
            SCOPE,
            EXCHANGE_ID,
            ActivationHealth::Healthy,
            EXCHANGE_NOW + 20,
        )
        .expect("healthy confirmation");
        assert_eq!(outcome, ActivationOutcome::Activated);
        (pair, peer_fingerprint)
    }

    const EXCHANGE_ID: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";

    /// An attestation answering one recorded intent.
    fn bound_attestation(intent: &VerificationIntent, now: i64) -> RoundTripAttestation {
        RoundTripAttestation {
            schema: ROUNDTRIP_SCHEMA.to_owned(),
            challenge: intent.challenge.clone(),
            transcript: intent.transcript.clone(),
            peer_fingerprint: intent.peer_fingerprint.clone(),
            contact_id: intent.contact_id.clone(),
            generation: intent.generation,
            outbound_decrypted: true,
            inbound_decrypted: true,
            observed_at: now,
        }
    }

    fn ledger_of(paths: &TenantPaths) -> Ledger {
        let workspace = Workspace::open_read_only(paths.clone()).expect("workspace");
        parse_ledger(
            &workspace.read_required(LEDGER_FILE).expect("ledger bytes"),
            SCOPE,
        )
        .expect("ledger")
    }

    // Stage C is only reachable from Stage B's terminal state, and only one
    // intent may be open per tenant.
    #[test]
    fn verification_requires_a_locally_activated_contact() {
        let (pair, _) = installed_pair();
        assert!(matches!(
            begin_verification(&pair.initiator, SCOPE, VERIFY_CONTACT, EXCHANGE_NOW + 30),
            Err(KeyManagerError::InvalidExchangeState)
        ));
    }

    // The happy path: an attested bidirectional round trip promotes the contact
    // to `PeerVerified`, retires the bounded snapshot, and settles the contact
    // for migration.
    #[test]
    fn attested_round_trip_promotes_to_peer_verified() {
        let (pair, peer_fingerprint) = activated_pair();
        let intent = begin_verification(&pair.initiator, SCOPE, VERIFY_CONTACT, EXCHANGE_NOW + 30)
            .expect("record verification intent");
        assert_eq!(intent.peer_fingerprint, peer_fingerprint);
        assert!(valid_hash(&intent.challenge));
        assert!(valid_hash(&intent.transcript));

        let attestation = bound_attestation(&intent, EXCHANGE_NOW + 40);
        let (outcome, status) = confirm_verification(
            &pair.initiator,
            SCOPE,
            VERIFY_CONTACT,
            RoundTripOutcome::Verified,
            Some(&attestation),
            EXCHANGE_NOW + 40,
        )
        .expect("verified confirmation");
        assert_eq!(outcome, VerificationOutcome::PeerVerified);
        assert_eq!(status.state, ExchangeState::PeerVerified.as_str());

        let ledger = ledger_of(&pair.initiator);
        let contact = &ledger.contacts[VERIFY_CONTACT];
        assert_eq!(contact.state, ExchangeState::PeerVerified.as_str());
        // A settled contact carries no stage column at all.
        assert_eq!(contact.activation_deadline, 0);
        assert!(contact.rollback_tx_id.is_empty());
        assert!(contact.rollback_contact_toml_hash.is_empty());
        let workspace = Workspace::open_read_only(pair.initiator.clone()).expect("workspace");
        assert!(
            secure_directory_files(&workspace, ROLLBACK_DIR)
                .expect("rollback directory")
                .is_empty()
        );
        // The contact is settled, so it may travel in a bundle.
        migration_ready(&pair.initiator, SCOPE).expect("verified contact is settled");
    }

    // An attestation that answers a different challenge, names another
    // transcript, another peer, or an earlier generation must be refused, and a
    // refusal must commit nothing at all.
    #[test]
    fn unbound_attestations_are_refused_without_committing() {
        let (pair, _) = activated_pair();
        let intent = begin_verification(&pair.initiator, SCOPE, VERIFY_CONTACT, EXCHANGE_NOW + 30)
            .expect("record verification intent");
        let good = bound_attestation(&intent, EXCHANGE_NOW + 40);

        let mut wrong_challenge = good.clone();
        wrong_challenge.challenge = format!("sha256:{}", "0".repeat(64));
        let mut wrong_transcript = good.clone();
        wrong_transcript.transcript = format!("sha256:{}", "1".repeat(64));
        let mut wrong_peer = good.clone();
        wrong_peer.peer_fingerprint = format!("sha256:{}", "2".repeat(64));
        let mut wrong_contact = good.clone();
        wrong_contact.contact_id = "ffffffffffffffffffffffffffffffff".to_owned();
        let mut wrong_generation = good.clone();
        wrong_generation.generation = intent.generation + 1;
        let mut outbound_only = good.clone();
        outbound_only.inbound_decrypted = false;
        let mut inbound_only = good.clone();
        inbound_only.outbound_decrypted = false;
        let mut wrong_schema = good.clone();
        wrong_schema.schema = "lunarwing.darkirc.roundtrip.v2".to_owned();
        let mut observed_too_early = good.clone();
        observed_too_early.observed_at = intent.opened_at - 1;

        for (name, attestation) in [
            ("challenge", wrong_challenge),
            ("transcript", wrong_transcript),
            ("peer", wrong_peer),
            ("contact", wrong_contact),
            ("generation", wrong_generation),
            ("outbound only", outbound_only),
            ("inbound only", inbound_only),
            ("schema", wrong_schema),
            ("observed before the intent", observed_too_early),
        ] {
            assert!(
                matches!(
                    confirm_verification(
                        &pair.initiator,
                        SCOPE,
                        VERIFY_CONTACT,
                        RoundTripOutcome::Verified,
                        Some(&attestation),
                        EXCHANGE_NOW + 40,
                    ),
                    Err(KeyManagerError::InvalidRoundTrip)
                ),
                "{name} must be refused"
            );
        }
        // A verified verdict with no attestation at all is refused too.
        assert!(matches!(
            confirm_verification(
                &pair.initiator,
                SCOPE,
                VERIFY_CONTACT,
                RoundTripOutcome::Verified,
                None,
                EXCHANGE_NOW + 40,
            ),
            Err(KeyManagerError::InvalidRoundTrip)
        ));

        // Nothing was committed: the intent is still open and still recoverable.
        let ledger = ledger_of(&pair.initiator);
        assert_eq!(
            ledger.contacts[VERIFY_CONTACT].state,
            ExchangeState::LocallyActivated.as_str()
        );
        assert_eq!(
            ledger.contacts[VERIFY_CONTACT].rollback_tx_id,
            intent.transaction_id
        );
    }

    // A failed round trip records the failure without settling the contact and
    // without touching the configuration, and only an explicit retirement
    // removes it.
    #[test]
    fn failed_round_trip_keeps_the_contact_unsettled_until_retired() {
        let (pair, _) = activated_pair();
        let intent = begin_verification(&pair.initiator, SCOPE, VERIFY_CONTACT, EXCHANGE_NOW + 30)
            .expect("record verification intent");
        let before = ledger_of(&pair.initiator);

        let (outcome, status) = confirm_verification(
            &pair.initiator,
            SCOPE,
            VERIFY_CONTACT,
            RoundTripOutcome::Failed,
            None,
            EXCHANGE_NOW + 40,
        )
        .expect("failed confirmation");
        assert_eq!(outcome, VerificationOutcome::Failed);
        assert_eq!(status.state, ExchangeState::VerificationFailed.as_str());

        let ledger = ledger_of(&pair.initiator);
        let contact = &ledger.contacts[VERIFY_CONTACT];
        assert_eq!(contact.state, ExchangeState::VerificationFailed.as_str());
        // The snapshot is retained so the operator's retirement is verifiable.
        assert_eq!(contact.rollback_tx_id, intent.transaction_id);
        assert_eq!(contact.activation_deadline, intent.verification_deadline);
        // The contact was never removed, so the configuration still agrees.
        assert_eq!(ledger.contacts.len(), before.contacts.len());
        // An unfinished decision blocks migration.
        assert!(migration_ready(&pair.initiator, SCOPE).is_err());

        let (outcome, status) =
            retire_verification(&pair.initiator, SCOPE, VERIFY_CONTACT, EXCHANGE_NOW + 50)
                .expect("retire failed verification");
        assert_eq!(outcome, VerificationOutcome::Retired);
        assert_eq!(status.state, ExchangeState::Cancelled.as_str());

        let ledger = ledger_of(&pair.initiator);
        assert!(!ledger.contacts.contains_key(VERIFY_CONTACT));
        // Both offer IDs now record the terminal outcome, so the retired
        // exchange can never be replayed into a fresh contact.
        for offer_id in [EXCHANGE_ID, "cccccccccccccccccccccccccccccccc"] {
            assert_eq!(
                ledger.consumed_exchange_ids[offer_id].state,
                ExchangeState::Cancelled.as_str(),
                "{offer_id} must record the terminal outcome"
            );
        }
        let workspace = Workspace::open_read_only(pair.initiator.clone()).expect("workspace");
        assert!(
            secure_directory_files(&workspace, ROLLBACK_DIR)
                .expect("rollback directory")
                .is_empty()
        );
    }

    // A late verdict never promotes. It resolves to the overdue state, keeps the
    // snapshot, and only an explicit retirement removes the contact.
    #[test]
    fn overdue_verification_never_promotes() {
        let (pair, _) = activated_pair();
        let intent = begin_verification(&pair.initiator, SCOPE, VERIFY_CONTACT, EXCHANGE_NOW + 30)
            .expect("record verification intent");
        let attestation = bound_attestation(&intent, intent.verification_deadline + 1);

        let (outcome, status) = confirm_verification(
            &pair.initiator,
            SCOPE,
            VERIFY_CONTACT,
            RoundTripOutcome::Verified,
            Some(&attestation),
            intent.verification_deadline + 1,
        )
        .expect("overdue confirmation");
        assert_eq!(outcome, VerificationOutcome::Overdue);
        assert_eq!(status.state, ExchangeState::VerificationOverdue.as_str());

        let ledger = ledger_of(&pair.initiator);
        assert_eq!(
            ledger.contacts[VERIFY_CONTACT].state,
            ExchangeState::VerificationOverdue.as_str()
        );
        assert_eq!(
            ledger.contacts[VERIFY_CONTACT].rollback_tx_id,
            intent.transaction_id
        );
        assert!(migration_ready(&pair.initiator, SCOPE).is_err());
        // A second verdict on a resolved intent is refused rather than re-run.
        assert!(matches!(
            confirm_verification(
                &pair.initiator,
                SCOPE,
                VERIFY_CONTACT,
                RoundTripOutcome::Verified,
                Some(&attestation),
                intent.verification_deadline + 2,
            ),
            Err(KeyManagerError::InvalidExchangeState)
        ));
        retire_verification(
            &pair.initiator,
            SCOPE,
            VERIFY_CONTACT,
            intent.verification_deadline + 3,
        )
        .expect("retire overdue verification");
        assert!(
            !ledger_of(&pair.initiator)
                .contacts
                .contains_key(VERIFY_CONTACT)
        );
    }

    // One intent per tenant, and no second transition on a resolved contact.
    #[test]
    fn verification_refuses_a_second_intent_and_a_resolved_contact() {
        let (pair, _) = activated_pair();
        begin_verification(&pair.initiator, SCOPE, VERIFY_CONTACT, EXCHANGE_NOW + 30)
            .expect("first intent");
        assert!(matches!(
            begin_verification(&pair.initiator, SCOPE, VERIFY_CONTACT, EXCHANGE_NOW + 31),
            Err(KeyManagerError::InvalidExchangeState)
        ));
        // The tenant-wide guard runs before the contact lookup, so an open intent
        // cannot be used to probe which contact names exist.
        assert!(matches!(
            begin_verification(&pair.initiator, SCOPE, "nobody", EXCHANGE_NOW + 31),
            Err(KeyManagerError::InvalidExchangeState)
        ));
        // Retirement is refused while the intent is still open: an operator must
        // resolve the verdict first, so a snapshot is never dropped unverified.
        assert!(matches!(
            retire_verification(&pair.initiator, SCOPE, VERIFY_CONTACT, EXCHANGE_NOW + 32),
            Err(KeyManagerError::InvalidExchangeState)
        ));

        // With no intent open, a contact that does not exist is refused by name.
        let (clean, _) = activated_pair();
        assert!(matches!(
            begin_verification(&clean.initiator, SCOPE, "nobody", EXCHANGE_NOW + 30),
            Err(KeyManagerError::ContactNotFound)
        ));
    }

    // A contact with no durable transcript binding cannot be verified at all.
    #[test]
    fn verification_refuses_a_contact_with_no_transcript_binding() {
        let (pair, _) = activated_pair();
        let workspace = Workspace::open(pair.initiator.clone()).expect("workspace");
        let mut ledger = ledger_of(&pair.initiator);
        ledger.consumed_exchange_ids.clear();
        replace_file(
            &workspace,
            LEDGER_FILE,
            &ledger_bytes(&ledger).expect("ledger bytes"),
        )
        .expect("rewrite ledger");
        assert!(matches!(
            begin_verification(&pair.initiator, SCOPE, VERIFY_CONTACT, EXCHANGE_NOW + 30),
            Err(KeyManagerError::InvalidExchangeState)
        ));
    }

    // A retirement reverts only this contact, against the configuration as it
    // stands, so a contact installed during the verification window survives it.
    #[test]
    fn retirement_reverts_only_the_verified_contact() {
        let (pair, _) = activated_pair();
        let intent = begin_verification(&pair.initiator, SCOPE, VERIFY_CONTACT, EXCHANGE_NOW + 30)
            .expect("record verification intent");
        confirm_verification(
            &pair.initiator,
            SCOPE,
            VERIFY_CONTACT,
            RoundTripOutcome::Failed,
            None,
            EXCHANGE_NOW + 40,
        )
        .expect("failed confirmation");

        // A second contact is installed while the verification window is open.
        let workspace = Workspace::open(pair.initiator.clone()).expect("workspace");
        let config = workspace.read_required(CONFIG_FILE).expect("config");
        let extra = config_with_contact(&config, "carol", &valid_public(91), &valid_private(92))
            .expect("config with second contact");
        replace_file(&workspace, CONFIG_FILE, &extra).expect("install second contact");
        let mut ledger = ledger_of(&pair.initiator);
        ledger.contacts.insert(
            "carol".to_owned(),
            build_install_ledger_contact(
                &public_fingerprint(&valid_public(91)).expect("peer fingerprint"),
                "11111111111111111111111111111111",
                1,
                &public_fingerprint(&valid_public(92)).expect("local fingerprint"),
            ),
        );
        replace_file(
            &workspace,
            LEDGER_FILE,
            &ledger_bytes(&ledger).expect("ledger bytes"),
        )
        .expect("ledger with second contact");

        retire_verification(&pair.initiator, SCOPE, VERIFY_CONTACT, EXCHANGE_NOW + 50)
            .expect("retire failed verification");

        let after = ledger_of(&pair.initiator);
        assert!(!after.contacts.contains_key(VERIFY_CONTACT));
        assert!(
            after.contacts.contains_key("carol"),
            "an intervening install must survive another contact's retirement"
        );
        let workspace = Workspace::open_read_only(pair.initiator.clone()).expect("workspace");
        let config = workspace.read_required(CONFIG_FILE).expect("config");
        let contacts = collect_contacts(&config, &private_equality_key()).expect("contacts");
        let names = contacts
            .iter()
            .map(|contact| contact.summary.name.as_str())
            .collect::<Vec<_>>();
        assert_eq!(names, vec!["carol"]);
        assert_eq!(intent.contact_name, VERIFY_CONTACT);
    }

    // Crash coverage across the verification boundaries. Every injected crash
    // must recover to the pre-verification state or to the intent, never to a
    // half-applied one, and the retired snapshot must not survive.
    #[test]
    fn verification_crash_boundaries_recover_deterministically() {
        for crash_point in [
            CrashPoint::AfterCandidates,
            CrashPoint::AfterJournal,
            CrashPoint::AfterLedgerRename,
            CrashPoint::AfterLedgerCommit,
            CrashPoint::AfterConfigRename,
            CrashPoint::AfterConfig,
        ] {
            let (pair, _) = activated_pair();
            let result = begin_verification_with_crash(
                &pair.initiator,
                SCOPE,
                VERIFY_CONTACT,
                EXCHANGE_NOW + 30,
                Some(crash_point),
            );
            assert!(
                matches!(result, Err(KeyManagerError::CrashInjected)),
                "{crash_point:?} must inject"
            );
            recover(&pair.initiator, SCOPE).expect("recover verification intent");
            let ledger = ledger_of(&pair.initiator);
            let contact = &ledger.contacts[VERIFY_CONTACT];
            assert_eq!(
                contact.state,
                ExchangeState::LocallyActivated.as_str(),
                "{crash_point:?} must recover to the intent or the pre-intent state"
            );
            assert!(contact.activation_deadline != 0 || contact.rollback_tx_id.is_empty());
        }

        // A crash before the ledger commit recovers to the pre-decision intent;
        // a crash after it recovers to the decided state. Neither may leave the
        // contact half-decided, and a decided contact must not keep its
        // snapshot.
        for (crash_point, expected) in [
            (CrashPoint::AfterCandidates, ExchangeState::LocallyActivated),
            (CrashPoint::AfterJournal, ExchangeState::LocallyActivated),
            (CrashPoint::AfterLedgerCommit, ExchangeState::PeerVerified),
            (CrashPoint::AfterConfig, ExchangeState::PeerVerified),
        ] {
            let (pair, _) = activated_pair();
            let intent =
                begin_verification(&pair.initiator, SCOPE, VERIFY_CONTACT, EXCHANGE_NOW + 30)
                    .expect("record verification intent");
            let attestation = bound_attestation(&intent, EXCHANGE_NOW + 40);
            let result = confirm_verification_with_crash(
                &pair.initiator,
                SCOPE,
                VERIFY_CONTACT,
                RoundTripOutcome::Verified,
                Some(&attestation),
                EXCHANGE_NOW + 40,
                Some(crash_point),
            );
            assert!(
                matches!(result, Err(KeyManagerError::CrashInjected)),
                "{crash_point:?} must inject"
            );
            recover(&pair.initiator, SCOPE).expect("recover verification decision");
            let ledger = ledger_of(&pair.initiator);
            assert_eq!(
                ledger.contacts[VERIFY_CONTACT].state,
                expected.as_str(),
                "{crash_point:?} must recover to {expected:?}"
            );
            let workspace = Workspace::open_read_only(pair.initiator.clone()).expect("workspace");
            let snapshots =
                secure_directory_files(&workspace, ROLLBACK_DIR).expect("rollback directory");
            if expected == ExchangeState::PeerVerified {
                assert!(
                    snapshots.is_empty(),
                    "{crash_point:?} must retire the snapshot exactly once"
                );
            } else {
                assert_eq!(
                    snapshots,
                    vec![format!("{}.toml", intent.transaction_id)],
                    "{crash_point:?} must keep the intent's own snapshot"
                );
            }
        }

        // A retirement crash before the ledger commit recovers to the
        // pre-retirement state, so the operator's decision is not silently
        // half-applied. A crash after it recovers to the retired state.
        for (crash_point, retired) in [
            (CrashPoint::AfterCandidates, false),
            (CrashPoint::AfterJournal, false),
            (CrashPoint::AfterLedgerCommit, true),
            (CrashPoint::AfterConfig, true),
        ] {
            let (pair, _) = activated_pair();
            begin_verification(&pair.initiator, SCOPE, VERIFY_CONTACT, EXCHANGE_NOW + 30)
                .expect("record verification intent");
            confirm_verification(
                &pair.initiator,
                SCOPE,
                VERIFY_CONTACT,
                RoundTripOutcome::Failed,
                None,
                EXCHANGE_NOW + 40,
            )
            .expect("failed confirmation");
            let result = retire_verification_with_crash(
                &pair.initiator,
                SCOPE,
                VERIFY_CONTACT,
                EXCHANGE_NOW + 50,
                Some(crash_point),
            );
            assert!(
                matches!(result, Err(KeyManagerError::CrashInjected)),
                "{crash_point:?} must inject"
            );
            recover(&pair.initiator, SCOPE).expect("recover retirement");
            let ledger = ledger_of(&pair.initiator);
            assert_eq!(
                ledger.contacts.contains_key(VERIFY_CONTACT),
                !retired,
                "{crash_point:?} must recover to the retired state: {retired}"
            );
            let workspace = Workspace::open_read_only(pair.initiator.clone()).expect("workspace");
            let snapshots =
                secure_directory_files(&workspace, ROLLBACK_DIR).expect("rollback directory");
            if retired {
                assert!(
                    snapshots.is_empty(),
                    "{crash_point:?} must retire the snapshot exactly once"
                );
            } else {
                assert_eq!(
                    snapshots.len(),
                    1,
                    "{crash_point:?} must keep the intent's own snapshot"
                );
            }
        }
    }

    // No verification step may write private material anywhere: not into the
    // journal, not into the ledger, and not into the retained snapshot.
    #[test]
    fn verification_writes_no_private_material() {
        let (pair, _) = activated_pair();
        let intent = begin_verification(&pair.initiator, SCOPE, VERIFY_CONTACT, EXCHANGE_NOW + 30)
            .expect("record verification intent");
        let attestation = bound_attestation(&intent, EXCHANGE_NOW + 40);
        confirm_verification(
            &pair.initiator,
            SCOPE,
            VERIFY_CONTACT,
            RoundTripOutcome::Verified,
            Some(&attestation),
            EXCHANGE_NOW + 40,
        )
        .expect("verified confirmation");

        let private = pair.initiator_private.clone();
        let local_public = pair.initiator_public.clone();
        let workspace = Workspace::open_read_only(pair.initiator.clone()).expect("workspace");
        for relative in [
            LEDGER_FILE,
            &format!("{PENDING_DIR}/{EXCHANGE_ID}.json"),
            &format!("{ROLLBACK_DIR}/{}.toml", intent.transaction_id),
        ] {
            let Ok(bytes) = workspace.read_optional(relative) else {
                continue;
            };
            let Some(bytes) = bytes else { continue };
            let text = String::from_utf8_lossy(&bytes);
            assert!(
                !text.contains(&private),
                "{relative} must not carry the local private key"
            );
            assert!(
                !text.contains(&local_public),
                "{relative} must not carry the local public key"
            );
        }
        // The attestation itself carries no key material at all.
        let rendered =
            String::from_utf8(canonical_artifact_bytes(&attestation).expect("canonical"))
                .expect("utf8 attestation");
        assert!(!rendered.contains(&private));
        assert!(!rendered.contains(&local_public));
    }

    // The attestation type refuses unknown fields, so a round-trip payload
    // cannot be smuggled into the journal digest.
    #[test]
    fn attestation_rejects_unknown_fields() {
        let (pair, _) = activated_pair();
        let intent = begin_verification(&pair.initiator, SCOPE, VERIFY_CONTACT, EXCHANGE_NOW + 30)
            .expect("record verification intent");
        let attestation = bound_attestation(&intent, EXCHANGE_NOW + 40);
        let mut value = serde_json::to_value(&attestation).expect("attestation value");
        value.as_object_mut().expect("attestation object").insert(
            "round_trip_plaintext".to_owned(),
            serde_json::json!("hello"),
        );
        let smuggled = serde_json::to_vec(&value).expect("smuggled attestation");
        assert!(
            serde_json::from_slice::<RoundTripAttestation>(&smuggled).is_err(),
            "an unknown field must be refused"
        );
    }

    // The migration classifier must treat every Stage C state the way the
    // production classifier says, in both directions.
    #[test]
    fn stage_c_states_follow_the_migration_classifier() {
        for state in [
            ExchangeState::PeerVerified,
            ExchangeState::VerificationOverdue,
            ExchangeState::VerificationFailed,
        ] {
            let class = classify_ledger_state(state);
            let writable = ledger_contact_state_is_writable(state.as_str());
            let migrates = ledger_contact_state_permits_migration(state.as_str());
            match class {
                LedgerStateClass::Settled => {
                    assert!(writable, "{} must be writable", state.as_str());
                    assert!(migrates, "{} must permit migration", state.as_str());
                }
                LedgerStateClass::Deferred => {
                    assert!(writable, "{} must be writable", state.as_str());
                    assert!(!migrates, "{} must not permit migration", state.as_str());
                }
                other => panic!("{} classified as {other:?}", state.as_str()),
            }
        }
        // Every Stage C state is writable, and no Stage D state is.
        for state in [ExchangeState::Expired, ExchangeState::Revoked] {
            assert!(
                !ledger_contact_state_is_writable(state.as_str()),
                "{} must stay unwritable",
                state.as_str()
            );
        }
    }

    // ── BJY-1: one outstanding operation per tenant ────────────────────────
    //
    // A tenant holds at most one Stage B or Stage C intent, in either order.
    // Both entry points apply the same stage-agnostic check before they write a
    // snapshot, so a refused second operation leaves the first intent's
    // transaction, snapshot and digest exactly as they were.

    /// Stage A contact `carol` beside the activated `bob`, both `Installed`-
    /// or-beyond with no intent open, so a test can open one operation and
    /// then try the other stage on the other contact.
    fn two_contact_pair() -> (PairFixture, String) {
        let (pair, _) = activated_pair();
        install_second_contact(&pair);
        (pair, CAROL_EXCHANGE_ID.to_owned())
    }

    /// Stage A's terminal exchange ID for the second contact.
    const CAROL_EXCHANGE_ID: &str = "11111111111111111111111111111111";

    /// How many rollback snapshots the tenant currently holds.
    fn rollback_snapshot_count(paths: &TenantPaths) -> usize {
        let workspace = Workspace::open_read_only(paths.clone()).expect("workspace");
        secure_directory_files(&workspace, ROLLBACK_DIR)
            .expect("rollback directory")
            .len()
    }

    // Carol's activation is open and her digest is readable; Bob's
    // verification must be refused without disturbing her intent, and her
    // healthy confirmation must still succeed.
    #[test]
    fn bjy1_verification_is_refused_while_another_contacts_activation_is_open() {
        let (pair, _) = two_contact_pair();
        let carol_intent =
            begin_activation(&pair.initiator, SCOPE, CAROL_EXCHANGE_ID, EXCHANGE_NOW + 30)
                .expect("record carol activation intent");
        let carol_digest = activation_config_digest(&pair.initiator, SCOPE, CAROL_EXCHANGE_ID)
            .expect("the open intent's digest is readable");

        assert!(matches!(
            begin_verification(&pair.initiator, SCOPE, VERIFY_CONTACT, EXCHANGE_NOW + 31),
            Err(KeyManagerError::InvalidExchangeState)
        ));
        assert_eq!(
            rollback_snapshot_count(&pair.initiator),
            1,
            "the refused operation must not commit a second snapshot"
        );

        // Carol's intent, snapshot and digest are untouched by the refusal.
        let ledger = ledger_of(&pair.initiator);
        assert_eq!(
            ledger.contacts["carol"].rollback_tx_id,
            carol_intent.transaction_id
        );
        assert!(
            !carol_intent.transaction_id.is_empty(),
            "the first intent must record its own transaction"
        );
        assert_eq!(
            ledger.contacts["carol"].activation_deadline,
            EXCHANGE_NOW + 30 + ACTIVATION_WINDOW_SECONDS
        );
        assert_eq!(ledger.contacts[VERIFY_CONTACT].activation_deadline, 0);
        assert!(ledger.contacts[VERIFY_CONTACT].rollback_tx_id.is_empty());
        assert_eq!(
            activation_config_digest(&pair.initiator, SCOPE, CAROL_EXCHANGE_ID)
                .expect("carol digest is still readable"),
            carol_digest
        );

        let (outcome, _) = confirm_activation_verified(
            &pair.initiator,
            SCOPE,
            CAROL_EXCHANGE_ID,
            ActivationHealth::Healthy,
            &carol_digest,
            EXCHANGE_NOW + 40,
        )
        .expect("the open activation still confirms normally");
        assert_eq!(outcome, ActivationOutcome::Activated);
    }

    // The reverse order: Bob's verification is open, so Carol's activation is
    // refused and Bob can still finish.
    #[test]
    fn bjy1_activation_is_refused_while_another_contacts_verification_is_open() {
        let (pair, _) = two_contact_pair();
        let bob_intent =
            begin_verification(&pair.initiator, SCOPE, VERIFY_CONTACT, EXCHANGE_NOW + 30)
                .expect("record bob verification intent");

        assert!(matches!(
            begin_activation(&pair.initiator, SCOPE, CAROL_EXCHANGE_ID, EXCHANGE_NOW + 31),
            Err(KeyManagerError::InvalidExchangeState)
        ));
        assert_eq!(
            rollback_snapshot_count(&pair.initiator),
            1,
            "the refused operation must not commit a second snapshot"
        );
        let ledger = ledger_of(&pair.initiator);
        assert_eq!(ledger.contacts["carol"].activation_deadline, 0);
        assert!(ledger.contacts["carol"].rollback_tx_id.is_empty());
        assert_eq!(
            ledger.contacts[VERIFY_CONTACT].rollback_tx_id,
            bob_intent.transaction_id
        );

        let attestation = bound_attestation(&bob_intent, EXCHANGE_NOW + 40);
        let (outcome, _) = confirm_verification(
            &pair.initiator,
            SCOPE,
            VERIFY_CONTACT,
            RoundTripOutcome::Verified,
            Some(&attestation),
            EXCHANGE_NOW + 40,
        )
        .expect("the open verification still confirms normally");
        assert_eq!(outcome, VerificationOutcome::PeerVerified);

        // With the first operation resolved, the other stage may start.
        begin_activation(&pair.initiator, SCOPE, CAROL_EXCHANGE_ID, EXCHANGE_NOW + 50)
            .expect("activation starts once the verification resolved");
    }

    // An outstanding intent under a settled name is exactly the shape a live
    // Stage C intent produces. Migration must refuse it on the state name and
    // on the intent columns, in both Stage B and Stage C shapes.
    #[test]
    fn bjy1_outstanding_intent_under_a_settled_name_is_refused_for_migration() {
        let peer_fingerprint = public_fingerprint(&valid_public(80)).expect("peer fingerprint");
        let local_fingerprint = public_fingerprint(&valid_public(81)).expect("local fingerprint");
        for state in [
            ExchangeState::Installed,
            ExchangeState::LocallyActivated,
            ExchangeState::PeerVerified,
        ] {
            let mut ledger = empty_ledger(SCOPE);
            let mut contact = build_install_ledger_contact(
                &peer_fingerprint,
                "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
                1,
                &local_fingerprint,
            );
            contact.state = state.as_str().to_owned();
            contact.activation_deadline = 1;
            contact.rollback_tx_id = "b".repeat(32);
            contact.rollback_contact_toml_hash = format!("sha256:{}", "c".repeat(64));
            ledger.contacts.insert("alice".to_owned(), contact);
            validate_ledger(&ledger).expect("an in-flight intent is structurally readable");
            assert!(
                !ledger_contacts_permit_migration(&ledger),
                "a {} contact holding an intent must not migrate",
                state.as_str()
            );
        }
    }

    // ── BJY-2: resume a committed intent through the public surface ────────

    // A crash after the ledger commit, with the return value discarded, leaves
    // a durable intent the caller never saw. Recovery plus the public read must
    // rebuild it exactly, and a healthy confirmation must complete from it.
    #[test]
    fn bjy2_committed_intent_resumes_through_the_public_read() {
        let (pair, _) = activated_pair();
        let injected = begin_verification_with_crash(
            &pair.initiator,
            SCOPE,
            VERIFY_CONTACT,
            EXCHANGE_NOW + 30,
            Some(CrashPoint::AfterLedgerCommit),
        );
        assert!(matches!(injected, Err(KeyManagerError::CrashInjected)));
        recover(&pair.initiator, SCOPE).expect("recover the committed intent");

        let resumed = read_verification_intent(&pair.initiator, SCOPE, VERIFY_CONTACT)
            .expect("the committed intent is readable");
        assert_eq!(resumed.contact_name, VERIFY_CONTACT);
        assert_eq!(
            resumed.verification_deadline,
            EXCHANGE_NOW + 30 + VERIFICATION_WINDOW_SECONDS
        );
        assert_eq!(resumed.opened_at, EXCHANGE_NOW + 30);
        assert!(valid_hash(&resumed.challenge));
        assert!(valid_hash(&resumed.transcript));

        // The read is idempotent and extends nothing: a retry returns the same
        // window and the tenant still holds exactly one snapshot.
        let retried = read_verification_intent(&pair.initiator, SCOPE, VERIFY_CONTACT)
            .expect("the read is idempotent");
        assert_eq!(retried.challenge, resumed.challenge);
        assert_eq!(retried.verification_deadline, resumed.verification_deadline);
        assert_eq!(retried.transaction_id, resumed.transaction_id);
        assert_eq!(rollback_snapshot_count(&pair.initiator), 1);

        // The intent belongs to this contact alone, under this scope alone.
        assert!(matches!(
            read_verification_intent(&pair.initiator, SCOPE, "carol"),
            Err(KeyManagerError::ContactNotFound)
        ));
        assert!(matches!(
            read_verification_intent(&pair.initiator, SCOPE, "nobody"),
            Err(KeyManagerError::ContactNotFound)
        ));
        assert!(matches!(
            read_verification_intent(
                &pair.initiator,
                "ffeeddccbbaa99887766554433221100",
                VERIFY_CONTACT
            ),
            Err(KeyManagerError::ScopeConflict)
        ));
        // The tenant-wide guard runs before the contact lookup, so an open
        // intent cannot be used to probe which contact names exist.
        assert!(matches!(
            begin_verification(&pair.initiator, SCOPE, "nobody", EXCHANGE_NOW + 31),
            Err(KeyManagerError::InvalidExchangeState)
        ));
        // Retrying the open itself cannot extend the window either.
        assert!(matches!(
            begin_verification(&pair.initiator, SCOPE, VERIFY_CONTACT, EXCHANGE_NOW + 31),
            Err(KeyManagerError::InvalidExchangeState)
        ));

        let attestation = bound_attestation(&resumed, EXCHANGE_NOW + 40);
        let (outcome, status) = confirm_verification(
            &pair.initiator,
            SCOPE,
            VERIFY_CONTACT,
            RoundTripOutcome::Verified,
            Some(&attestation),
            EXCHANGE_NOW + 40,
        )
        .expect("the resumed intent confirms normally");
        assert_eq!(outcome, VerificationOutcome::PeerVerified);
        assert_eq!(status.state, ExchangeState::PeerVerified.as_str());
        migration_ready(&pair.initiator, SCOPE).expect("the resumed contact is settled");
    }

    // A read must return exactly what the open returned, so resuming and
    // confirming is indistinguishable from never losing the handle.
    #[test]
    fn bjy2_public_read_matches_the_committed_intent() {
        let (pair, _) = activated_pair();
        let opened = begin_verification(&pair.initiator, SCOPE, VERIFY_CONTACT, EXCHANGE_NOW + 30)
            .expect("record verification intent");
        let resumed = read_verification_intent(&pair.initiator, SCOPE, VERIFY_CONTACT)
            .expect("read the recorded intent");
        assert_eq!(resumed.contact_name, opened.contact_name);
        assert_eq!(resumed.contact_id, opened.contact_id);
        assert_eq!(resumed.offer_id, opened.offer_id);
        assert_eq!(resumed.transaction_id, opened.transaction_id);
        assert_eq!(resumed.peer_fingerprint, opened.peer_fingerprint);
        assert_eq!(resumed.verification_deadline, opened.verification_deadline);
        assert_eq!(resumed.challenge, opened.challenge);
        assert_eq!(resumed.transcript, opened.transcript);
        assert_eq!(resumed.generation, opened.generation);
        assert_eq!(resumed.opened_at, opened.opened_at);
        assert_eq!(resumed.created_at, opened.created_at);
        assert_eq!(resumed.expires_at, opened.expires_at);
    }

    // A tenant with no intent open has nothing to resume, and a resolved
    // contact has no intent to read.
    #[test]
    fn bjy2_public_read_refuses_when_no_intent_is_open() {
        let (pair, _) = activated_pair();
        assert!(matches!(
            read_verification_intent(&pair.initiator, SCOPE, VERIFY_CONTACT),
            Err(KeyManagerError::InvalidExchangeState)
        ));
        let intent = begin_verification(&pair.initiator, SCOPE, VERIFY_CONTACT, EXCHANGE_NOW + 30)
            .expect("record verification intent");
        let attestation = bound_attestation(&intent, EXCHANGE_NOW + 40);
        confirm_verification(
            &pair.initiator,
            SCOPE,
            VERIFY_CONTACT,
            RoundTripOutcome::Verified,
            Some(&attestation),
            EXCHANGE_NOW + 40,
        )
        .expect("verified confirmation");
        assert!(matches!(
            read_verification_intent(&pair.initiator, SCOPE, VERIFY_CONTACT),
            Err(KeyManagerError::InvalidExchangeState)
        ));
    }

    // ── BJY-3: both timestamps are bounded ────────────────────────────────

    // The observation window is bounded at both ends, and the clock-skew
    // allowance may narrow it but never widen it past the recorded deadline.
    #[test]
    fn bjy3_observation_is_bounded_by_both_timestamps() {
        let (pair, _) = activated_pair();
        let intent = begin_verification(&pair.initiator, SCOPE, VERIFY_CONTACT, EXCHANGE_NOW + 30)
            .expect("record verification intent");
        let deadline = intent.verification_deadline;

        // The lower bound is the opening time; the adjacent second is refused.
        let mut before_open = bound_attestation(&intent, intent.opened_at - 1);
        assert!(matches!(
            confirm_verification(
                &pair.initiator,
                SCOPE,
                VERIFY_CONTACT,
                RoundTripOutcome::Verified,
                Some(&before_open),
                EXCHANGE_NOW + 40,
            ),
            Err(KeyManagerError::InvalidRoundTrip)
        ));
        before_open.observed_at = intent.opened_at;
        confirm_verification(
            &pair.initiator,
            SCOPE,
            VERIFY_CONTACT,
            RoundTripOutcome::Verified,
            Some(&before_open),
            EXCHANGE_NOW + 40,
        )
        .expect("an observation at the opening time verifies");

        // A fresh intent for the upper bound: the decision sits at the deadline,
        // so the skew allowance must not widen the window past it.
        let (pair, _) = activated_pair();
        let intent = begin_verification(&pair.initiator, SCOPE, VERIFY_CONTACT, EXCHANGE_NOW + 30)
            .expect("record verification intent");
        assert_eq!(intent.verification_deadline, deadline);
        let at_deadline = bound_attestation(&intent, deadline);
        let past_deadline = bound_attestation(&intent, deadline + 1);

        assert!(matches!(
            confirm_verification(
                &pair.initiator,
                SCOPE,
                VERIFY_CONTACT,
                RoundTripOutcome::Verified,
                Some(&past_deadline),
                deadline,
            ),
            Err(KeyManagerError::InvalidRoundTrip)
        ));
        // The refusal consumed nothing: the intent is still open, still holds
        // its own snapshot, and still has no decision recorded.
        let ledger = ledger_of(&pair.initiator);
        let contact = &ledger.contacts[VERIFY_CONTACT];
        assert_eq!(contact.state, ExchangeState::LocallyActivated.as_str());
        assert_eq!(contact.rollback_tx_id, intent.transaction_id);
        assert_eq!(contact.activation_deadline, deadline);
        assert_eq!(rollback_snapshot_count(&pair.initiator), 1);

        let (outcome, _) = confirm_verification(
            &pair.initiator,
            SCOPE,
            VERIFY_CONTACT,
            RoundTripOutcome::Verified,
            Some(&at_deadline),
            deadline,
        )
        .expect("an observation exactly at the deadline verifies");
        assert_eq!(outcome, VerificationOutcome::PeerVerified);
    }

    // The skew allowance still covers a peer clock running ahead of this one,
    // as long as the observation stays inside the recorded window.
    #[test]
    fn bjy3_skew_allowance_still_covers_a_clock_running_ahead() {
        let (pair, _) = activated_pair();
        let intent = begin_verification(&pair.initiator, SCOPE, VERIFY_CONTACT, EXCHANGE_NOW + 30)
            .expect("record verification intent");
        let decision_at = EXCHANGE_NOW + 40;
        let ahead = bound_attestation(&intent, decision_at + MAX_CLOCK_SKEW_SECONDS);
        let too_far = bound_attestation(&intent, decision_at + MAX_CLOCK_SKEW_SECONDS + 1);

        assert!(matches!(
            confirm_verification(
                &pair.initiator,
                SCOPE,
                VERIFY_CONTACT,
                RoundTripOutcome::Verified,
                Some(&too_far),
                decision_at,
            ),
            Err(KeyManagerError::InvalidRoundTrip)
        ));
        let (outcome, _) = confirm_verification(
            &pair.initiator,
            SCOPE,
            VERIFY_CONTACT,
            RoundTripOutcome::Verified,
            Some(&ahead),
            decision_at,
        )
        .expect("an observation inside the skew band verifies");
        assert_eq!(outcome, VerificationOutcome::PeerVerified);
    }

    // A decision after the deadline is overdue whatever the attestation claims
    // to have observed, and the snapshot survives for the retirement.
    #[test]
    fn bjy3_decision_after_the_deadline_is_overdue_even_on_time() {
        let (pair, _) = activated_pair();
        let intent = begin_verification(&pair.initiator, SCOPE, VERIFY_CONTACT, EXCHANGE_NOW + 30)
            .expect("record verification intent");
        let on_time = bound_attestation(&intent, intent.opened_at + 1);
        let (outcome, status) = confirm_verification(
            &pair.initiator,
            SCOPE,
            VERIFY_CONTACT,
            RoundTripOutcome::Verified,
            Some(&on_time),
            intent.verification_deadline + 1,
        )
        .expect("late decision");
        assert_eq!(outcome, VerificationOutcome::Overdue);
        assert_eq!(status.state, ExchangeState::VerificationOverdue.as_str());
        assert_eq!(
            ledger_of(&pair.initiator).contacts[VERIFY_CONTACT].rollback_tx_id,
            intent.transaction_id
        );
        assert!(migration_ready(&pair.initiator, SCOPE).is_err());
    }

    // ── BJY-4: what the protected snapshot holds, in flight and after ──────

    // The retained snapshot is the rest of the configuration, so it can carry
    // another contact's private configuration. It never carries this contact's
    // own key material, and a verified decision retires it.
    #[test]
    fn bjy4_in_flight_snapshot_holds_other_contacts_and_is_retired() {
        let (pair, _) = two_contact_pair();
        let intent = begin_verification(&pair.initiator, SCOPE, VERIFY_CONTACT, EXCHANGE_NOW + 30)
            .expect("record verification intent");
        let workspace = Workspace::open_read_only(pair.initiator.clone()).expect("workspace");
        let snapshot = format!("{ROLLBACK_DIR}/{}.toml", intent.transaction_id);
        let in_flight = workspace
            .read_required(&snapshot)
            .expect("the in-flight snapshot is readable");
        let text = String::from_utf8_lossy(&in_flight);
        assert!(
            !text.contains("bob"),
            "the snapshot must not carry the verified contact"
        );
        assert!(
            text.contains("carol"),
            "the snapshot retains other contacts' configuration"
        );
        // The snapshot is the configuration minus this contact, so it still
        // carries every other contact's private configuration. Only this
        // contact's own key material is excluded.
        assert!(
            !text.contains(&pair.initiator_private),
            "the snapshot must not carry the verified contact's private key"
        );
        assert!(
            !text.contains(&pair.initiator_public),
            "the snapshot must not carry the verified contact's public key"
        );
        assert_eq!(
            rollback_snapshot_count(&pair.initiator),
            1,
            "exactly one bounded snapshot exists while the intent is open"
        );

        let attestation = bound_attestation(&intent, EXCHANGE_NOW + 40);
        confirm_verification(
            &pair.initiator,
            SCOPE,
            VERIFY_CONTACT,
            RoundTripOutcome::Verified,
            Some(&attestation),
            EXCHANGE_NOW + 40,
        )
        .expect("verified confirmation");
        assert_eq!(
            rollback_snapshot_count(&pair.initiator),
            0,
            "a verified decision retires the snapshot"
        );
        // The other contact survived the decision untouched.
        let ledger = ledger_of(&pair.initiator);
        assert_eq!(
            ledger.contacts["carol"].state,
            ExchangeState::Installed.as_str()
        );
        migration_ready(&pair.initiator, SCOPE).expect("the tenant is settled again");
    }
}
