//! Algorithm-name profile for the OMEMO path, and the boundary a post-quantum
//! extension may not cross without interoperability work.
//!
//! ## Why this module exists
//!
//! The cryptographic algorithm inventory (`docs/security/crypto-inventory.md`)
//! records what each key-establishment path uses. `mod.rs` declares `store`
//! and this `pq` module. The standalone `x3dh.rs` and `ratchet.rs` are not
//! compiled and are not evidence for the OMEMO row.
//!
//! The Signal primitives are fixed by libsignal-protocol-c and its Rust
//! crypto provider. The library exposes a session version and the
//! serialized message bytes; it does not expose an algorithm-identifier field,
//! so there is nothing to *read back* from a live session. What this module
//! does instead is name the profile in one place and pin each name to the
//! source that selects it, so a future reader can check the claim
//! rather than trust it.
//!
//! ## What is deliberately absent
//!
//! There is no way to make this path post-quantum from here. The SSH, TLS and
//! PostgreSQL paths each have a three-valued `hybrid-first` / `hybrid-required`
//! / `classical-only` control because each of them builds its own offer and can
//! vary it. OMEMO cannot: the offer is whatever libsignal-protocol-c's wire
//! format permits, and the legacy namespace has no PQ slot. Adding one would
//! change the bundle format, the session transcript and the per-message format
//! at once, and would break every existing peer — a new protocol rather than PQ
//! OMEMO. The gates an interoperable extension must clear first are written
//! down in `docs/plans/OMEMO_PQ_EXTENSION_PLAN.md`.
//!
//! What is here instead is the *rule* the other three paths already have:
//! [`OmemoKexPolicy`] on the same three-valued scale, [`classify_omemo_kex`] to
//! classify the result, and [`OmemoKexVerdict::Downgraded`] for a classical
//! session under `hybrid-required`. This is gate G4. It cannot produce a
//! post-quantum session — it makes a failed PQ expectation fail closed instead
//! of passing silently as a classical one.
//!
//! [`OmemoKexStartup`] and [`log_omemo_kex_startup`] carry the sibling modules'
//! one-shot startup report, so a policy that was set but did not parse is
//! visible rather than defaulting invisibly.
//!
//! Algorithm names only: nothing here holds key material, ciphertext or
//! session secrets, and nothing here logs key material.

use std::ffi::OsStr;

/// The namespace this path speaks on the wire.
///
/// `xmpp_parsers::ns::LEGACY_OMEMO`, XEP-0384 experimental 0.3.0 — not
/// `urn:xmpp:omemo:2`, which the daemon does not implement.
pub const WIRE_NAMESPACE: &str = "eu.siacs.conversations.axolotl";

/// Curve used for session setup and the DH part of the Double Ratchet.
///
/// `ratchet.c` uses `curve_calculate_agreement` for the initial agreements
/// and in `ratchet_root_key_create_chain`.
pub const KEY_AGREEMENT_CURVE: &str = "Curve25519";

/// Sending advances a symmetric chain. On receipt, `session_cipher.c` reuses
/// a known chain and performs a DH step only for a new peer ratchet key.
pub const KEY_AGREEMENT_ALGORITHM: &str = "X3DH + Double Ratchet";

/// Signal message cipher for session version 3 (`CIPHERTEXT_CURRENT_VERSION`).
///
/// `session_cipher.c` selects `SG_CIPHER_AES_CBC_PKCS5`. With a 32-byte key,
/// `DefaultCrypto` in `libsignal-protocol/src/crypto/native.rs` uses PKCS#7.
pub const MESSAGE_CIPHER: &str = "AES-256-CBC (PKCS#7)";

/// In version 3, `protocol.c` authenticates the sender and receiver identity
/// keys followed by the serialized Signal message. The MAC key is 32 bytes;
/// only the first 8 bytes of the HMAC are sent (`SIGNAL_MESSAGE_MAC_LENGTH`).
pub const MESSAGE_MAC: &str = "HMAC-SHA256";

/// `ratchet.c` uses HKDF for root and message key derivation and HMAC-SHA256
/// to advance the symmetric chain.
pub const KEY_DERIVATION: &str = "HKDF-SHA256";

/// The 64-byte signature in the bundle covers only the serialized signed
/// prekey public key (`key_helper.c` and `session_builder.c`).
///
/// `curve.c` calls `curve25519_sign` and `curve25519_verify` in `curve_sigs.c`,
/// not the separate XEdDSA routines.
pub const BUNDLE_SIGNATURE: &str = "Curvesig";

/// `OmemoManager` encrypts the body with the header IV as the GCM nonce and
/// empty AAD. Signal encrypts the payload key and GCM tag for each recipient.
pub const PAYLOAD_CIPHER: &str = "AES-128-GCM";

/// Session version whose message format this path negotiates.
///
/// Read back from a persisted sender session in `omemo::tests`.
pub const EXPECTED_SESSION_VERSION: u32 = 3;

/// Whether this path offers any post-quantum key establishment.
///
/// `false` for every session: the namespace has no PQ slot, and the library
/// selects no hybrid group. Kept as a named constant so a future extension has
/// one place to flip rather than a silent behaviour change.
pub const OFFERS_POST_QUANTUM: bool = false;

/// Persisted label for the classical profile. The wire namespace and this
/// storage label are separate literals; a test pins the pair.
pub const PROFILE_TAG: &str = "legacy-omemo-0.3.0";

/// Only an exact match authorises serving tagged material as-is.
pub const fn serves_profile(tag: &str) -> bool {
    namespaces_equal(PROFILE_TAG, tag)
}

#[cfg(test)]
pub(super) const TEST_PRIOR_PROFILE: &str = "test-prior-classical-profile";

/// No earlier tagged profile has shipped. Each future migration needs a
/// reviewed source and destination; changing PROFILE_TAG must not enable it.
pub(super) fn can_migrate_profile(source: &str) -> bool {
    const TRANSITIONS: &[(&str, &str)] = &[
        #[cfg(test)]
        (TEST_PRIOR_PROFILE, "legacy-omemo-0.3.0"),
    ];
    TRANSITIONS.contains(&(source, PROFILE_TAG))
}

const _: () = {
    // safety: compile-time checks for the current tag and a foreign example.
    assert!(serves_profile("legacy-omemo-0.3.0"));
    // safety: a legacy session must never serve this example PQ profile.
    assert!(!serves_profile("omemo-pq-1"));
};

/// Persisted label of the second stack's own store profile.
///
/// Test-only, and deliberately neither servable nor migratable by this path:
/// the legacy stack must never serve records written under it and must never
/// rewrite its own store into it. It exists so the two-store harness can show
/// that a second stack keeps its own records instead of reaching into the
/// legacy one, which is G5's "separate everything" rule in
/// `docs/plans/OMEMO_PQ_EXTENSION_PLAN.md`.
#[cfg(test)]
pub(super) const TEST_SECOND_PROFILE_TAG: &str = "test-second-omemo-profile";

/// Which session stack serves a conversation's sends.
///
/// G5 point 3 of `docs/plans/OMEMO_PQ_EXTENSION_PLAN.md`: the choice is a
/// *stored property of the conversation*, never inferred from a session that
/// happens to exist. This type is that stored value; the selection record
/// that persists it lives in `store.rs`.
///
/// ## Why this type is test-only
///
/// Production has exactly one stack, so a production build cannot name a
/// second one. The boundary is the compiler rather than a comment: every
/// reference to these items — here and in `store.rs` / `mod.rs` — sits behind
/// `#[cfg(test)]`, so wiring a per-conversation selection into a shipped send
/// fails to compile instead of failing a review. The harness that uses it is
/// the test double the work item asks for until a compatible session
/// implementation exists.
#[cfg(test)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ConversationStack {
    /// The shipped legacy stack, and the default for a conversation with no
    /// stored selection.
    Legacy,
    /// A clearly labelled test double for the second stack LunarWing lacks.
    SecondTest,
}

#[cfg(test)]
impl ConversationStack {
    /// Every stack a selection record may name, in a fixed order.
    pub(super) const ALL: [Self; 2] = [Self::Legacy, Self::SecondTest];

    /// The label a selection record persists for this stack.
    ///
    /// `Legacy` reuses [`PROFILE_TAG`] rather than a second literal, so the
    /// selection label and the profile tag of the store it names cannot drift
    /// apart.
    pub(super) const fn as_str(self) -> &'static str {
        match self {
            Self::Legacy => PROFILE_TAG,
            Self::SecondTest => TEST_SECOND_PROFILE_TAG,
        }
    }

    /// Read a persisted label.
    ///
    /// `None` means "not a stack this build knows". A caller reports that
    /// rather than defaulting: an unrecognised stored choice is refused, not
    /// silently served by the legacy stack.
    pub(super) fn from_label(label: &str) -> Option<Self> {
        Self::ALL
            .into_iter()
            .find(|stack| stack.as_str() == label)
    }
}

#[cfg(test)]
const _: () = {
    // safety: compile-time only, no runtime panic
    assert!(!serves_profile(TEST_SECOND_PROFILE_TAG));
    // safety: compile-time only, no runtime panic
    assert!(serves_profile(ConversationStack::Legacy.as_str()));
};

/// How an inbound `<encrypted>` element must be routed.
///
/// Gate G3 in `docs/plans/OMEMO_PQ_EXTENSION_PLAN.md` states the rule: a
/// legacy container is processed by the legacy stack only, and a container in
/// any other namespace is never handed to it. The plan records the peer's
/// reason, which is an attack rather than a preference: handing a foreign
/// container to the legacy session cipher lets anyone who can inject a stanza
/// from the peer's JID re-wrap a captured key blob in a legacy container and
/// drive a ratchet with it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EncryptedRoute {
    /// This path's own namespace; the legacy stack may process it.
    Legacy,
    /// Any other namespace. Refuse: do not decrypt, and do not fall back to
    /// plaintext or to a legacy session.
    Unsupported,
}

/// Route one inbound `<encrypted>` element by its namespace.
///
/// Matching is on the namespace alone. A same-named element in another
/// namespace is never treated as a legacy payload, and an element under the
/// legacy namespace is never refused for being a shape this path cannot parse
/// — that is a parse failure, reported by the caller, not a routing decision.
pub fn route_encrypted_namespace(namespace: &str) -> EncryptedRoute {
    if namespace == WIRE_NAMESPACE {
        EncryptedRoute::Legacy
    } else {
        EncryptedRoute::Unsupported
    }
}

/// Namespaces this path may advertise over `disco#info`, in published order.
///
/// The single entry is [`WIRE_NAMESPACE`]: this path speaks exactly one
/// namespace, so it advertises exactly that one. A post-quantum namespace
/// belongs here only once a stack can receive one, which is what the G2/G7
/// block in `docs/plans/OMEMO_PQ_EXTENSION_PLAN.md` prevents today.
pub const ADVERTISED_NAMESPACES: [&str; 1] = [WIRE_NAMESPACE];

/// Namespaces that must never appear in this path's advertised feature set.
///
/// Both are checked at compile time against [`advertises_namespace`], so
/// publishing a post-quantum capability this daemon cannot receive fails the
/// build instead of misleading a peer at runtime.
const NEVER_ADVERTISED: [&str; 2] = ["urn:xmpp:omemo:2", "urn:monocles:omemo-pq:1"];

const fn namespaces_equal(left: &str, right: &str) -> bool {
    let (left, right) = (left.as_bytes(), right.as_bytes());
    if left.len() != right.len() {
        return false;
    }
    let mut index = 0;
    while index < left.len() {
        if left[index] != right[index] {
            return false;
        }
        index += 1;
    }
    true
}

/// Whether this path advertises `namespace` as a supported OMEMO namespace.
///
/// `const` so the checks below run at compile time. Discovery advertises only
/// what [`route_encrypted_namespace`] can actually process: the two agree by
/// construction, and both are pinned by tests against the same list.
pub const fn advertises_namespace(namespace: &str) -> bool {
    let mut index = 0;
    while index < ADVERTISED_NAMESPACES.len() {
        if namespaces_equal(ADVERTISED_NAMESPACES[index], namespace) {
            return true;
        }
        index += 1;
    }
    false
}

const _: () = {
    let mut index = 0;
    while index < NEVER_ADVERTISED.len() {
        // safety: compile-time only, no runtime panic
        assert!(!advertises_namespace(NEVER_ADVERTISED[index]));
        index += 1;
    }
};

const _: () = {
    // safety: compile-time only, no runtime panic
    assert!(advertises_namespace(WIRE_NAMESPACE));
};

/// Whether this path may answer a peer's discovery query by claiming
/// post-quantum OMEMO support.
///
/// Always `false`: [`OFFERS_POST_QUANTUM`] is `false` and no namespace this
/// path can receive carries PQ material. Kept as a named predicate so the
/// advertised feature set is derived from the same fact the routing rule and
/// the profile use, rather than from a second hand-maintained list.
pub const fn advertises_post_quantum_omemo() -> bool {
    OFFERS_POST_QUANTUM
}

/// The `disco#info` features this path advertises for OMEMO.
///
/// Algorithm and namespace names only — no key material, no session state.
/// Returned as a `Vec<String>`; the caller collects it into whatever feature
/// set its `disco#info` result uses, so the published ordering is the caller's.
pub fn advertised_omemo_features() -> Vec<String> {
    let mut features: Vec<String> = ADVERTISED_NAMESPACES
        .iter()
        .map(|namespace| (*namespace).to_string())
        .collect();
    if advertises_post_quantum_omemo() {
        // Unreachable while `OFFERS_POST_QUANTUM` is false, and the const
        // assertion beside `PROFILE` fails the build before it can be true
        // without the plan's gates being cleared.
        features.push(PQ_CAPABILITY_FEATURE.to_string());
    }
    features
}

/// The feature name a post-quantum OMEMO stack would advertise.
///
/// Not published today: [`advertises_post_quantum_omemo`] is `false`, so this
/// name is never in [`advertised_omemo_features`]. It exists so the discovery
/// half of G3 has a single name to graduate to, rather than a peer-side
/// convention invented at the point of use.
pub const PQ_CAPABILITY_FEATURE: &str = "urn:lunarwing:omemo-pq:1";

/// The post-quantum OMEMO namespace a peer may advertise.
///
/// Named here only so the *reading* side of discovery has one name to test
/// against. This path never routes or advertises it: [`route_encrypted_namespace`]
/// refuses it and [`advertises_namespace`] excludes it at compile time. See
/// [`PeerOmemoCapabilities`] for why a peer's claim about it is still read.
///
/// Test-only, like the reader that uses it: a production build has no name for
/// a peer's post-quantum namespace, so nothing that ships can reference one.
#[cfg(test)]
pub const PEER_PQ_NAMESPACE: &str = "urn:monocles:omemo-pq:1";

/// The `disco#info` features a peer's post-quantum OMEMO profile may publish.
///
/// The peer's specification (§11, point 3) lists `urn:monocles:omemo-pq:1`
/// plus four suffixed diagnostics. They are **unauthenticated** in the peer's
/// own words: presence or absence can neither establish protection nor
/// authorize a downgrade. They are recognised so a reader can name what a peer
/// claimed, never so a send can act on the claim.
///
/// Test-only for the same reason as [`PEER_PQ_NAMESPACE`].
#[cfg(test)]
pub const PEER_PQ_DIAGNOSTIC_FEATURES: [&str; 5] = [
    PEER_PQ_NAMESPACE,
    "urn:monocles:omemo-pq:1:pqxdh",
    "urn:monocles:omemo-pq:1:spqr",
    "urn:monocles:omemo-pq:1:bundle-v4",
    "urn:monocles:omemo-pq:1:kex-auth",
];

/// What a peer's `disco#info` claims about OMEMO support.
///
/// The G3 gate asks for an explicit discovery signal with a written downgrade
/// rule. [`advertised_omemo_features`] is the half that answers *our* claims;
/// this is the half that reads a *peer's*. It exists so the rule can be stated
/// and tested against a real signal rather than left implied.
///
/// What it is not is a capability negotiation. Two facts keep it from being
/// one, and both are properties of the peer rather than of this code:
///
/// - **The features are unauthenticated diagnostics.** The peer's own
///   specification says their presence or absence cannot determine protection
///   or authorize a downgrade; the authenticated decision requires a valid
///   bundle with a hybrid identity, which needs G2 and G6.
/// - **This path can complete neither outcome.** It offers no post-quantum
///   session, and [`route_encrypted_namespace`] refuses a container in the
///   peer's PQ namespace, so a peer that claims one is still served — or
///   refused — by the classical rules alone.
///
/// The consequence, which [`Self::downgrade_verdict`] makes explicit: a peer
/// claiming post-quantum support does not make a classical session a
/// *fallback*. Under `hybrid-required` it stays [`OmemoKexVerdict::Downgraded`]
/// whatever the peer advertised, so a failed post-quantum expectation can never
/// be reported as a successful negotiation.
///
/// ## Why this type is test-only
///
/// G3's wiring is deliberately deferred to the G2/G6 stack decision, and a
/// comment saying so is not a boundary: any `use` of this module would have
/// compiled a production caller into the shipped binary. Work item #1240's
/// wiring-readiness bullet asks for a compile-time boundary instead, so the
/// whole type and everything it needs are compiled only under `cfg(test)`.
/// A production build cannot name `PeerOmemoCapabilities` at all, so wiring a
/// peer's `disco#info` into a send or receive decision fails to compile rather
/// than failing a review.
///
/// The type is compiled into test builds, which is where the G3 downgrade rule
/// is stated and checked, and where the negative control in this module's tests
/// reads the source to confirm no production caller has appeared.
#[cfg(test)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct PeerOmemoCapabilities {
    /// Whether the peer advertises the namespace this path speaks.
    pub legacy_namespace: bool,
    /// Whether the peer advertises a post-quantum OMEMO namespace or one of
    /// its diagnostic features. A claim only; never a capability here.
    pub claims_post_quantum: bool,
}

#[cfg(test)]
impl PeerOmemoCapabilities {
    /// Read a peer's advertised features for OMEMO support.
    ///
    /// Matching is exact and case-sensitive, on the same terms as
    /// [`advertises_namespace`]: a near-miss namespace is not a claim, and an
    /// unrelated feature cannot become one by containing a name.
    pub fn from_features<I, S>(features: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: AsRef<str>,
    {
        let mut capabilities = Self::default();
        for feature in features {
            let feature = feature.as_ref();
            if feature == WIRE_NAMESPACE {
                capabilities.legacy_namespace = true;
            }
            if PEER_PQ_DIAGNOSTIC_FEATURES.contains(&feature) {
                capabilities.claims_post_quantum = true;
            }
        }
        capabilities
    }

    /// Whether a peer advertised nothing this path recognises.
    pub fn is_empty(self) -> bool {
        !self.legacy_namespace && !self.claims_post_quantum
    }

    /// Classify what this path can actually establish with `peer`.
    ///
    /// The `post_quantum` argument is this path's own
    /// [`OFFERS_POST_QUANTUM`], passed explicitly for the same reason
    /// [`classify_omemo_kex`] takes it: so the rule stays testable for the
    /// post-quantum-true case this path cannot produce.
    ///
    /// A peer's [`Self::claims_post_quantum`] deliberately does **not** enter
    /// the classification. Reading it as an offer would let an unauthenticated
    /// `disco#info` advertise a protection this session cannot provide, which
    /// is the exact failure G4 forbids.
    pub fn downgrade_verdict(self, policy: OmemoKexPolicy, post_quantum: bool) -> OmemoKexVerdict {
        classify_omemo_kex(policy, post_quantum)
    }

    /// Whether a send to this peer must be refused before any ciphertext
    /// exists, under `policy`.
    ///
    /// The receive path refuses a foreign namespace independently
    /// ([`route_encrypted_namespace`]), so this covers only what this path
    /// would itself emit.
    pub fn refuses_send(self, policy: OmemoKexPolicy, post_quantum: bool) -> bool {
        self.downgrade_verdict(policy, post_quantum).is_violation()
    }
}

/// Static description of the legacy OMEMO algorithms, not session telemetry.
///
/// This is the only data the module carries; there is no session state, no key
/// material and no ciphertext.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
pub struct OmemoCryptoProfile {
    pub namespace: &'static str,
    pub key_agreement: &'static str,
    pub curve: &'static str,
    pub message_cipher: &'static str,
    pub message_mac: &'static str,
    pub key_derivation: &'static str,
    pub bundle_signature: &'static str,
    pub payload_cipher: &'static str,
    pub post_quantum: bool,
}

/// The profile for the legacy OMEMO path.
///
/// The const assertion keeps `post_quantum` honest: a future extension that
/// flips [`OFFERS_POST_QUANTUM`] has to change this block deliberately, which
/// is the point at which the gates in
/// `docs/plans/OMEMO_PQ_EXTENSION_PLAN.md` should have been cleared.
pub const PROFILE: OmemoCryptoProfile = OmemoCryptoProfile {
    namespace: WIRE_NAMESPACE,
    key_agreement: KEY_AGREEMENT_ALGORITHM,
    curve: KEY_AGREEMENT_CURVE,
    message_cipher: MESSAGE_CIPHER,
    message_mac: MESSAGE_MAC,
    key_derivation: KEY_DERIVATION,
    bundle_signature: BUNDLE_SIGNATURE,
    payload_cipher: PAYLOAD_CIPHER,
    post_quantum: OFFERS_POST_QUANTUM,
};

const _: () = assert!(!PROFILE.post_quantum); // safety: compile-time only, no runtime panic

/// Environment variable naming the OMEMO key-establishment policy.
///
/// Same three-valued scale and same names as `LUNARWING_SSH_KEX_POLICY`,
/// `LUNARWING_TLS_KEX_POLICY` and `LUNARWING_DB_TLS_KEX_POLICY`, so the
/// inventory's policy vocabulary stays one vocabulary.
///
/// Like TLS, OMEMO reports invalid input at startup. The manager caches the
/// effective policy and never retains or logs the rejected value.
pub const OMEMO_KEX_POLICY_ENV: &str = "LUNARWING_OMEMO_KEX_POLICY";

const INVALID_POLICY_REASON: &str = "invalid-input";

/// How this path weighs post-quantum key establishment against classical.
///
/// This type is the *rule*, not a capability. No policy value can make this
/// path post-quantum: [`OFFERS_POST_QUANTUM`] is `false` and the compiled
/// session library has no KEM, so every verdict is a classical one. What the
/// policy does is decide what a classical result *means* — and under
/// [`Self::HybridRequired`] it means failure, not a silent fallback.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum OmemoKexPolicy {
    /// Offer post-quantum first, accept a classical session as a documented
    /// fallback (default). Logs the classical result.
    #[default]
    HybridFirst,
    /// Post-quantum only; a classical session fails closed.
    HybridRequired,
    /// Classical only (migration escape hatch).
    ClassicalOnly,
}

impl OmemoKexPolicy {
    /// Load the policy from [`OMEMO_KEX_POLICY_ENV`].
    ///
    /// Unset, empty and invalid values use the default. `OmemoManager::new`
    /// uses [`OmemoKexStartup::from_env`] directly to report the decision once
    /// and store the policy for subsequent encryption attempts.
    pub fn from_env() -> Self {
        OmemoKexStartup::from_env().policy()
    }

    /// Whether this policy offers post-quantum key establishment at all.
    pub fn offers_post_quantum(self) -> bool {
        !matches!(self, Self::ClassicalOnly)
    }

    /// Whether a classical session is a policy violation.
    pub fn requires_post_quantum(self) -> bool {
        matches!(self, Self::HybridRequired)
    }

    /// Whether a plaintext DM may be sent instead of an encrypted one.
    ///
    /// G4 fails closed at `OmemoManager::encrypt`, but the XMPP send path can
    /// fall back to a plaintext DM *before* any ciphertext exists — when the
    /// recipient device list is empty or a bundle lookup fails. `encrypt` is
    /// never reached on that path, so the policy check there does not run. A
    /// plaintext DM is the strongest possible downgrade: it is not even a
    /// classical session. Under [`Self::HybridRequired`] that fallback must not
    /// be produced either, or an operator who set `XMPP_ALLOW_PLAINTEXT_FALLBACK=1`
    /// together with `LUNARWING_OMEMO_KEX_POLICY=hybrid-required` would still
    /// send cleartext despite the fail-closed setting.
    ///
    /// `classical-only` is a migration escape hatch, so it keeps whatever the
    /// operator chose for `allow_plaintext_fallback`; only `hybrid-required`
    /// overrides that setting.
    pub fn permits_plaintext_fallback(self) -> bool {
        !self.requires_post_quantum()
    }

    /// Whether an inbound stanza that *claimed* OMEMO but failed may be
    /// reinterpreted as a plaintext message.
    ///
    /// This is the **receive rule**, and it is deliberately not the same
    /// decision as [`Self::permits_plaintext_fallback`]. That predicate
    /// governs what this daemon *emits*: refusing to produce cleartext. This
    /// one governs what it *accepts*. A stanza carrying an `<encrypted>`
    /// payload whose decryption or parse fails is not a plaintext message that
    /// happened to arrive in the clear — it is a negotiation this daemon
    /// attempted and lost. G4's own rule says a failed negotiation must never
    /// be silently reinterpreted as success, so under [`Self::HybridRequired`]
    /// the delivery must stop rather than fall through to the stanza body.
    ///
    /// Two inbound shapes must not be conflated. An **admitted ordinary
    /// plaintext DM** — a stanza that never claimed OMEMO — is not a
    /// negotiation this daemon performed; its `<body>` is read directly and
    /// neither this predicate nor `allow_plaintext_fallback` is consulted.
    /// A **fallback after an encrypted payload fails** is this predicate's
    /// case: there the channel setting and the policy both apply, and both
    /// must permit the delivery.
    pub fn permits_failed_negotiation_fallback(self) -> bool {
        !self.requires_post_quantum()
    }
}

/// Parse one policy name.
///
/// Kept separate from [`policy_from_env`] so the vocabulary can be tested
/// without touching the process environment, which several tests share.
pub fn parse_policy(value: &str) -> Result<OmemoKexPolicy, ()> {
    match value.trim().to_ascii_lowercase().as_str() {
        "hybrid-first" | "hybrid-preferred" => Ok(OmemoKexPolicy::HybridFirst),
        "hybrid-required" => Ok(OmemoKexPolicy::HybridRequired),
        "classical-only" => Ok(OmemoKexPolicy::ClassicalOnly),
        _ => Err(()),
    }
}

/// Parse [`OMEMO_KEX_POLICY_ENV`], distinguishing "unset" from "typo".
///
/// `Ok(None)` means unset or empty. Errors contain a fixed reason only.
pub fn policy_from_env() -> Result<Option<OmemoKexPolicy>, String> {
    match OmemoKexStartup::from_env() {
        OmemoKexStartup::Unset => Ok(None),
        OmemoKexStartup::Configured(policy) => Ok(Some(policy)),
        OmemoKexStartup::Invalid => Err(INVALID_POLICY_REASON.to_owned()),
    }
}

impl std::fmt::Display for OmemoKexPolicy {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::HybridFirst => "hybrid-first",
            Self::HybridRequired => "hybrid-required",
            Self::ClassicalOnly => "classical-only",
        })
    }
}

/// What startup resolved for the OMEMO key-establishment policy.
///
/// Keep only the classification so even `Debug` cannot expose rejected input.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OmemoKexStartup {
    Unset,
    Configured(OmemoKexPolicy),
    Invalid,
}

impl OmemoKexStartup {
    /// Resolve the report from [`OMEMO_KEX_POLICY_ENV`].
    pub fn from_env() -> Self {
        Self::resolve(std::env::var_os(OMEMO_KEX_POLICY_ENV).as_deref())
    }

    /// Only absent or blank values count as unset. A non-Unicode value is set
    /// and must trigger the same warning as an unrecognised policy name.
    fn resolve(raw: Option<&OsStr>) -> Self {
        let Some(raw) = raw else {
            return Self::Unset;
        };
        let Some(value) = raw.to_str() else {
            return Self::Invalid;
        };
        if value.trim().is_empty() {
            return Self::Unset;
        }
        parse_policy(value).map_or(Self::Invalid, Self::Configured)
    }

    pub fn policy(self) -> OmemoKexPolicy {
        match self {
            Self::Configured(policy) => policy,
            Self::Unset | Self::Invalid => OmemoKexPolicy::default(),
        }
    }
}

/// Report a resolved [`OmemoKexStartup`] once, at manager construction.
pub fn log_omemo_kex_startup(startup: OmemoKexStartup) {
    let policy = startup.policy();
    match startup {
        OmemoKexStartup::Invalid => tracing::warn!(
            reason = INVALID_POLICY_REASON,
            env = OMEMO_KEX_POLICY_ENV,
            %policy,
            "invalid OMEMO KEX policy; using default"
        ),
        OmemoKexStartup::Configured(_) => tracing::info!(
            env = OMEMO_KEX_POLICY_ENV,
            %policy,
            "OMEMO KEX policy in force"
        ),
        OmemoKexStartup::Unset => tracing::info!(
            env = OMEMO_KEX_POLICY_ENV,
            %policy,
            "OMEMO KEX policy not configured; default in force"
        ),
    }
}

/// What a negotiated key establishment means under a given policy.
///
/// Deliberately mirrors `TlsKexVerdict` in `ic/src/net/tls_kex.rs`, so the
/// inventory's three paths classify the same way.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OmemoKexVerdict {
    /// Post-quantum key establishment negotiated.
    PostQuantum,
    /// Classical negotiated and the policy tolerates it.
    ClassicalFallback,
    /// Classical negotiated under a policy that requires post-quantum.
    Downgraded,
}

impl OmemoKexVerdict {
    /// Whether this verdict must stop the message rather than proceed.
    pub fn is_violation(self) -> bool {
        matches!(self, Self::Downgraded)
    }
}

impl std::fmt::Display for OmemoKexVerdict {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::PostQuantum => "post-quantum",
            Self::ClassicalFallback => "classical-fallback",
            Self::Downgraded => "downgraded",
        })
    }
}

/// Classify what this path negotiated against `policy`.
///
/// `post_quantum` is the path's own [`OFFERS_POST_QUANTUM`] for a real
/// session; it is a parameter so the rule can be tested for the
/// post-quantum-true case that this path cannot yet produce.
pub fn classify_omemo_kex(policy: OmemoKexPolicy, post_quantum: bool) -> OmemoKexVerdict {
    if post_quantum {
        return OmemoKexVerdict::PostQuantum;
    }
    if policy.requires_post_quantum() {
        OmemoKexVerdict::Downgraded
    } else {
        OmemoKexVerdict::ClassicalFallback
    }
}

/// The negotiated algorithms to log for one classification.
///
/// Algorithm names only. There is no field here that could hold key material,
/// ciphertext or a session secret, and the type is not constructible from
/// anything but [`PROFILE`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
pub struct NegotiatedAlgorithms {
    /// The wire namespace this path speaks.
    pub namespace: &'static str,
    /// The key-agreement algorithm name.
    pub key_agreement: &'static str,
    /// The curve used for agreement.
    pub curve: &'static str,
    /// Whether post-quantum establishment was negotiated.
    pub post_quantum: bool,
}

impl NegotiatedAlgorithms {
    /// The algorithms this path negotiates today.
    pub const fn current() -> Self {
        Self {
            namespace: PROFILE.namespace,
            key_agreement: PROFILE.key_agreement,
            curve: PROFILE.curve,
            post_quantum: PROFILE.post_quantum,
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::LazyLock;

    use base64::{Engine as _, engine::general_purpose::STANDARD};

    use super::*;

    // Independent literals, no struct update: adding a field requires an
    // explicit decision here. Check each rendering even for negative controls.
    fn check_profile(profile: OmemoCryptoProfile, should_match: bool) {
        let allowed = OmemoCryptoProfile {
            namespace: "eu.siacs.conversations.axolotl",
            key_agreement: "X3DH + Double Ratchet",
            curve: "Curve25519",
            message_cipher: "AES-256-CBC (PKCS#7)",
            message_mac: "HMAC-SHA256",
            key_derivation: "HKDF-SHA256",
            bundle_signature: "Curvesig",
            payload_cipher: "AES-128-GCM",
            post_quantum: false,
        };

        assert_eq!(profile == allowed, should_match, "profile fields");
        assert_eq!(
            format!("{profile:?}") == format!("{allowed:?}"),
            should_match,
            "Debug rendering"
        );
        // Serializing `allowed` would silently accept a serde field rename.
        let allowed_json = serde_json::json!({
            "namespace": allowed.namespace,
            "key_agreement": allowed.key_agreement,
            "curve": allowed.curve,
            "message_cipher": allowed.message_cipher,
            "message_mac": allowed.message_mac,
            "key_derivation": allowed.key_derivation,
            "bundle_signature": allowed.bundle_signature,
            "payload_cipher": allowed.payload_cipher,
            "post_quantum": allowed.post_quantum,
        });
        assert_eq!(
            serde_json::to_value(profile).unwrap() == allowed_json,
            should_match,
            "JSON fields and values"
        );
    }

    #[test]
    fn profile_names_only_algorithms_and_never_key_material() {
        check_profile(PROFILE, true);
    }

    #[test]
    fn profile_pins_the_legacy_namespace_and_the_classical_curve() {
        assert_eq!(PROFILE.namespace, "eu.siacs.conversations.axolotl");
        assert_ne!(PROFILE.namespace, "urn:xmpp:omemo:2");
        assert_eq!(PROFILE.curve, "Curve25519");
        // `post_quantum` is guarded by the const assertion next to `PROFILE`,
        // which fails the build rather than a test if it is ever flipped.
    }

    #[test]
    fn routing_accepts_only_the_legacy_namespace() {
        assert_eq!(
            route_encrypted_namespace("eu.siacs.conversations.axolotl"),
            EncryptedRoute::Legacy
        );
    }

    #[test]
    fn routing_refuses_every_foreign_omemo_namespace() {
        // The namespaces a peer could plausibly send. Each must refuse rather
        // than reach the legacy session cipher or fall back to plaintext.
        for namespace in [
            "urn:xmpp:omemo:2",
            "urn:monocles:omemo-pq:1",
            "urn:xmpp:omemo:1",
            "eu.siacs.conversations.axolotl.devicelist",
            "eu.siacs.conversations.axolotl.bundles",
            "urn:lunarwing:omemo-pq:1",
            "",
        ] {
            assert_eq!(
                route_encrypted_namespace(namespace),
                EncryptedRoute::Unsupported,
                "namespace {namespace:?} must not route to the legacy stack"
            );
        }
    }

    #[test]
    fn routing_is_exact_and_not_a_prefix_or_suffix_match() {
        // A namespace that merely contains the legacy one must not be routed
        // to the legacy stack, in either direction.
        assert_eq!(
            route_encrypted_namespace("eu.siacs.conversations.axolotl "),
            EncryptedRoute::Unsupported
        );
        assert_eq!(
            route_encrypted_namespace("x.eu.siacs.conversations.axolotl"),
            EncryptedRoute::Unsupported
        );
        assert_eq!(
            route_encrypted_namespace("EU.SIACS.CONVERSATIONS.AXOLOTL"),
            EncryptedRoute::Unsupported
        );
    }

    #[test]
    fn discovery_advertises_exactly_the_namespace_the_router_accepts() {
        // The discovery half of G3 must not advertise a namespace the receive
        // path would refuse: a peer reading disco#info would otherwise start a
        // session this daemon cannot complete.
        for namespace in ADVERTISED_NAMESPACES {
            assert_eq!(
                route_encrypted_namespace(namespace),
                EncryptedRoute::Legacy,
                "advertised namespace {namespace:?} must route to the legacy stack"
            );
        }

        assert_eq!(ADVERTISED_NAMESPACES, [WIRE_NAMESPACE]);
    }

    #[test]
    fn discovery_refuses_every_foreign_omemo_namespace() {
        // Every namespace the routing test refuses must also be absent from
        // the advertised set, including the empty string and near-misses.
        for namespace in [
            "urn:xmpp:omemo:2",
            "urn:monocles:omemo-pq:1",
            "urn:xmpp:omemo:1",
            "eu.siacs.conversations.axolotl.devicelist",
            "eu.siacs.conversations.axolotl.bundles",
            "urn:lunarwing:omemo-pq:1",
            "eu.siacs.conversations.axolotl ",
            "x.eu.siacs.conversations.axolotl",
            "EU.SIACS.CONVERSATIONS.AXOLOTL",
            "",
        ] {
            assert!(
                !advertises_namespace(namespace),
                "namespace {namespace:?} must not be advertised"
            );
        }
    }

    #[test]
    fn discovery_never_advertises_post_quantum_omemo() {
        // Nothing here can negotiate a post-quantum session, so advertising a
        // PQ feature would be a claim the receive path cannot honour.
        assert!(!advertises_post_quantum_omemo());
        assert!(!advertises_post_quantum_omemo() && !OFFERS_POST_QUANTUM);

        let features = advertised_omemo_features();
        assert_eq!(features, vec![WIRE_NAMESPACE.to_string()]);
        assert!(!features.iter().any(|f| f == PQ_CAPABILITY_FEATURE));
    }

    #[test]
    fn a_peer_advertising_the_legacy_namespace_is_recognised() {
        let peer = PeerOmemoCapabilities::from_features([WIRE_NAMESPACE]);

        assert!(peer.legacy_namespace);
        assert!(!peer.claims_post_quantum);
        assert!(!peer.is_empty());
    }

    #[test]
    fn a_peer_claiming_post_quantum_is_recorded_without_becoming_a_capability() {
        // Every diagnostic name the peer's specification lists, plus the
        // namespace itself. Each is a claim and nothing more.
        for feature in PEER_PQ_DIAGNOSTIC_FEATURES {
            let peer = PeerOmemoCapabilities::from_features([feature]);

            assert!(
                peer.claims_post_quantum,
                "feature {feature:?} must be read as a PQ claim"
            );
            assert!(
                !peer.legacy_namespace,
                "feature {feature:?} must not read as the legacy namespace"
            );
        }
    }

    #[test]
    fn peer_discovery_matching_is_exact_and_never_a_substring() {
        // A near-miss must not become a claim in either direction, on the same
        // terms the outbound advertisement uses.
        for feature in [
            "eu.siacs.conversations.axolotl ",
            "x.eu.siacs.conversations.axolotl",
            "EU.SIACS.CONVERSATIONS.AXOLOTL",
            "eu.siacs.conversations.axolotl.bundles",
            "urn:monocles:omemo-pq:1:bundles",
            "urn:monocles:omemo-pq:2",
            "urn:monocles:omemo-pq:1:pqxdh ",
            "urn:xmpp:omemo:2",
            "",
        ] {
            let peer = PeerOmemoCapabilities::from_features([feature]);

            assert!(
                peer.is_empty(),
                "feature {feature:?} must not be read as an OMEMO claim"
            );
        }
    }

    #[test]
    fn a_peer_advertising_nothing_omemo_is_empty() {
        let peer = PeerOmemoCapabilities::from_features([
            "http://jabber.org/protocol/disco#info",
            "urn:xmpp:ping",
            "urn:xmpp:omemo:2",
        ]);

        assert!(peer.is_empty());
    }

    #[test]
    fn a_peer_claim_never_turns_a_classical_session_into_a_negotiated_one() {
        // The downgrade rule G3 asks for, stated against the signal: a peer
        // claiming post-quantum support does not make this path's classical
        // session a fallback. Under `hybrid-required` it is still a violation,
        // so a failed post-quantum expectation is never reported as success.
        let claiming = PeerOmemoCapabilities::from_features([
            WIRE_NAMESPACE,
            PEER_PQ_NAMESPACE,
            "urn:monocles:omemo-pq:1:pqxdh",
        ]);
        let classical = PeerOmemoCapabilities::from_features([WIRE_NAMESPACE]);

        assert!(claiming.claims_post_quantum && claiming.legacy_namespace);
        assert!(!classical.claims_post_quantum);

        for peer in [claiming, classical] {
            assert_eq!(
                peer.downgrade_verdict(OmemoKexPolicy::HybridRequired, OFFERS_POST_QUANTUM),
                OmemoKexVerdict::Downgraded,
                "a classical session under hybrid-required must stay a violation"
            );
            assert!(peer.refuses_send(OmemoKexPolicy::HybridRequired, OFFERS_POST_QUANTUM));
        }
    }

    #[test]
    fn the_downgrade_verdict_matches_the_classifier_for_every_policy() {
        // Reading a peer's signal must not change the classification the G4
        // rule already produces: the two agree by construction.
        let claiming = PeerOmemoCapabilities::from_features([PEER_PQ_NAMESPACE]);

        for policy in [
            OmemoKexPolicy::HybridFirst,
            OmemoKexPolicy::HybridRequired,
            OmemoKexPolicy::ClassicalOnly,
        ] {
            for post_quantum in [false, true] {
                assert_eq!(
                    claiming.downgrade_verdict(policy, post_quantum),
                    classify_omemo_kex(policy, post_quantum),
                    "policy {policy} post_quantum {post_quantum}"
                );
            }
        }
    }

    #[test]
    fn a_peer_claim_is_never_advertised_back_and_never_routed() {
        // Reading a peer's claim must not make this daemon publish or accept
        // one: the outbound advertisement and the router stay classical.
        assert!(!advertises_namespace(PEER_PQ_NAMESPACE));
        assert_eq!(
            route_encrypted_namespace(PEER_PQ_NAMESPACE),
            EncryptedRoute::Unsupported
        );
        for feature in PEER_PQ_DIAGNOSTIC_FEATURES {
            assert!(!advertised_omemo_features().iter().any(|f| f == feature));
        }
    }

    /// Definitions that must stay behind `cfg(test)`, each written as the
    /// prefix its own definition line starts with.
    const TEST_ONLY_DEFINITIONS: [&str; 4] = [
        "pub struct PeerOmemoCapabilities",
        "impl PeerOmemoCapabilities",
        "pub const PEER_PQ_NAMESPACE",
        "pub const PEER_PQ_DIAGNOSTIC_FEATURES",
    ];

    /// The attribute that must appear in each gated definition's own
    /// attribute block.
    const TEST_ONLY_ATTRIBUTE: &str = "#[cfg(test)]";

    /// The line that opens this module's `#[cfg(test)] mod tests` block.
    const TESTS_MODULE_LINE: &str = "mod tests {";

    /// Names no other module may reference, because none of them exist in a
    /// production build.
    const TEST_ONLY_NAMES: [&str; 3] = [
        "PeerOmemoCapabilities",
        "PEER_PQ_NAMESPACE",
        "PEER_PQ_DIAGNOSTIC_FEATURES",
    ];

    /// The lines of this module's own source, in file order.
    fn this_module_source() -> Vec<String> {
        let path =
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src/channels/xmpp/omemo/pq.rs");
        let source = std::fs::read_to_string(&path)
            .unwrap_or_else(|error| panic!("cannot read {}: {error}", path.display()));
        source.lines().map(str::to_string).collect()
    }

    /// The lines of this module that a production build compiles: everything
    /// before its own `#[cfg(test)] mod tests` block.
    ///
    /// Scanning only this region is what keeps the check from matching the
    /// needles and prose that state the boundary, which live in the test module
    /// below and are not production code.
    fn production_source() -> Vec<String> {
        let lines = this_module_source();
        let tests_start = lines
            .iter()
            .position(|line| line.trim() == TESTS_MODULE_LINE)
            .unwrap_or_else(|| panic!("this module must still declare {TESTS_MODULE_LINE}"));
        lines.into_iter().take(tests_start).collect()
    }

    /// The definitions this module gates, and the lines they are defined on.
    ///
    /// Panics when a definition is missing, so the boundary cannot pass
    /// vacuously by a definition being renamed or moved out of the region.
    fn gated_definition_lines(lines: &[String]) -> Vec<(String, usize)> {
        TEST_ONLY_DEFINITIONS
            .iter()
            .map(|definition| {
                let index = lines
                    .iter()
                    .position(|line| line.trim_start().starts_with(definition))
                    .unwrap_or_else(|| {
                        panic!("{definition} must be defined in this module's production region")
                    });
                ((*definition).to_string(), index)
            })
            .collect()
    }

    /// Whether the contiguous attribute block directly above `index` contains
    /// `TEST_ONLY_ATTRIBUTE`.
    ///
    /// Attributes may sit in any order among themselves — `#[cfg(test)]` and
    /// `#[derive(..)]` above a struct are both attributes of that struct — so
    /// the check walks the whole block rather than only the line above. It
    /// stops at the first line that is not an attribute, which keeps an
    /// attribute belonging to an unrelated item from satisfying it.
    fn has_test_only_attribute(lines: &[String], index: usize) -> bool {
        let mut cursor = index;
        while cursor > 0 {
            cursor -= 1;
            let above = lines[cursor].trim();
            if above == TEST_ONLY_ATTRIBUTE {
                return true;
            }
            if !above.starts_with("#[") || !above.ends_with(']') {
                return false;
            }
        }
        false
    }

    /// Every `.rs` file under `root`, recursively.
    fn rust_sources_under(root: &std::path::Path) -> Vec<std::path::PathBuf> {
        let mut sources = Vec::new();
        let Ok(entries) = std::fs::read_dir(root) else {
            return sources;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                sources.extend(rust_sources_under(&path));
            } else if path.extension().is_some_and(|extension| extension == "rs") {
                sources.push(path);
            }
        }
        sources
    }

    /// Skip blanks and whole-line `//` comments (including `///` and `//!`).
    /// Search the rest of each line as text, including trailing comments.
    fn outside_reference_lines(source: &str) -> impl Iterator<Item = (usize, &str)> {
        source.lines().enumerate().filter_map(|(index, line)| {
            let line = line.trim();
            if line.is_empty() || line.starts_with("//") {
                return None;
            }
            TEST_ONLY_NAMES
                .iter()
                .any(|name| line.contains(name))
                .then_some((index + 1, line))
        })
    }

    /// Every line outside this module that names a test-only item, with its
    /// location, together with how many files were read.
    fn outside_references() -> (Vec<String>, usize) {
        let source_root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
        let this_module = source_root.join("channels/xmpp/omemo/pq.rs");

        let mut offenders = Vec::new();
        let mut scanned = 0usize;
        for path in rust_sources_under(&source_root) {
            if path == this_module {
                continue;
            }
            let Ok(source) = std::fs::read_to_string(&path) else {
                continue;
            };
            scanned += 1;
            for (number, line) in outside_reference_lines(&source) {
                offenders.push(format!("{}:{number}: {line}", path.display()));
            }
        }
        (offenders, scanned)
    }

    #[test]
    fn the_outside_reference_scan_covers_trailing_comments_and_skips_whole_lines() {
        let source = [
            "const N: u8 = 1; // PeerOmemoCapabilities",
            "    // PEER_PQ_DIAGNOSTIC_FEATURES",
            "/// PeerOmemoCapabilities",
            "\t//! PEER_PQ_NAMESPACE",
            "",
            "let c = PeerOmemoCapabilities::default();",
            "use super::pq::PEER_PQ_NAMESPACE;",
            "/* PEER_PQ_DIAGNOSTIC_FEATURES */",
            r#"let label = "PEER_PQ_NAMESPACE";"#,
            "let other = 1;",
        ]
        .join("\n");
        let flagged: Vec<_> = outside_reference_lines(&source)
            .map(|(number, _)| number)
            .collect();
        assert_eq!(flagged, [1, 6, 7, 8, 9]);
    }

    #[test]
    fn the_peer_reader_is_compiled_only_under_cfg_test() {
        // The boundary G3's wiring readiness asks for: a production build must
        // not be able to name the reader at all, so wiring a peer's
        // `disco#info` into a send or receive decision fails to compile
        // instead of passing a review.
        let lines = production_source();
        let definitions = gated_definition_lines(&lines);

        for (definition, index) in definitions {
            assert!(
                has_test_only_attribute(&lines, index),
                "{definition} must carry {TEST_ONLY_ATTRIBUTE} in its own attribute block"
            );
        }
    }

    #[test]
    fn the_gate_check_fails_for_an_ungated_definition() {
        // A control that cannot fail is not a control. This checks the checker
        // against a definition whose gate is missing, and against one whose
        // gate belongs to an unrelated item above it, so the boundary test
        // above cannot pass vacuously.
        let ungated = vec![
            "pub struct Unrelated;".to_string(),
            "pub struct PeerOmemoCapabilities {".to_string(),
        ];
        assert!(!has_test_only_attribute(&ungated, 1));

        let borrowed_attribute = vec![
            "#[cfg(test)]".to_string(),
            "pub struct Unrelated;".to_string(),
            "pub struct PeerOmemoCapabilities {".to_string(),
        ];
        assert!(!has_test_only_attribute(&borrowed_attribute, 2));

        let gated = vec![
            "#[cfg(test)]".to_string(),
            "#[derive(Debug)]".to_string(),
            "pub struct PeerOmemoCapabilities {".to_string(),
        ];
        assert!(has_test_only_attribute(&gated, 2));
    }

    #[test]
    fn no_module_outside_this_one_names_the_peer_reader() {
        // The negative control. `grep` proves this holds today; this test
        // keeps it true, so a production caller cannot reappear silently.
        let (offenders, scanned) = outside_references();

        assert!(
            scanned > 100,
            "the scan must cover the source tree, not a handful of files"
        );
        assert!(
            offenders.is_empty(),
            "no module may name the test-only peer reader: {offenders:?}"
        );
    }

    /// Definitions of the per-conversation stack selection, each written as the
    /// prefix its own definition line starts with.
    const STACK_SELECTION_DEFINITIONS: [&str; 3] = [
        "pub(super) const TEST_SECOND_PROFILE_TAG",
        "pub(super) enum ConversationStack",
        "impl ConversationStack {",
    ];

    /// Names that may appear outside this module only inside a test-only
    /// module: the harness in `store.rs` uses them, a production build cannot
    /// name them at all.
    const STACK_SELECTION_NAMES: [&str; 2] = ["ConversationStack", "TEST_SECOND_PROFILE_TAG"];

    /// The nearest module-opening line above `index`.
    ///
    /// The harness keeps every reference inside one `#[cfg(test)]` module with
    /// no nested module, so this is the module a reference belongs to.
    fn enclosing_module_line(lines: &[String], index: usize) -> Option<usize> {
        const MODULE_PREFIXES: [&str; 5] = [
            "mod ",
            "pub mod ",
            "pub(crate) mod ",
            "pub(super) mod ",
            "pub(in ",
        ];
        let mut cursor = index;
        while cursor > 0 {
            cursor -= 1;
            let line = lines[cursor].trim();
            if line.ends_with('{') && MODULE_PREFIXES.iter().any(|p| line.starts_with(p)) {
                return Some(cursor);
            }
        }
        None
    }

    #[test]
    fn the_conversation_stack_definitions_stay_behind_cfg_test() {
        let lines = production_source();
        let mut checked = 0usize;
        for definition in STACK_SELECTION_DEFINITIONS {
            let Some(index) = lines
                .iter()
                .position(|line| line.trim_start().starts_with(definition))
            else {
                continue;
            };
            checked += 1;
            assert!(
                has_test_only_attribute(&lines, index),
                "{definition} must carry {TEST_ONLY_ATTRIBUTE} in its own attribute block"
            );
        }
        assert!(
            checked >= 3,
            "the stack selection definitions must still exist in this module: {checked}"
        );
    }

    #[test]
    fn every_outside_reference_to_the_conversation_stack_is_test_only() {
        // Unlike the peer reader, these names are used by the harness in
        // `store.rs` and `mod.rs` — inside test-only modules. A production
        // reference would not compile, and this keeps the property visible.
        let source_root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
        let mut offenders = Vec::new();
        let mut files = 0usize;

        for path in rust_sources_under(&source_root) {
            if path.ends_with("channels/xmpp/omemo/pq.rs") {
                continue;
            }
            let Ok(source) = std::fs::read_to_string(&path) else {
                continue;
            };
            files += 1;
            let lines: Vec<String> = source.lines().map(str::to_string).collect();
            for (index, line) in lines.iter().enumerate() {
                let trimmed = line.trim();
                if trimmed.is_empty() || trimmed.starts_with("//") {
                    continue;
                }
                if !STACK_SELECTION_NAMES.iter().any(|name| line.contains(name)) {
                    continue;
                }
                let test_only = enclosing_module_line(&lines, index)
                    .is_some_and(|module| has_test_only_attribute(&lines, module));
                if !test_only {
                    offenders.push(format!("{}:{}: {trimmed}", path.display(), index + 1));
                }
            }
        }

        assert!(files > 100, "the scan must cover the source tree");
        assert!(
            offenders.is_empty(),
            "the stack selection may only be named inside a test-only module: {offenders:?}"
        );
    }

    #[test]
    fn the_enclosing_module_control_rejects_a_production_reference() {
        // A control that cannot fail is not a control: a reference under a
        // module without the gate must be reported, one under a gated module
        // must not, and a reference with no enclosing module must be reported.
        let ungated = vec![
            "mod harness {".to_string(),
            "    let stack = ConversationStack::Legacy;".to_string(),
        ];
        let gated = vec![
            "#[cfg(test)]".to_string(),
            "mod harness {".to_string(),
            "    let stack = ConversationStack::Legacy;".to_string(),
        ];
        let toplevel = vec!["let stack = ConversationStack::Legacy;".to_string()];

        let ungated_module = enclosing_module_line(&ungated, 1);
        assert!(!ungated_module.is_some_and(|line| has_test_only_attribute(&ungated, line)));

        let gated_module = enclosing_module_line(&gated, 2);
        assert!(gated_module.is_some_and(|line| has_test_only_attribute(&gated, line)));

        assert!(enclosing_module_line(&toplevel, 0).is_none());
    }

    #[test]
    fn a_conversation_stack_label_round_trips_and_refuses_unknown_names() {
        for stack in ConversationStack::ALL {
            assert_eq!(ConversationStack::from_label(stack.as_str()), Some(stack));
        }
        assert_eq!(
            ConversationStack::Legacy.as_str(),
            PROFILE_TAG,
            "the selection label must be the profile tag of the store it names"
        );
        for label in [
            "",
            "legacy-omemo-0.3.0 ",
            "Legacy-Omemo-0.3.0",
            "urn:monocles:omemo-pq:1",
            "omemo-pq-1",
            TEST_PRIOR_PROFILE,
        ] {
            assert_eq!(
                ConversationStack::from_label(label),
                None,
                "label {label:?} must not name a stack this build can serve"
            );
        }
    }

    #[test]
    fn the_second_stack_profile_is_neither_served_nor_migrated_by_this_path() {
        // The legacy stack must never serve records written under the second
        // stack's tag, and must never rewrite its own store into it.
        assert!(!serves_profile(TEST_SECOND_PROFILE_TAG));
        assert!(!can_migrate_profile(TEST_SECOND_PROFILE_TAG));
        assert_ne!(TEST_SECOND_PROFILE_TAG, PROFILE_TAG);
        assert_ne!(TEST_SECOND_PROFILE_TAG, TEST_PRIOR_PROFILE);
    }

    #[test]
    fn advertised_features_carry_names_and_never_key_material() {
        let features = advertised_omemo_features();
        assert!(!features.is_empty());

        // Every advertised feature is a namespace name; none can hold key
        // material because the set is built from `&'static str` constants.
        for feature in &features {
            assert!(feature.starts_with("eu.siacs.") || feature == PQ_CAPABILITY_FEATURE);
            assert!(!feature.contains("BEGIN"));
            assert!(!feature.contains("PRIVATE"));
        }

        // The advertised set is derived from the same list the router uses,
        // so the two cannot drift into disagreeing.
        assert_eq!(features.len(), ADVERTISED_NAMESPACES.len());
    }

    #[test]
    fn profile_distinguishes_the_message_cipher_from_the_payload_cipher() {
        assert_ne!(PROFILE.message_cipher, PROFILE.payload_cipher);
    }

    #[test]
    fn the_profile_tag_serves_only_this_path_and_no_other_profile() {
        assert!(serves_profile(PROFILE_TAG));
        assert!(!can_migrate_profile(PROFILE_TAG));
        assert!(!serves_profile(TEST_PRIOR_PROFILE));
        assert!(can_migrate_profile(TEST_PRIOR_PROFILE));
        for tag in [
            "omemo-pq-1",
            "urn:xmpp:omemo:2",
            "urn:monocles:omemo-pq:1",
            "legacy-omemo-0.3.0 ",
            "Legacy-Omemo-0.3.0",
            "",
        ] {
            assert!(
                !serves_profile(tag),
                "tag {tag:?} must not be served by the legacy stack"
            );
            assert!(!can_migrate_profile(tag));
        }
    }

    #[test]
    fn the_profile_tag_names_the_namespace_this_path_publishes_under() {
        assert_eq!(
            (WIRE_NAMESPACE, PROFILE_TAG),
            ("eu.siacs.conversations.axolotl", "legacy-omemo-0.3.0")
        );
    }

    #[test]
    fn profile_rejects_key_material_in_algorithm_fields() {
        // Generate both encodings of bytes 0..31 and keep them alive for the
        // profile's &'static str fields without embedding key-shaped literals.
        static ENCODED: LazyLock<(String, String)> = LazyLock::new(|| {
            let bytes: Vec<u8> = (0..32).collect();
            (STANDARD.encode(&bytes), hex::encode(bytes))
        });
        let (base64, hex) = &*ENCODED;
        let with_base64 = OmemoCryptoProfile {
            key_derivation: base64,
            ..PROFILE
        };
        let with_hex = OmemoCryptoProfile {
            bundle_signature: hex,
            ..PROFILE
        };

        check_profile(with_base64, false);
        check_profile(with_hex, false);
    }

    #[test]
    fn policy_names_match_the_inventory_scale() {
        assert_eq!(OmemoKexPolicy::default(), OmemoKexPolicy::HybridFirst);
        assert_eq!(OmemoKexPolicy::HybridFirst.to_string(), "hybrid-first");
        assert_eq!(
            OmemoKexPolicy::HybridRequired.to_string(),
            "hybrid-required"
        );
        assert_eq!(OmemoKexPolicy::ClassicalOnly.to_string(), "classical-only");
        assert!(!OmemoKexPolicy::ClassicalOnly.offers_post_quantum());
        assert!(OmemoKexPolicy::HybridRequired.requires_post_quantum());
        assert!(!OmemoKexPolicy::HybridFirst.requires_post_quantum());
    }

    #[test]
    fn hybrid_required_refuses_plaintext_fallback_regardless_of_channel_setting() {
        // G4's fail-closed guarantee is only real if the plaintext DM fallback
        // is refused too: that path never reaches `encrypt`, so it would
        // otherwise send cleartext under a policy that demands post-quantum.
        assert!(!OmemoKexPolicy::HybridRequired.permits_plaintext_fallback());

        // The other two leave the operator's `allow_plaintext_fallback`
        // setting alone; `classical-only` is explicitly a migration hatch.
        assert!(OmemoKexPolicy::HybridFirst.permits_plaintext_fallback());
        assert!(OmemoKexPolicy::ClassicalOnly.permits_plaintext_fallback());
    }

    #[test]
    fn plaintext_fallback_rule_agrees_with_the_requires_post_quantum_predicate() {
        for policy in [
            OmemoKexPolicy::HybridFirst,
            OmemoKexPolicy::HybridRequired,
            OmemoKexPolicy::ClassicalOnly,
        ] {
            assert_eq!(
                policy.permits_plaintext_fallback(),
                !policy.requires_post_quantum(),
                "{policy} must keep the two predicates consistent"
            );
        }
    }

    #[test]
    fn hybrid_required_refuses_reinterpreting_a_failed_inbound_negotiation() {
        // The receive rule: a stanza that claimed OMEMO and failed is a
        // negotiation this daemon lost, not a plaintext message. Under
        // `hybrid-required` it must not be delivered from the stanza body.
        assert!(!OmemoKexPolicy::HybridRequired.permits_failed_negotiation_fallback());

        // `classical-only` is the documented migration hatch and `hybrid-first`
        // is the default, so both still defer to `allow_plaintext_fallback`.
        assert!(OmemoKexPolicy::HybridFirst.permits_failed_negotiation_fallback());
        assert!(OmemoKexPolicy::ClassicalOnly.permits_failed_negotiation_fallback());
    }

    #[test]
    fn receive_rule_agrees_with_the_requires_post_quantum_predicate() {
        for policy in [
            OmemoKexPolicy::HybridFirst,
            OmemoKexPolicy::HybridRequired,
            OmemoKexPolicy::ClassicalOnly,
        ] {
            assert_eq!(
                policy.permits_failed_negotiation_fallback(),
                !policy.requires_post_quantum(),
                "{policy} must keep the receive rule consistent with G4"
            );
        }
    }

    #[test]
    fn hybrid_required_never_reinterprets_classical_as_success() {
        // G4: a classical result under hybrid-required is a violation, and it
        // is the *only* case that stops the message.
        let verdict = classify_omemo_kex(OmemoKexPolicy::HybridRequired, false);
        assert_eq!(verdict, OmemoKexVerdict::Downgraded);
        assert!(verdict.is_violation());

        for policy in [OmemoKexPolicy::HybridFirst, OmemoKexPolicy::ClassicalOnly] {
            let verdict = classify_omemo_kex(policy, false);
            assert_eq!(verdict, OmemoKexVerdict::ClassicalFallback);
            assert!(!verdict.is_violation(), "{policy} must tolerate classical");
        }
    }

    #[test]
    fn post_quantum_result_is_never_a_downgrade() {
        for policy in [
            OmemoKexPolicy::HybridFirst,
            OmemoKexPolicy::HybridRequired,
            OmemoKexPolicy::ClassicalOnly,
        ] {
            let verdict = classify_omemo_kex(policy, true);
            assert_eq!(verdict, OmemoKexVerdict::PostQuantum, "{policy}");
            assert!(!verdict.is_violation(), "{policy}");
        }
    }

    #[test]
    fn this_path_classifies_as_classical_under_every_policy() {
        // The point of the const assertion beside PROFILE: whatever the
        // operator asks for, the shipped path negotiates classical. Only the
        // verdict differs.
        assert_eq!(
            classify_omemo_kex(OmemoKexPolicy::HybridFirst, OFFERS_POST_QUANTUM),
            OmemoKexVerdict::ClassicalFallback
        );
        assert_eq!(
            classify_omemo_kex(OmemoKexPolicy::HybridRequired, OFFERS_POST_QUANTUM),
            OmemoKexVerdict::Downgraded
        );
    }

    #[test]
    fn negotiated_algorithms_carry_names_and_never_key_material() {
        let negotiated = NegotiatedAlgorithms::current();
        assert_eq!(negotiated.namespace, WIRE_NAMESPACE);
        assert_eq!(negotiated.key_agreement, KEY_AGREEMENT_ALGORITHM);
        assert_eq!(negotiated.curve, KEY_AGREEMENT_CURVE);
        assert!(!negotiated.post_quantum);

        // A Debug rendering is what a log line would carry; it must not be
        // able to hold anything but these four names/flags.
        let rendered = format!("{negotiated:?}");
        assert!(rendered.contains(WIRE_NAMESPACE));
        assert!(rendered.contains(KEY_AGREEMENT_CURVE));
        assert!(!rendered.contains("BEGIN"));
        assert!(!rendered.contains("PRIVATE"));
    }

    #[test]
    fn policy_vocabulary_is_parsed_without_touching_the_environment() {
        // The process environment is shared with the manager tests, so the
        // vocabulary is pinned here rather than through `set_var`.
        assert_eq!(
            parse_policy("hybrid-first"),
            Ok(OmemoKexPolicy::HybridFirst)
        );
        assert_eq!(
            parse_policy("hybrid-preferred"),
            Ok(OmemoKexPolicy::HybridFirst)
        );
        assert_eq!(
            parse_policy("hybrid-required"),
            Ok(OmemoKexPolicy::HybridRequired)
        );
        assert_eq!(
            parse_policy("  CLASSICAL-ONLY "),
            Ok(OmemoKexPolicy::ClassicalOnly)
        );

        // An unrecognised value must not silently become a policy that passes.
        assert_eq!(parse_policy("hybrid-requried"), Err(()));
        assert_eq!(parse_policy(""), Err(()));
        assert_eq!(parse_policy("pq"), Err(()));
    }

    #[test]
    fn startup_agrees_with_the_environment_accessors() {
        let startup = OmemoKexStartup::from_env();
        assert_eq!(OmemoKexPolicy::from_env(), startup.policy());
        match policy_from_env() {
            Ok(None) => assert_eq!(startup, OmemoKexStartup::Unset),
            Ok(Some(policy)) => assert_eq!(startup, OmemoKexStartup::Configured(policy)),
            Err(reason) => {
                assert_eq!(startup, OmemoKexStartup::Invalid);
                assert_eq!(reason, "invalid-input");
            }
        }
    }

    #[test]
    fn startup_resolves_unset_and_empty_to_the_default_without_reporting() {
        for raw in [None, Some(""), Some("   ")] {
            let startup = OmemoKexStartup::resolve(raw.map(OsStr::new));
            assert_eq!(startup, OmemoKexStartup::Unset);
            assert_eq!(startup.policy(), OmemoKexPolicy::HybridFirst);
        }
    }

    #[test]
    fn startup_reports_a_configured_policy_as_in_force() {
        for (name, policy) in [
            ("hybrid-first", OmemoKexPolicy::HybridFirst),
            ("hybrid-preferred", OmemoKexPolicy::HybridFirst),
            ("  Hybrid-Required ", OmemoKexPolicy::HybridRequired),
            ("classical-only", OmemoKexPolicy::ClassicalOnly),
        ] {
            let startup = OmemoKexStartup::resolve(Some(OsStr::new(name)));
            assert_eq!(startup, OmemoKexStartup::Configured(policy));
            assert_eq!(startup.policy(), policy);
        }
    }

    #[test]
    fn startup_reports_a_typo_without_promoting_it_to_a_stricter_policy() {
        let startup = OmemoKexStartup::resolve(Some(OsStr::new("hybrid-requried")));
        assert_eq!(startup, OmemoKexStartup::Invalid);
        assert_eq!(startup.policy(), OmemoKexPolicy::HybridFirst);
    }

    fn assert_invalid_startup_is_redacted(raw: &OsStr) {
        let startup = OmemoKexStartup::resolve(Some(raw));
        assert!(!format!("{startup:?}").contains("synthetic-policy-marker"));
        assert_eq!(startup, OmemoKexStartup::Invalid);
        assert_eq!(startup.policy(), OmemoKexPolicy::HybridFirst);

        let log = tempfile::NamedTempFile::new().unwrap();
        let subscriber = tracing_subscriber::fmt()
            .with_ansi(false)
            .with_writer(log.reopen().unwrap())
            .finish();
        tracing::subscriber::with_default(subscriber, || log_omemo_kex_startup(startup));
        let warning = std::fs::read_to_string(log.path()).unwrap();
        assert_eq!(warning.matches("WARN").count(), 1);
        assert!(warning.contains("LUNARWING_OMEMO_KEX_POLICY"));
        assert!(warning.contains("invalid-input"));
        assert!(warning.contains("policy=hybrid-first"));
        assert!(!warning.contains("synthetic-policy-marker"));
    }

    #[test]
    fn startup_warning_and_debug_omit_rejected_input() {
        assert_invalid_startup_is_redacted(OsStr::new("synthetic-policy-marker"));
    }

    #[cfg(unix)]
    #[test]
    fn startup_warns_for_non_unicode_input_without_echoing_it() {
        use std::os::unix::ffi::OsStrExt;

        assert_invalid_startup_is_redacted(OsStr::from_bytes(b"synthetic-policy-marker\xff"));
    }
}
