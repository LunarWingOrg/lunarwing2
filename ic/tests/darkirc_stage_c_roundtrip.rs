//! Isolated, test-only Stage C round-trip driver with synthetic peers.
//!
//! This driver is the caller half of Stage C. It drives the real public key
//! manager API — no test-only library entry point, no library change — and it
//! measures the bidirectional encrypted-DM round trip itself, so the
//! attestation it hands to `confirm_verification` is a measured verdict rather
//! than a local health claim.
//!
//! Isolation contract:
//!
//! * Every test is `#[ignore]`d and refuses to run unless
//!   `LUNARWING_DARKIRC_STAGE_C_SANDBOX=1` is set, because `TenantPaths` only
//!   resolves the production `/home/<tenant>/lunarwing/state/darkirc` path.
//! * `ic/scripts/live-tests/darkirc-stage-c-roundtrip.sh` runs this file inside
//!   a private mount namespace with a fresh, empty directory bound over `/home`.
//! * The production command surface is unchanged: no helper verb and no mt-admin
//!   subcommand is added for Stage C. The harness asserts that separately.
//!
//! The peers are synthetic: real x25519 keypairs, real ECDH, real HKDF and
//! AES-GCM, with keys installed through the normal Stage A/B path. No daemon,
//! adapter or network listener is involved.

#![cfg(unix)]

use std::error::Error;
use std::fs;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};

use aes_gcm::aead::{Aead, KeyInit};
use aes_gcm::{Aes256Gcm, Key, Nonce};
use hkdf::Hkdf;
use lunarwing::darkirc_key_manager::{
    ActivationHealth, ActivationOutcome, CompatibilityAttestation, CompleteExchange,
    DEFAULT_OFFER_TTL_SECONDS, ExchangeState, KeyManagerError, Ledger, MAX_CLOCK_SKEW_SECONDS,
    MIGRATION_GENERATOR_PROFILE, MIGRATION_KEY_FORMAT, MIGRATION_SOURCE_REVISION, PrepareExchange,
    PublicFingerprint, ROUNDTRIP_SCHEMA, RespondExchange, RoundTripAttestation, RoundTripOutcome,
    TenantPaths, VERIFICATION_WINDOW_SECONDS, VerificationIntent, VerificationOutcome,
    activation_config_digest, begin_activation, begin_verification, complete_exchange,
    confirm_activation_verified, confirm_verification, migration_ready, prepare_exchange,
    read_verification_intent, recover, respond_exchange, retire_verification, update_baseline,
};
use sha2::{Digest, Sha256};
use x25519_dalek::{PublicKey as X25519PublicKey, StaticSecret};

type DriverResult<T> = Result<T, Box<dyn Error>>;

/// Synthetic clock base. Every timestamp in this driver is derived from it, so
/// no test depends on wall-clock time or on a live exchange TTL.
const NOW: i64 = 1_700_000_000;

/// The baseline both synthetic tenants start from.
const BASELINE: &str = "irc_listen = \"tcp://127.0.0.1:21001\"\n\n[rpc]\nrpc_listen = \"tcp://127.0.0.1:21002\"\n\n[net]\noutbound_connections = 7\n";

/// Domain separator for this driver's own DM key schedule. It is deliberately
/// not a production separator: nothing here is a production code path.
const DRIVER_KDF_DOMAIN: &str = "lunarwing.darkirc.stage-c.driver.v1";

const NONCE_OUTBOUND: [u8; 12] = [0x11; 12];
const NONCE_INBOUND: [u8; 12] = [0x22; 12];

/// One synthetic tenant rooted at the production path shape.
struct Tenant {
    name: String,
    scope: String,
    paths: TenantPaths,
    dir: PathBuf,
}

impl Tenant {
    /// Create a disposable tenant directory and resolve its production paths.
    fn create(name: &str) -> DriverResult<Self> {
        require_sandbox()?;
        let home = Path::new("/home").join(name);
        // Fixed names must never reuse or change permissions on an existing tree.
        fs::create_dir(&home)?;
        let dir = home.join("lunarwing/state/darkirc");
        fs::create_dir_all(&dir)?;
        secure_tenant_tree(&dir)?;
        let metadata = fs::metadata(&dir)?;
        let paths = TenantPaths::for_tenant(name, Some(metadata.uid()), Some(metadata.gid()))?;
        let scope = scope_for(name);
        let tenant = Self {
            name: name.to_owned(),
            scope,
            paths,
            dir,
        };
        tenant.seed_baseline()?;
        Ok(tenant)
    }

    fn seed_baseline(&self) -> DriverResult<()> {
        update_baseline(&self.paths, &self.scope, BASELINE.as_bytes())?;
        Ok(())
    }

    fn config(&self) -> DriverResult<String> {
        Ok(fs::read_to_string(self.dir.join("darkirc_config.toml"))?)
    }

    fn ledger_bytes(&self) -> DriverResult<Vec<u8>> {
        Ok(fs::read(self.dir.join("key-exchange/ledger.json"))?)
    }

    /// This tenant's ledger, read straight from disk.
    ///
    /// `read_ledger` and `inspect_contacts` deliberately refuse while an intent
    /// holds its bounded rollback snapshot, because they only ever present a
    /// settled state directory. This read exists so the driver can assert the
    /// ledger state a decision actually recorded, including the stage columns an
    /// open intent holds. Resuming an intent goes through the public
    /// `read_verification_intent`, never through this.
    fn ledger(&self) -> DriverResult<Ledger> {
        let bytes = self.ledger_bytes()?;
        Ok(serde_json::from_slice(&bytes)?)
    }

    fn contact_state(&self, contact: &str) -> DriverResult<String> {
        self.ledger()?
            .contacts
            .get(contact)
            .map(|entry| entry.state.clone())
            .ok_or_else(|| format!("contact {contact} is absent from {}", self.name).into())
    }

    fn assert_migration_blocked(&self) {
        assert!(matches!(
            migration_ready(&self.paths, &self.scope),
            Err(KeyManagerError::RecoveryRequired)
        ));
    }
}

/// Refuse to write anywhere unless the harness put us in a disposable `/home`.
fn require_sandbox() -> DriverResult<()> {
    if std::env::var("LUNARWING_DARKIRC_STAGE_C_SANDBOX").as_deref() == Ok("1") {
        return Ok(());
    }
    Err("refusing to run outside the disposable /home namespace; \
         use ic/scripts/live-tests/darkirc-stage-c-roundtrip.sh"
        .into())
}

/// Give every component below `/home` the exact `0700` the library demands.
fn secure_tenant_tree(dir: &Path) -> DriverResult<()> {
    let home = Path::new("/home");
    let mut current = dir.to_path_buf();
    while current != home && current.starts_with(home) {
        fs::set_permissions(&current, fs::Permissions::from_mode(0o700))?;
        if !current.pop() {
            break;
        }
    }
    Ok(())
}

/// A stable 32-hex scope ID derived from the tenant name.
fn scope_for(name: &str) -> String {
    let digest = Sha256::digest(name.as_bytes());
    format!("{digest:x}")[..32].to_owned()
}

/// A synthetic x25519 keypair in the base58 form the library accepts.
struct Keypair {
    public: String,
    private: String,
}

fn keypair(seed: u8) -> Keypair {
    let mut bytes = [seed; 32];
    bytes[31] = seed.wrapping_mul(7).wrapping_add(1);
    let secret = StaticSecret::from(bytes);
    let public = X25519PublicKey::from(&secret);
    Keypair {
        public: bs58::encode(public.as_bytes()).into_string(),
        private: bs58::encode(secret.as_bytes()).into_string(),
    }
}

fn decode_key(encoded: &str) -> DriverResult<[u8; 32]> {
    let decoded = bs58::decode(encoded).into_vec()?;
    let bytes: [u8; 32] = decoded
        .try_into()
        .map_err(|_| "key material is not 32 bytes")?;
    Ok(bytes)
}

/// The DM key both sides derive from the installed contact pair.
fn dm_key(own_private: &str, peer_public: &str) -> DriverResult<[u8; 32]> {
    let secret = StaticSecret::from(decode_key(own_private)?);
    let peer = X25519PublicKey::from(decode_key(peer_public)?);
    let shared = secret.diffie_hellman(&peer);
    let hkdf = Hkdf::<Sha256>::new(Some(DRIVER_KDF_DOMAIN.as_bytes()), shared.as_bytes());
    let mut key = [0_u8; 32];
    hkdf.expand(b"dm-round-trip", &mut key)
        .map_err(|_| "HKDF expansion into a 32-byte key cannot fail")?;
    Ok(key)
}

fn seal(key: &[u8; 32], nonce: &[u8; 12], plaintext: &[u8]) -> DriverResult<Vec<u8>> {
    let cipher = Aes256Gcm::new(Key::<Aes256Gcm>::from_slice(key));
    Ok(cipher
        .encrypt(Nonce::from_slice(nonce), plaintext)
        .map_err(|_| "AES-GCM sealing failed")?)
}

fn open(key: &[u8; 32], nonce: &[u8; 12], ciphertext: &[u8]) -> DriverResult<Vec<u8>> {
    let cipher = Aes256Gcm::new(Key::<Aes256Gcm>::from_slice(key));
    Ok(cipher
        .decrypt(Nonce::from_slice(nonce), ciphertext)
        .map_err(|_| "AES-GCM opening failed")?)
}

/// Corrupt one authenticated byte so the peer's decryption genuinely fails.
fn corrupt(ciphertext: &[u8]) -> Vec<u8> {
    let mut damaged = ciphertext.to_vec();
    if let Some(byte) = damaged.first_mut() {
        *byte ^= 0xff;
    }
    damaged
}

/// Which direction of the round trip the driver deliberately breaks.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Tamper {
    None,
    Outbound,
    Inbound,
    Both,
}

/// What the driver measured, before it becomes an attestation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct RoundTrip {
    outbound_decrypted: bool,
    inbound_decrypted: bool,
    challenge_echoed: bool,
}

impl RoundTrip {
    fn succeeded(self) -> bool {
        self.outbound_decrypted && self.inbound_decrypted && self.challenge_echoed
    }
}

/// One Stage A exchange's identifiers, shared by both synthetic tenants.
struct ExchangePlan {
    a_contact: &'static str,
    b_contact: &'static str,
    a_offer: &'static str,
    b_offer: &'static str,
    a_contact_id: &'static str,
    b_contact_id: &'static str,
    a_keys: Keypair,
    b_keys: Keypair,
}

fn attestation() -> DriverResult<CompatibilityAttestation> {
    Ok(CompatibilityAttestation::new(
        MIGRATION_GENERATOR_PROFILE,
        &format!("sha256:{}", "a".repeat(64)),
        MIGRATION_KEY_FORMAT,
        MIGRATION_SOURCE_REVISION,
    )?)
}

/// Drive Stage A on both sides so each tenant installs the other's contact.
fn run_stage_a(
    a: &Tenant,
    b: &Tenant,
    plan: &ExchangePlan,
    attestation: &CompatibilityAttestation,
) -> DriverResult<()> {
    let a_fingerprint = PublicFingerprint::from_encoded_public_key(&plan.a_keys.public)?;
    let b_fingerprint = PublicFingerprint::from_encoded_public_key(&plan.b_keys.public)?;
    let offer = prepare_exchange(
        &a.paths,
        &a.scope,
        &PrepareExchange {
            contact_name: plan.a_contact,
            offer_id: plan.a_offer,
            contact_id: plan.a_contact_id,
            local_public: &plan.a_keys.public,
            local_private: &plan.a_keys.private,
            intended_peer_contact_id: Some(plan.b_contact_id),
            intended_peer_fingerprint: Some(b_fingerprint.as_str()),
            label: None,
            previous_fingerprint: None,
            generation: 1,
            created_at: NOW,
            expires_at: NOW + DEFAULT_OFFER_TTL_SECONDS,
            now: NOW,
            attestation,
        },
    )?;
    let response = respond_exchange(
        &b.paths,
        &b.scope,
        offer.public_artifact.as_bytes(),
        &RespondExchange {
            contact_name: plan.b_contact,
            offer_id: plan.b_offer,
            contact_id: plan.b_contact_id,
            local_public: &plan.b_keys.public,
            local_private: &plan.b_keys.private,
            initiator_offer_id: plan.a_offer,
            expected_initiator_fingerprint: &a_fingerprint,
            label: None,
            created_at: NOW + 1,
            expires_at: NOW + 1 + DEFAULT_OFFER_TTL_SECONDS,
            now: NOW + 1,
            attestation,
        },
    )?;
    complete_exchange(
        &a.paths,
        &a.scope,
        response.public_artifact.as_bytes(),
        &CompleteExchange {
            exchange_id: plan.a_offer,
            contact_name: plan.a_contact,
            expected_peer_fingerprint: &b_fingerprint,
            defer_apply: true,
            now: NOW + 2,
            attestation,
        },
    )?;
    complete_exchange(
        &b.paths,
        &b.scope,
        offer.public_artifact.as_bytes(),
        &CompleteExchange {
            exchange_id: plan.b_offer,
            contact_name: plan.b_contact,
            expected_peer_fingerprint: &a_fingerprint,
            defer_apply: true,
            now: NOW + 2,
            attestation,
        },
    )?;
    Ok(())
}

/// Drive Stage B with both gates: a strict health verdict the caller supplies
/// and the loaded-configuration digest.
///
/// The digest here is the library's own read, which is acceptable only because
/// this driver has no daemon at all. A live caller must pass independently
/// measured loaded-configuration evidence — see note 36984 on work item #1111.
fn run_stage_b(tenant: &Tenant, own_offer: &str, now: i64) -> DriverResult<()> {
    begin_activation(&tenant.paths, &tenant.scope, own_offer, now)?;
    let digest = activation_config_digest(&tenant.paths, &tenant.scope, own_offer)?;
    let (outcome, _) = confirm_activation_verified(
        &tenant.paths,
        &tenant.scope,
        own_offer,
        ActivationHealth::Healthy,
        &digest,
        now + 1,
    )?;
    if outcome != ActivationOutcome::Activated {
        return Err(format!("activation of {own_offer} did not promote").into());
    }
    Ok(())
}

/// Read one installed contact field from the tenant's active configuration.
fn installed_field(tenant: &Tenant, contact: &str, field: &str) -> DriverResult<String> {
    let document: toml::Table = toml::from_str(&tenant.config()?)?;
    document
        .get("contact")
        .and_then(|contacts| contacts.get(contact))
        .and_then(|entry| entry.get(field))
        .and_then(toml::Value::as_str)
        .map(str::to_owned)
        .ok_or_else(|| format!("{contact}.{field} is absent from {}", tenant.name).into())
}

/// Measure the bidirectional encrypted-DM round trip over the installed keys.
///
/// The challenge travels inside the encrypted payload in both directions, so a
/// round trip that decrypted but did not answer this intent's challenge is not
/// counted as evidence for it.
fn measure_round_trip(
    a: &Tenant,
    b: &Tenant,
    a_contact: &str,
    b_contact: &str,
    intent: &VerificationIntent,
    tamper: Tamper,
) -> DriverResult<RoundTrip> {
    let a_private = installed_field(a, a_contact, "my_dm_chacha_secret")?;
    let a_peer = installed_field(a, a_contact, "dm_chacha_public")?;
    let b_private = installed_field(b, b_contact, "my_dm_chacha_secret")?;
    let b_peer = installed_field(b, b_contact, "dm_chacha_public")?;
    let a_key = dm_key(&a_private, &a_peer)?;
    let b_key = dm_key(&b_private, &b_peer)?;
    if a_key != b_key {
        return Err("the two tenants do not derive the same DM key".into());
    }

    let outbound_plaintext =
        format!("{DRIVER_KDF_DOMAIN}|outbound|{}", intent.challenge).into_bytes();
    let outbound = seal(&a_key, &NONCE_OUTBOUND, &outbound_plaintext)?;
    let delivered = if matches!(tamper, Tamper::Outbound | Tamper::Both) {
        corrupt(&outbound)
    } else {
        outbound
    };
    let outbound_decrypted = open(&b_key, &NONCE_OUTBOUND, &delivered)
        .is_ok_and(|plaintext| plaintext == outbound_plaintext);

    let inbound_plaintext =
        format!("{DRIVER_KDF_DOMAIN}|inbound|{}", intent.challenge).into_bytes();
    let reply = seal(&b_key, &NONCE_INBOUND, &inbound_plaintext)?;
    let returned = if matches!(tamper, Tamper::Inbound | Tamper::Both) {
        corrupt(&reply)
    } else {
        reply
    };
    let inbound_decrypted = open(&a_key, &NONCE_INBOUND, &returned)
        .is_ok_and(|plaintext| plaintext == inbound_plaintext);

    Ok(RoundTrip {
        outbound_decrypted,
        inbound_decrypted,
        challenge_echoed: outbound_decrypted && inbound_decrypted,
    })
}

/// Build the attestation from the measured round trip and the recorded intent.
fn attestation_for(
    intent: &VerificationIntent,
    trip: RoundTrip,
    observed_at: i64,
) -> RoundTripAttestation {
    RoundTripAttestation {
        schema: ROUNDTRIP_SCHEMA.to_owned(),
        challenge: intent.challenge.clone(),
        transcript: intent.transcript.clone(),
        peer_fingerprint: intent.peer_fingerprint.clone(),
        contact_id: intent.contact_id.clone(),
        generation: intent.generation,
        outbound_decrypted: trip.outbound_decrypted,
        inbound_decrypted: trip.inbound_decrypted,
        observed_at,
    }
}

/// Every regular file below a tenant state directory.
fn state_files(dir: &Path) -> DriverResult<Vec<PathBuf>> {
    let mut files = Vec::new();
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let metadata = fs::symlink_metadata(entry.path())?;
        if metadata.is_dir() {
            files.extend(state_files(&entry.path())?);
        } else if metadata.is_file() {
            files.push(entry.path());
        }
    }
    Ok(files)
}

/// Refuse any file under `dir` that contains one of `needles`.
fn assert_absent(dir: &Path, needles: &[&str]) -> DriverResult<()> {
    for path in state_files(dir)? {
        let bytes = fs::read(&path)?;
        for needle in needles {
            if bytes
                .windows(needle.len())
                .any(|window| window == needle.as_bytes())
            {
                return Err(format!("{needle} leaked into {}", path.display()).into());
            }
        }
    }
    Ok(())
}

/// The two synthetic tenants and their shared exchange plan.
struct Pair {
    a: Tenant,
    b: Tenant,
    plan: ExchangePlan,
}

/// A pair whose first contact has already passed Stage B on both sides.
fn activated_pair(slug: &str) -> DriverResult<Pair> {
    let a = Tenant::create(&format!("stage-c-{slug}-a"))?;
    let b = Tenant::create(&format!("stage-c-{slug}-b"))?;
    let plan = ExchangePlan {
        a_contact: "bob",
        b_contact: "alice",
        a_offer: "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
        b_offer: "cccccccccccccccccccccccccccccccc",
        a_contact_id: "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
        b_contact_id: "dddddddddddddddddddddddddddddddd",
        a_keys: keypair(21),
        b_keys: keypair(23),
    };
    let attestation = attestation()?;
    run_stage_a(&a, &b, &plan, &attestation)?;
    run_stage_b(&a, plan.a_offer, NOW + 10)?;
    run_stage_b(&b, plan.b_offer, NOW + 10)?;
    Ok(Pair { a, b, plan })
}

#[test]
#[ignore = "needs the disposable /home namespace from darkirc-stage-c-roundtrip.sh"]
fn attested_round_trip_promotes_and_settles_the_contact() -> DriverResult<()> {
    let pair = activated_pair("success")?;
    let intent = begin_verification(&pair.a.paths, &pair.a.scope, pair.plan.a_contact, NOW + 20)?;
    let trip = measure_round_trip(
        &pair.a,
        &pair.b,
        pair.plan.a_contact,
        pair.plan.b_contact,
        &intent,
        Tamper::None,
    )?;
    assert!(
        trip.succeeded(),
        "the untampered round trip must decrypt both ways"
    );

    let attestation = attestation_for(&intent, trip, NOW + 30);
    let (outcome, status) = confirm_verification(
        &pair.a.paths,
        &pair.a.scope,
        pair.plan.a_contact,
        RoundTripOutcome::Verified,
        Some(&attestation),
        NOW + 30,
    )?;

    assert_eq!(outcome, VerificationOutcome::PeerVerified);
    assert_eq!(status.state, ExchangeState::PeerVerified.as_str());
    assert_eq!(
        pair.a.contact_state(pair.plan.a_contact)?,
        ExchangeState::PeerVerified.as_str()
    );
    // A verified contact carries no unfinished decision, so it may travel.
    migration_ready(&pair.a.paths, &pair.a.scope)?;

    let ledger = pair.a.ledger()?;
    let contact = &ledger.contacts[pair.plan.a_contact];
    assert_eq!(contact.state, ExchangeState::PeerVerified.as_str());
    assert_eq!(contact.activation_deadline, 0, "stage columns are cleared");
    assert!(contact.rollback_tx_id.is_empty(), "the snapshot is retired");

    // The peer's private key and the round-trip payload may never reach this
    // tenant's state. This tenant's own installed secret legitimately does, so
    // it is not a needle.
    assert_absent(&pair.a.dir, &[&pair.plan.b_keys.private, DRIVER_KDF_DOMAIN])?;
    Ok(())
}

/// Install a second, unrelated contact on one tenant through a full Stage A
/// exchange with a third synthetic tenant, so it has real ledger state.
fn install_unrelated_contact(tenant: &Tenant, slug: &str) -> DriverResult<Unrelated> {
    let peer = Tenant::create(&format!("stage-c-{slug}-unrelated"))?;
    let plan = ExchangePlan {
        a_contact: "carol",
        b_contact: "dave",
        a_offer: "11111111111111111111111111111111",
        b_offer: "22222222222222222222222222222222",
        a_contact_id: "33333333333333333333333333333333",
        b_contact_id: "44444444444444444444444444444444",
        a_keys: keypair(31),
        b_keys: keypair(33),
    };
    let attestation = attestation()?;
    run_stage_a(tenant, &peer, &plan, &attestation)?;
    run_stage_b(tenant, plan.a_offer, NOW + 12)?;
    Ok(Unrelated {
        tenant: peer,
        plan,
        attestation,
    })
}

struct Unrelated {
    tenant: Tenant,
    plan: ExchangePlan,
    attestation: CompatibilityAttestation,
}

#[test]
#[ignore = "needs the disposable /home namespace from darkirc-stage-c-roundtrip.sh"]
fn failed_decryption_in_either_direction_never_promotes() -> DriverResult<()> {
    for (slug, tamper) in [
        ("outbound", Tamper::Outbound),
        ("inbound", Tamper::Inbound),
        ("both", Tamper::Both),
    ] {
        let pair = activated_pair(slug)?;
        let intent =
            begin_verification(&pair.a.paths, &pair.a.scope, pair.plan.a_contact, NOW + 20)?;
        let trip = measure_round_trip(
            &pair.a,
            &pair.b,
            pair.plan.a_contact,
            pair.plan.b_contact,
            &intent,
            tamper,
        )?;
        assert!(
            !trip.succeeded(),
            "{tamper:?} tampering must break the round trip"
        );

        // The caller measured a failure, so it reports a failed verdict. The
        // contact must not be promoted and must keep its bounded snapshot.
        let (outcome, status) = confirm_verification(
            &pair.a.paths,
            &pair.a.scope,
            pair.plan.a_contact,
            RoundTripOutcome::Failed,
            None,
            NOW + 30,
        )?;
        assert_eq!(outcome, VerificationOutcome::Failed, "{tamper:?}");
        assert_eq!(status.state, ExchangeState::VerificationFailed.as_str());

        let ledger = pair.a.ledger()?;
        let contact = &ledger.contacts[pair.plan.a_contact];
        assert_eq!(contact.state, ExchangeState::VerificationFailed.as_str());
        assert!(
            !contact.rollback_tx_id.is_empty(),
            "{tamper:?}: the snapshot is kept so retirement stays verifiable"
        );
        pair.a.assert_migration_blocked();
    }
    Ok(())
}

#[test]
#[ignore = "needs the disposable /home namespace from darkirc-stage-c-roundtrip.sh"]
fn missing_evidence_refuses_without_committing() -> DriverResult<()> {
    let pair = activated_pair("missing-evidence")?;
    let intent = begin_verification(&pair.a.paths, &pair.a.scope, pair.plan.a_contact, NOW + 20)?;
    let trip = measure_round_trip(
        &pair.a,
        &pair.b,
        pair.plan.a_contact,
        pair.plan.b_contact,
        &intent,
        Tamper::None,
    )?;
    let attestation = attestation_for(&intent, trip, NOW + 30);

    let before = pair.a.ledger_bytes()?;
    let error = confirm_verification(
        &pair.a.paths,
        &pair.a.scope,
        pair.plan.a_contact,
        RoundTripOutcome::Verified,
        None,
        NOW + 30,
    )
    .err()
    .ok_or("a verified verdict with no attestation must be refused")?;
    assert!(matches!(error, KeyManagerError::InvalidRoundTrip));
    assert_eq!(before, pair.a.ledger_bytes()?, "nothing may commit");
    pair.a.assert_migration_blocked();

    // The intent stays recoverable: the same caller may retry with evidence.
    let (outcome, _) = confirm_verification(
        &pair.a.paths,
        &pair.a.scope,
        pair.plan.a_contact,
        RoundTripOutcome::Verified,
        Some(&attestation),
        NOW + 31,
    )?;
    assert_eq!(outcome, VerificationOutcome::PeerVerified);
    migration_ready(&pair.a.paths, &pair.a.scope)?;
    Ok(())
}

/// Mismatched bindings, one per field the challenge is derived from.
fn mismatched_attestations(intent: &VerificationIntent, now: i64) -> Vec<RoundTripAttestation> {
    let good = RoundTripAttestation {
        schema: ROUNDTRIP_SCHEMA.to_owned(),
        challenge: intent.challenge.clone(),
        transcript: intent.transcript.clone(),
        peer_fingerprint: intent.peer_fingerprint.clone(),
        contact_id: intent.contact_id.clone(),
        generation: intent.generation,
        outbound_decrypted: true,
        inbound_decrypted: true,
        observed_at: now,
    };
    vec![
        RoundTripAttestation {
            schema: "lunarwing.darkirc.roundtrip.v0".to_owned(),
            ..good.clone()
        },
        RoundTripAttestation {
            challenge: format!("sha256:{}", "b".repeat(64)),
            ..good.clone()
        },
        RoundTripAttestation {
            transcript: format!("sha256:{}", "c".repeat(64)),
            ..good.clone()
        },
        RoundTripAttestation {
            peer_fingerprint: format!("sha256:{}", "d".repeat(64)),
            ..good.clone()
        },
        RoundTripAttestation {
            contact_id: "eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee".to_owned(),
            ..good.clone()
        },
        RoundTripAttestation {
            generation: intent.generation.saturating_add(1),
            ..good.clone()
        },
        RoundTripAttestation {
            outbound_decrypted: false,
            ..good.clone()
        },
        RoundTripAttestation {
            inbound_decrypted: false,
            ..good.clone()
        },
        RoundTripAttestation {
            observed_at: intent.opened_at.saturating_sub(1),
            ..good.clone()
        },
    ]
}

#[test]
#[ignore = "needs the disposable /home namespace from darkirc-stage-c-roundtrip.sh"]
fn mismatched_evidence_is_refused_field_by_field() -> DriverResult<()> {
    let pair = activated_pair("mismatched-evidence")?;
    let intent = begin_verification(&pair.a.paths, &pair.a.scope, pair.plan.a_contact, NOW + 20)?;
    let before = pair.a.ledger_bytes()?;

    for (index, attestation) in mismatched_attestations(&intent, NOW + 30)
        .into_iter()
        .enumerate()
    {
        let error = confirm_verification(
            &pair.a.paths,
            &pair.a.scope,
            pair.plan.a_contact,
            RoundTripOutcome::Verified,
            Some(&attestation),
            NOW + 30,
        )
        .err()
        .ok_or_else(|| format!("mismatch {index} must be refused"))?;
        assert!(
            matches!(error, KeyManagerError::InvalidRoundTrip),
            "case {index}"
        );
        assert_eq!(
            before,
            pair.a.ledger_bytes()?,
            "case {index}: a refused attestation must commit nothing"
        );
        pair.a.assert_migration_blocked();
    }

    // The correct binding still promotes afterwards.
    let trip = measure_round_trip(
        &pair.a,
        &pair.b,
        pair.plan.a_contact,
        pair.plan.b_contact,
        &intent,
        Tamper::None,
    )?;
    let (outcome, _) = confirm_verification(
        &pair.a.paths,
        &pair.a.scope,
        pair.plan.a_contact,
        RoundTripOutcome::Verified,
        Some(&attestation_for(&intent, trip, NOW + 31)),
        NOW + 31,
    )?;
    assert_eq!(outcome, VerificationOutcome::PeerVerified);
    migration_ready(&pair.a.paths, &pair.a.scope)?;
    Ok(())
}

#[test]
#[ignore = "needs the disposable /home namespace from darkirc-stage-c-roundtrip.sh"]
fn a_late_observation_resolves_overdue_and_never_promotes() -> DriverResult<()> {
    let pair = activated_pair("timeout")?;
    let intent = begin_verification(&pair.a.paths, &pair.a.scope, pair.plan.a_contact, NOW + 20)?;
    let trip = measure_round_trip(
        &pair.a,
        &pair.b,
        pair.plan.a_contact,
        pair.plan.b_contact,
        &intent,
        Tamper::None,
    )?;

    // One second past the recorded deadline, with otherwise perfect evidence.
    let late = intent.verification_deadline.saturating_add(1);
    let (outcome, status) = confirm_verification(
        &pair.a.paths,
        &pair.a.scope,
        pair.plan.a_contact,
        RoundTripOutcome::Verified,
        Some(&attestation_for(&intent, trip, late)),
        late,
    )?;
    assert_eq!(outcome, VerificationOutcome::Overdue);
    assert_eq!(status.state, ExchangeState::VerificationOverdue.as_str());

    let ledger = pair.a.ledger()?;
    let contact = &ledger.contacts[pair.plan.a_contact];
    assert_eq!(contact.state, ExchangeState::VerificationOverdue.as_str());
    assert!(!contact.rollback_tx_id.is_empty(), "the snapshot is kept");
    pair.a.assert_migration_blocked();

    // An overdue intent may only be retired, never re-confirmed.
    assert!(
        confirm_verification(
            &pair.a.paths,
            &pair.a.scope,
            pair.plan.a_contact,
            RoundTripOutcome::Verified,
            Some(&attestation_for(&intent, trip, late + 1)),
            late + 1,
        )
        .is_err(),
        "an overdue contact must not accept a later verdict"
    );
    pair.a.assert_migration_blocked();
    Ok(())
}

#[test]
#[ignore = "needs the disposable /home namespace from darkirc-stage-c-roundtrip.sh"]
fn interruption_leaves_the_intent_resumable_with_the_same_deadline() -> DriverResult<()> {
    let pair = activated_pair("resume")?;
    let intent = begin_verification(&pair.a.paths, &pair.a.scope, pair.plan.a_contact, NOW + 20)?;

    // The caller dies before measuring anything. Recovery must converge on the
    // recorded intent and must not disturb it.
    recover(&pair.a.paths, &pair.a.scope)?;
    let ledger = pair.a.ledger()?;
    let contact = &ledger.contacts[pair.plan.a_contact];
    assert_eq!(contact.state, ExchangeState::LocallyActivated.as_str());
    assert_eq!(
        contact.activation_deadline, intent.verification_deadline,
        "recovery preserves the original deadline"
    );

    // A second intent is refused while the first is open.
    assert!(matches!(
        begin_verification(&pair.a.paths, &pair.a.scope, pair.plan.a_contact, NOW + 25),
        Err(KeyManagerError::InvalidExchangeState)
    ));
    pair.a.assert_migration_blocked();

    // The restarted caller re-reads the intent through the public API and
    // finishes it. The read takes the tenant lock, so it can finish recovery
    // itself; calling it after an explicit recovery is still the realistic order
    // and must not disturb the recorded intent.
    let reopened = read_verification_intent(&pair.a.paths, &pair.a.scope, pair.plan.a_contact)?;
    assert_intent_preserved(&reopened, &intent);

    // The read never reopens the window: a second read returns the same
    // deadline, so retrying a resume cannot buy the caller more time.
    let again = read_verification_intent(&pair.a.paths, &pair.a.scope, pair.plan.a_contact)?;
    assert_eq!(again, reopened, "the resume read must be idempotent");
    assert_eq!(
        again.verification_deadline, intent.verification_deadline,
        "reading an intent must never extend its deadline"
    );

    let trip = measure_round_trip(
        &pair.a,
        &pair.b,
        pair.plan.a_contact,
        pair.plan.b_contact,
        &reopened,
        Tamper::None,
    )?;
    let (outcome, _) = confirm_verification(
        &pair.a.paths,
        &pair.a.scope,
        pair.plan.a_contact,
        RoundTripOutcome::Verified,
        Some(&attestation_for(&reopened, trip, NOW + 26)),
        NOW + 26,
    )?;
    assert_eq!(outcome, VerificationOutcome::PeerVerified);
    migration_ready(&pair.a.paths, &pair.a.scope)?;
    Ok(())
}

/// Assert that a resumed intent is the recorded intent, field by field.
///
/// `VerificationIntent` is `PartialEq`, so a whole-struct comparison would also
/// pass; comparing each field by name means a regression reports which binding
/// recovery lost — the transaction, the challenge, the opening time or the
/// deadline — instead of only that something differs.
fn assert_intent_preserved(resumed: &VerificationIntent, recorded: &VerificationIntent) {
    assert_eq!(
        resumed.contact_name, recorded.contact_name,
        "resume must preserve the contact"
    );
    assert_eq!(
        resumed.contact_id, recorded.contact_id,
        "resume must preserve the contact ID"
    );
    assert_eq!(
        resumed.offer_id, recorded.offer_id,
        "resume must preserve the offer ID"
    );
    assert_eq!(
        resumed.transaction_id, recorded.transaction_id,
        "resume must preserve the snapshot transaction"
    );
    assert_eq!(
        resumed.peer_fingerprint, recorded.peer_fingerprint,
        "resume must preserve the full peer fingerprint"
    );
    assert_eq!(
        resumed.challenge, recorded.challenge,
        "resume must preserve the challenge"
    );
    assert_eq!(
        resumed.transcript, recorded.transcript,
        "resume must preserve the transcript"
    );
    assert_eq!(
        resumed.generation, recorded.generation,
        "resume must preserve the generation"
    );
    assert_eq!(
        resumed.opened_at, recorded.opened_at,
        "resume must preserve the opening time"
    );
    assert_eq!(
        resumed.verification_deadline, recorded.verification_deadline,
        "resume must preserve the deadline"
    );
    assert_eq!(
        resumed.created_at, recorded.created_at,
        "resume must preserve the exchange creation time"
    );
    assert_eq!(
        resumed.expires_at, recorded.expires_at,
        "resume must preserve the exchange expiry"
    );
}

#[test]
#[ignore = "needs the disposable /home namespace from darkirc-stage-c-roundtrip.sh"]
fn explicit_retirement_removes_only_the_verified_contact() -> DriverResult<()> {
    let pair = activated_pair("retire")?;
    let unrelated = install_unrelated_contact(&pair.a, "retire")?;
    let carol_before = installed_field(&pair.a, unrelated.plan.a_contact, "dm_chacha_public")?;

    let intent = begin_verification(&pair.a.paths, &pair.a.scope, pair.plan.a_contact, NOW + 20)?;
    let (outcome, _) = confirm_verification(
        &pair.a.paths,
        &pair.a.scope,
        pair.plan.a_contact,
        RoundTripOutcome::Failed,
        None,
        NOW + 30,
    )?;
    assert_eq!(outcome, VerificationOutcome::Failed);

    let (outcome, status) =
        retire_verification(&pair.a.paths, &pair.a.scope, pair.plan.a_contact, NOW + 40)?;
    assert_eq!(outcome, VerificationOutcome::Retired);
    assert_eq!(status.state, ExchangeState::Cancelled.as_str());

    let ledger = pair.a.ledger()?;
    assert!(
        !ledger.contacts.contains_key(pair.plan.a_contact),
        "the retired contact leaves the ledger"
    );
    for offer in [pair.plan.a_offer, pair.plan.b_offer] {
        assert_eq!(
            ledger.consumed_exchange_ids[offer].state,
            ExchangeState::Cancelled.as_str(),
            "both offer IDs are cancelled so the exchange cannot be replayed"
        );
    }

    // The unrelated contact and its keys survive untouched.
    assert_eq!(
        installed_field(&pair.a, unrelated.plan.a_contact, "dm_chacha_public")?,
        carol_before
    );
    assert_eq!(
        pair.a.contact_state(unrelated.plan.a_contact)?,
        ExchangeState::LocallyActivated.as_str()
    );
    // Retirement settles the tenant again.
    migration_ready(&pair.a.paths, &pair.a.scope)?;

    // A retired contact cannot be verified or retired twice.
    assert!(
        begin_verification(&pair.a.paths, &pair.a.scope, pair.plan.a_contact, NOW + 41).is_err()
    );
    assert!(
        retire_verification(&pair.a.paths, &pair.a.scope, pair.plan.a_contact, NOW + 42).is_err()
    );
    let _ = intent;
    let _ = unrelated.tenant;
    let _ = unrelated.attestation;
    Ok(())
}

#[test]
#[ignore = "needs the disposable /home namespace from darkirc-stage-c-roundtrip.sh"]
fn a_verification_window_preserves_an_unrelated_contact() -> DriverResult<()> {
    let pair = activated_pair("isolation")?;
    let unrelated = install_unrelated_contact(&pair.a, "isolation")?;
    let carol_public = installed_field(&pair.a, unrelated.plan.a_contact, "dm_chacha_public")?;
    let carol_private = installed_field(&pair.a, unrelated.plan.a_contact, "my_dm_chacha_secret")?;

    let intent = begin_verification(&pair.a.paths, &pair.a.scope, pair.plan.a_contact, NOW + 20)?;
    let trip = measure_round_trip(
        &pair.a,
        &pair.b,
        pair.plan.a_contact,
        pair.plan.b_contact,
        &intent,
        Tamper::None,
    )?;
    let (outcome, _) = confirm_verification(
        &pair.a.paths,
        &pair.a.scope,
        pair.plan.a_contact,
        RoundTripOutcome::Verified,
        Some(&attestation_for(&intent, trip, NOW + 30)),
        NOW + 30,
    )?;
    assert_eq!(outcome, VerificationOutcome::PeerVerified);

    assert_eq!(
        installed_field(&pair.a, unrelated.plan.a_contact, "dm_chacha_public")?,
        carol_public
    );
    assert_eq!(
        installed_field(&pair.a, unrelated.plan.a_contact, "my_dm_chacha_secret")?,
        carol_private
    );
    assert_eq!(
        pair.a.contact_state(unrelated.plan.a_contact)?,
        ExchangeState::LocallyActivated.as_str()
    );

    // No peer private key and no round-trip payload reached tenant state. Each
    // tenant's own installed secret legitimately lives in its configuration.
    assert_absent(
        &pair.a.dir,
        &[
            &pair.plan.b_keys.private,
            &unrelated.plan.b_keys.private,
            DRIVER_KDF_DOMAIN,
        ],
    )?;
    let _ = unrelated.tenant;
    let _ = unrelated.attestation;
    Ok(())
}

#[test]
#[ignore = "needs the disposable /home namespace from darkirc-stage-c-roundtrip.sh"]
fn clock_skew_is_bounded_and_the_window_is_fixed() -> DriverResult<()> {
    let pair = activated_pair("window")?;
    let intent = begin_verification(&pair.a.paths, &pair.a.scope, pair.plan.a_contact, NOW + 20)?;

    assert_eq!(
        intent.verification_deadline,
        intent.opened_at + VERIFICATION_WINDOW_SECONDS,
        "the deadline is the fixed public window from the opening time"
    );
    assert!(
        intent.opened_at <= NOW + 20,
        "an intent never opens in the future"
    );

    // An observation a second past the accepted skew is not evidence.
    let trip = measure_round_trip(
        &pair.a,
        &pair.b,
        pair.plan.a_contact,
        pair.plan.b_contact,
        &intent,
        Tamper::None,
    )?;
    let skewed = NOW + 30 + MAX_CLOCK_SKEW_SECONDS + 1;
    let error = confirm_verification(
        &pair.a.paths,
        &pair.a.scope,
        pair.plan.a_contact,
        RoundTripOutcome::Verified,
        Some(&attestation_for(&intent, trip, skewed)),
        NOW + 30,
    )
    .err()
    .ok_or("an observation past the accepted skew must be refused")?;
    assert!(matches!(error, KeyManagerError::InvalidRoundTrip));
    pair.a.assert_migration_blocked();
    Ok(())
}
