//! OMEMO encryption manager backed by persisted Signal sessions.
//!
//! ## Protocol actually negotiated
//!
//! The session is a libsignal-protocol-c session over the **legacy**
//! `eu.siacs.conversations.axolotl` namespace (`xmpp_parsers::legacy_omemo`,
//! XEP-0384 experimental 0.3.0), not `urn:xmpp:omemo:2`. It uses Curve25519
//! X3DH, the Double Ratchet and HKDF-SHA256. Curvesig authenticates the
//! serialized signed prekey, not the whole bundle. Signal v3 messages use
//! AES-256-CBC with PKCS#7 padding and an 8-byte HMAC-SHA256 tag. This module
//! encrypts the body with AES-128-GCM and sends its key and tag via Signal.
//!
//! Every layer is classical; there is no post-quantum slot in this namespace.
//! [`pq`] records the algorithm names that identify the profile above, for the
//! cryptographic algorithm inventory.

#![allow(dead_code)]

pub mod pq;
pub mod store;

// Test-only: the §4.3 bundle half of the compatible session implementation
// gate G2 asks for. `#[cfg(test)]` on the module itself means a production
// build cannot name any of it.
#[cfg(test)]
mod pq_bundle;

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, OnceLock, PoisonError};

use aes_gcm::{
    Aes128Gcm, Nonce,
    aead::{AeadInPlace, KeyInit, generic_array::GenericArray},
};
use libsignal_protocol::Serializable;
use libsignal_protocol::messages::{CiphertextType, PreKeySignalMessage, SignalMessage};
use libsignal_protocol::{Address, PreKeyBundle, SessionBuilder, SessionCipher};
use rand::RngCore;
use thiserror::Error;
use tokio::sync::RwLock;
use xmpp_parsers::legacy_omemo::{Bundle, Device, DeviceList, Encrypted, Header, IV, Key, Payload};

use crate::config::XmppConfig;
use store::{OmemoStore, OmemoStoreError, StoreMetadata, registration_id_from_device_id};

#[derive(Debug, Error)]
pub enum OmemoError {
    #[error("store error: {0}")]
    Store(#[from] OmemoStoreError),
    #[error("signal error: {0}")]
    Signal(String),
    #[error("encryption error: {0}")]
    Crypto(String),
    #[error("missing OMEMO bundle data for {0}")]
    MissingBundleData(String),
    #[error("no OMEMO key for local device")]
    NoKeyForDevice,
    #[error("encrypted payload is missing")]
    MissingPayload,
    #[error("invalid transport key length")]
    InvalidTransportKey,
    #[error("background task failed: {0}")]
    Task(String),
    #[error(
        "OMEMO key establishment negotiated classical under {policy} policy \
         (namespace={namespace}, key_agreement={key_agreement}, curve={curve})"
    )]
    KexPolicyViolation {
        policy: pq::OmemoKexPolicy,
        namespace: &'static str,
        key_agreement: &'static str,
        curve: &'static str,
    },
}

#[derive(Debug, Clone, Default, serde::Serialize)]
pub struct OmemoDiagnostics {
    pub omemo_enabled: bool,
    pub device_id: Option<u32>,
    pub fingerprint: Option<String>,
    pub bundle_published: bool,
    pub prekeys_available: usize,
    pub migration_state: String,
    /// Profile tag state in the latest metadata applied to this manager.
    /// Session lookups leave it unchanged; a later bundle can supersede a
    /// `purged` result with `current`. The bridge omits this field.
    pub profile_tag_state: String,
    pub last_omemo_error: Option<String>,
    /// The resolved key-establishment policy.
    pub kex_policy: String,
    /// The verdict of the last classified negotiation.
    pub last_kex_verdict: Option<String>,
    /// Algorithm names negotiated on the last classified path.
    pub last_kex_algorithms: Option<pq::NegotiatedAlgorithms>,
}

#[derive(Debug, Clone)]
pub struct RemoteDeviceBundle {
    pub jid: String,
    pub device_id: u32,
    pub bundle: Bundle,
}

#[derive(Debug, Clone)]
pub struct DecryptResult {
    pub plaintext: String,
    pub used_prekey: bool,
}

#[derive(Debug, Clone)]
pub struct OmemoManager {
    store: Arc<OmemoStore>,
    bare_jid: String,
    requested_device_id: u32,
    kex_policy: pq::OmemoKexPolicy,
    diagnostics: Arc<RwLock<OmemoDiagnostics>>,
    /// Serialises every access to the persisted Signal state of this account.
    ///
    /// Gate G5 of `docs/plans/OMEMO_PQ_EXTENSION_PLAN.md` records the peer's
    /// §7.7 MUST: libsignal does not lock a session record, so each
    /// `process`, `encrypt` and `decrypt` loads the record, advances the
    /// ratchet and stores it again. Two interleaved calls can lose a ratchet
    /// step and leave a message undecryptable.
    ///
    /// This path is not immune. `libsignal-protocol-c` does take a lock —
    /// `session_cipher.c` and `session_builder.c` call `signal_lock` around
    /// each operation — but the lock belongs to the [`libsignal_protocol::Context`],
    /// and `OmemoStore::open_signal_state` builds a **fresh** context per
    /// operation. The library therefore serialises nothing across two calls,
    /// and `run_blocking` runs each of them on its own blocking task.
    ///
    /// [`account_session_lock`] keys the lock by the canonical `v2` directory.
    /// Independent managers and clones share it even when their configured
    /// paths use different names for that directory.
    ///
    /// The lock is held only inside the blocking closure and released before
    /// the caller resumes, so it is the innermost lock in the path and no
    /// diagnostic `RwLock` is ever acquired while it is held.
    session_lock: Arc<tokio::sync::Mutex<()>>,
}

/// Every store directory this process has opened, and the lock that serialises
/// it.
///
/// The peer's §7.7 MUST is *per account*, which on this path means per store
/// directory. A per-manager lock is not enough: `XmppChannel::new` builds a
/// manager per channel, and the bridge can construct two channels for one
/// account before either publishes its configuration, so two managers over one
/// directory would each carry their own lock and interleave on one session
/// record.
///
/// Entries are never removed. An entry is one path plus one empty mutex, and a
/// store directory names one deployment's persisted identity and sessions, so
/// the set of directories a process opens is bounded by its configured
/// accounts rather than by its message volume.
static ACCOUNT_SESSION_LOCKS: OnceLock<Mutex<HashMap<PathBuf, Arc<tokio::sync::Mutex<()>>>>> =
    OnceLock::new();

/// The lock that serialises every operation on this store's session data.
///
/// Two calls naming the same directory return the same lock, so an overlapping
/// second initialisation and a channel that replaces an earlier one both
/// serialise against the first from its first state read onward. Distinct
/// data directories have independent session locks.
fn account_session_lock(store: &OmemoStore) -> Arc<tokio::sync::Mutex<()>> {
    // A panic while the registry is held would poison it, but the registry
    // only inserts and clones, so the poisoned map is still consistent and
    // reading it back is the intended recovery.
    let mut registry = ACCOUNT_SESSION_LOCKS
        .get_or_init(|| Mutex::new(HashMap::new()))
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    Arc::clone(
        registry
            .entry(store.v2_dir().to_path_buf())
            .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(()))),
    )
}

impl OmemoManager {
    pub async fn new(config: &XmppConfig) -> Result<Self, OmemoError> {
        // Report the resolved policy once, here: this is the single production
        // construction site and it runs per manager rather than per message, so
        // a typo in `LUNARWING_OMEMO_KEX_POLICY` cannot repeat per send.
        let startup = pq::OmemoKexStartup::from_env();
        pq::log_omemo_kex_startup(startup);
        Self::with_kex_policy(config, startup.policy()).await
    }

    /// Build a manager with an explicit key-establishment policy.
    ///
    /// [`Self::new`] resolves the policy from `LUNARWING_OMEMO_KEX_POLICY`;
    /// this constructor takes it directly, so a caller can enforce a policy
    /// without mutating the process environment.
    pub async fn with_kex_policy(
        config: &XmppConfig,
        policy: pq::OmemoKexPolicy,
    ) -> Result<Self, OmemoError> {
        let store_dir = config.omemo_store_dir.clone();
        let requested_device_id = config.device_id;
        // Only directory creation and resolution may precede the lock. Keep
        // using this store so later operations cannot follow a retargeted alias.
        let store = tokio::task::spawn_blocking(move || OmemoStore::new(&store_dir))
            .await
            .map_err(|e| OmemoError::Task(e.to_string()))??;
        let store = Arc::new(store);
        let session_lock = account_session_lock(&store);
        let metadata = run_blocking(
            Arc::clone(&store),
            Arc::clone(&session_lock),
            move |store| Ok(store.initialize(requested_device_id)?),
        )
        .await?;

        Ok(Self {
            store,
            bare_jid: bare_jid(&config.jid).to_string(),
            requested_device_id,
            kex_policy: policy,
            session_lock,
            diagnostics: Arc::new(RwLock::new(OmemoDiagnostics {
                omemo_enabled: true,
                device_id: Some(metadata.device_id),
                fingerprint: Some(metadata.fingerprint),
                bundle_published: false,
                prekeys_available: metadata.prekeys_available,
                migration_state: metadata.migration_state.as_str().to_string(),
                profile_tag_state: profile_tag_label(metadata.profile_tag_state),
                last_omemo_error: None,
                kex_policy: policy.to_string(),
                last_kex_verdict: None,
                last_kex_algorithms: None,
            })),
        })
    }

    /// The key-establishment policy this manager was built with.
    pub fn kex_policy(&self) -> pq::OmemoKexPolicy {
        self.kex_policy
    }

    /// Classify what this path negotiated against `policy` and fail closed on
    /// a violation.
    ///
    /// This is gate G4 of `docs/plans/OMEMO_PQ_EXTENSION_PLAN.md`: a classical
    /// result under `hybrid-required` is returned as an error rather than
    /// proceeding as if post-quantum negotiation had succeeded. The logged
    /// fields are algorithm names only — never key material.
    pub async fn enforce_kex_policy(
        &self,
        policy: pq::OmemoKexPolicy,
    ) -> Result<pq::OmemoKexVerdict, OmemoError> {
        let algorithms = pq::NegotiatedAlgorithms::current();
        let verdict = pq::classify_omemo_kex(policy, algorithms.post_quantum);

        match verdict {
            pq::OmemoKexVerdict::Downgraded => {
                tracing::error!(
                    policy = %policy,
                    namespace = algorithms.namespace,
                    key_agreement = algorithms.key_agreement,
                    curve = algorithms.curve,
                    "OMEMO key establishment negotiated classical below hybrid-required policy"
                );
                self.record_kex_verdict(verdict, algorithms).await;
                Err(OmemoError::KexPolicyViolation {
                    policy,
                    namespace: algorithms.namespace,
                    key_agreement: algorithms.key_agreement,
                    curve: algorithms.curve,
                })
            }
            _ => {
                tracing::info!(
                    policy = %policy,
                    verdict = %verdict,
                    namespace = algorithms.namespace,
                    key_agreement = algorithms.key_agreement,
                    curve = algorithms.curve,
                    "OMEMO key establishment classified"
                );
                self.record_kex_verdict(verdict, algorithms).await;
                Ok(verdict)
            }
        }
    }

    async fn record_kex_verdict(
        &self,
        verdict: pq::OmemoKexVerdict,
        algorithms: pq::NegotiatedAlgorithms,
    ) {
        let mut diagnostics = self.diagnostics.write().await;
        diagnostics.last_kex_verdict = Some(verdict.to_string());
        diagnostics.last_kex_algorithms = Some(algorithms);
    }

    pub async fn device_id(&self) -> u32 {
        self.diagnostics.read().await.device_id.unwrap_or(0)
    }

    pub async fn device_list(&self) -> Result<DeviceList, OmemoError> {
        Ok(DeviceList {
            devices: vec![Device {
                id: self.device_id().await,
            }],
        })
    }

    pub async fn bundle(&self) -> Result<Bundle, OmemoError> {
        let requested_device_id = self.requested_device_id;
        let (bundle, metadata) = run_blocking(
            Arc::clone(&self.store),
            Arc::clone(&self.session_lock),
            move |store| Ok(store.build_local_bundle(requested_device_id)?),
        )
        .await?;
        self.apply_metadata(metadata).await;
        Ok(bundle)
    }

    pub async fn has_session(&self, jid: &str, device_id: u32) -> Result<bool, OmemoError> {
        let requested_device_id = self.requested_device_id;
        let jid = jid.to_string();
        run_blocking(
            Arc::clone(&self.store),
            Arc::clone(&self.session_lock),
            move |store| {
                let open = store.open_signal_state(requested_device_id)?;
                let address = Address::new(jid.as_bytes(), device_id as i32);
                open.store_context
                    .contains_session(&address)
                    .map_err(|e| OmemoError::Signal(e.to_string()))
            },
        )
        .await
    }

    pub async fn encrypt(
        &self,
        plaintext: &str,
        recipients: Vec<RemoteDeviceBundle>,
    ) -> Result<Encrypted, OmemoError> {
        // G4: classify before any ciphertext exists. A classical session under
        // hybrid-required must not produce an `Encrypted` value at all.
        self.enforce_kex_policy(self.kex_policy).await?;

        let requested_device_id = self.requested_device_id;
        let plaintext = plaintext.to_string();
        let result = run_blocking(
            Arc::clone(&self.store),
            Arc::clone(&self.session_lock),
            move |store| {
                let open = store.open_signal_state(requested_device_id)?;
                let local_device_id = open.local.device_id;

                let mut key_bytes = [0u8; 16];
                let mut iv = [0u8; 12];
                rand::thread_rng().fill_bytes(&mut key_bytes);
                rand::thread_rng().fill_bytes(&mut iv);

                let cipher = Aes128Gcm::new_from_slice(&key_bytes)
                    .map_err(|e| OmemoError::Crypto(e.to_string()))?;
                let mut payload_bytes = plaintext.into_bytes();
                let tag = cipher
                    .encrypt_in_place_detached(Nonce::from_slice(&iv), b"", &mut payload_bytes)
                    .map_err(|e| OmemoError::Crypto(e.to_string()))?;

                let mut transport = Vec::with_capacity(32);
                transport.extend_from_slice(&key_bytes);
                transport.extend_from_slice(tag.as_slice());

                let mut header_keys = Vec::new();
                let mut skipped_recipients = Vec::new();
                for recipient in dedupe_recipients(recipients) {
                    let address =
                        Address::new(recipient.jid.as_bytes(), recipient.device_id as i32);
                    if !open
                        .store_context
                        .contains_session(&address)
                        .map_err(|e| OmemoError::Signal(e.to_string()))?
                    {
                        let bundle = match build_pre_key_bundle(&open.context, &recipient) {
                            Ok(bundle) => bundle,
                            Err(err) => {
                                tracing::warn!(
                                    jid = %recipient.jid,
                                    device_id = recipient.device_id,
                                    error = %err,
                                    "Skipping invalid OMEMO recipient bundle"
                                );
                                skipped_recipients.push(format!(
                                    "{}#{} (bundle: {})",
                                    recipient.jid, recipient.device_id, err
                                ));
                                continue;
                            }
                        };
                        if let Err(err) =
                            SessionBuilder::new(&open.context, &open.store_context, &address)
                                .process_pre_key_bundle(&bundle)
                        {
                            let err = OmemoError::Signal(err.to_string());
                            tracing::warn!(
                                jid = %recipient.jid,
                                device_id = recipient.device_id,
                                error = %err,
                                "Skipping OMEMO recipient after prekey bundle processing failure"
                            );
                            skipped_recipients.push(format!(
                                "{}#{} (session bootstrap: {})",
                                recipient.jid, recipient.device_id, err
                            ));
                            continue;
                        }
                    }

                    let session_cipher =
                        match SessionCipher::new(&open.context, &open.store_context, &address) {
                            Ok(cipher) => cipher,
                            Err(err) => {
                                let err = OmemoError::Signal(err.to_string());
                                tracing::warn!(
                                    jid = %recipient.jid,
                                    device_id = recipient.device_id,
                                    error = %err,
                                    "Skipping OMEMO recipient after session cipher creation failure"
                                );
                                skipped_recipients.push(format!(
                                    "{}#{} (session cipher: {})",
                                    recipient.jid, recipient.device_id, err
                                ));
                                continue;
                            }
                        };
                    let ciphertext = match session_cipher.encrypt(&transport) {
                        Ok(ciphertext) => ciphertext,
                        Err(err) => {
                            let err = OmemoError::Signal(err.to_string());
                            tracing::warn!(
                                jid = %recipient.jid,
                                device_id = recipient.device_id,
                                error = %err,
                                "Skipping OMEMO recipient after encrypt failure"
                            );
                            skipped_recipients.push(format!(
                                "{}#{} (encrypt: {})",
                                recipient.jid, recipient.device_id, err
                            ));
                            continue;
                        }
                    };
                    let serialized = ciphertext
                        .serialize()
                        .map_err(|e| OmemoError::Signal(e.to_string()))?;
                    let is_prekey = matches!(
                        ciphertext
                            .get_type()
                            .map_err(|e| OmemoError::Signal(e.to_string()))?,
                        CiphertextType::PreKey
                    );
                    header_keys.push(Key {
                        rid: recipient.device_id,
                        prekey: is_prekey,
                        data: serialized.as_slice().to_vec(),
                    });
                }

                if header_keys.is_empty() {
                    let details = if skipped_recipients.is_empty() {
                        "no usable OMEMO recipients".to_string()
                    } else {
                        format!(
                            "no usable OMEMO recipients; skipped {}",
                            skipped_recipients.join(", ")
                        )
                    };
                    return Err(OmemoError::Signal(details));
                }

                Ok((
                    Encrypted {
                        header: Header {
                            sid: local_device_id,
                            keys: header_keys,
                            iv: IV { data: iv.to_vec() },
                        },
                        payload: Some(Payload {
                            data: payload_bytes,
                        }),
                    },
                    StoreMetadata {
                        device_id: open.local.device_id,
                        fingerprint: local_fingerprint(&open.local)?,
                        migration_state: open.local.migration_state,
                        prekeys_available: open.prekeys_available,
                        profile_tag_state: Some(open.profile_tag_state),
                    },
                ))
            },
        )
        .await;

        match result {
            Ok((encrypted, metadata)) => {
                self.apply_metadata(metadata).await;
                self.clear_error().await;
                Ok(encrypted)
            }
            Err(err) => {
                self.record_error(err.to_string()).await;
                Err(err)
            }
        }
    }

    pub async fn decrypt(
        &self,
        sender_jid: &str,
        sender_device_id: u32,
        encrypted: Encrypted,
    ) -> Result<DecryptResult, OmemoError> {
        let requested_device_id = self.requested_device_id;
        let sender_jid = sender_jid.to_string();
        let result = run_blocking(
            Arc::clone(&self.store),
            Arc::clone(&self.session_lock),
            move |store| {
                let open = store.open_signal_state(requested_device_id)?;
                let local_device_id = open.local.device_id;
                let local_key = encrypted
                    .header
                    .keys
                    .iter()
                    .find(|key| key.rid == local_device_id)
                    .cloned()
                    .ok_or(OmemoError::NoKeyForDevice)?;
                let payload = encrypted.payload.ok_or(OmemoError::MissingPayload)?;

                let address = Address::new(sender_jid.as_bytes(), sender_device_id as i32);
                let session_cipher =
                    SessionCipher::new(&open.context, &open.store_context, &address)
                        .map_err(|e| OmemoError::Signal(e.to_string()))?;

                let transport = if local_key.prekey {
                    let message = PreKeySignalMessage::deserialize_with_context(
                        &open.context,
                        &local_key.data,
                    )
                    .map_err(|e| OmemoError::Signal(e.to_string()))?;
                    session_cipher
                        .decrypt_pre_key_signal_message(&message)
                        .map_err(|e| OmemoError::Signal(e.to_string()))?
                } else {
                    let message =
                        SignalMessage::deserialize_with_context(&open.context, &local_key.data)
                            .map_err(|e| OmemoError::Signal(e.to_string()))?;
                    session_cipher
                        .decrypt_signal_message(&message)
                        .map_err(|e| OmemoError::Signal(e.to_string()))?
                };

                let transport_bytes = transport.as_slice();
                if transport_bytes.len() < 32 {
                    return Err(OmemoError::InvalidTransportKey);
                }

                let cipher = Aes128Gcm::new_from_slice(&transport_bytes[..16])
                    .map_err(|e| OmemoError::Crypto(e.to_string()))?;
                let tag = GenericArray::clone_from_slice(&transport_bytes[16..32]);
                let mut plaintext = payload.data;
                cipher
                    .decrypt_in_place_detached(
                        Nonce::from_slice(&encrypted.header.iv.data),
                        b"",
                        &mut plaintext,
                        &tag,
                    )
                    .map_err(|e| OmemoError::Crypto(e.to_string()))?;

                let text =
                    String::from_utf8(plaintext).map_err(|e| OmemoError::Crypto(e.to_string()))?;
                Ok((
                    DecryptResult {
                        plaintext: text,
                        used_prekey: local_key.prekey,
                    },
                    StoreMetadata {
                        device_id: open.local.device_id,
                        fingerprint: local_fingerprint(&open.local)?,
                        migration_state: open.local.migration_state,
                        prekeys_available: open.prekeys_available,
                        profile_tag_state: Some(open.profile_tag_state),
                    },
                ))
            },
        )
        .await;

        match result {
            Ok((decrypted, metadata)) => {
                self.apply_metadata(metadata).await;
                if decrypted.used_prekey {
                    self.mark_bundle_needs_publish().await;
                } else {
                    self.clear_error().await;
                }
                Ok(decrypted)
            }
            Err(err) => {
                self.record_error(err.to_string()).await;
                Err(err)
            }
        }
    }

    pub async fn save_remote_device_list(
        &self,
        jid: &str,
        devices: &[u32],
    ) -> Result<(), OmemoError> {
        let jid = jid.to_string();
        let devices = devices.to_vec();
        run_blocking(
            Arc::clone(&self.store),
            Arc::clone(&self.session_lock),
            move |store| Ok(store.save_remote_device_list(&jid, &devices)?),
        )
        .await
    }

    pub async fn save_remote_bundle(
        &self,
        jid: &str,
        device_id: u32,
        bundle: &Bundle,
    ) -> Result<(), OmemoError> {
        let jid = jid.to_string();
        let bundle_xml = {
            let element = xmpp_parsers::minidom::Element::from(bundle.clone());
            let mut bytes = Vec::new();
            element
                .write_to(&mut bytes)
                .map_err(|e| OmemoError::Signal(e.to_string()))?;
            String::from_utf8(bytes).map_err(|e| OmemoError::Signal(e.to_string()))?
        };
        run_blocking(
            Arc::clone(&self.store),
            Arc::clone(&self.session_lock),
            move |store| Ok(store.save_remote_bundle(&jid, device_id, &bundle_xml)?),
        )
        .await
    }

    pub async fn mark_bundle_published(&self) {
        let mut diagnostics = self.diagnostics.write().await;
        diagnostics.bundle_published = true;
        diagnostics.last_omemo_error = None;
    }

    pub async fn mark_bundle_needs_publish(&self) {
        self.diagnostics.write().await.bundle_published = false;
    }

    pub async fn record_error(&self, message: String) {
        self.diagnostics.write().await.last_omemo_error = Some(message);
    }

    pub async fn clear_error(&self) {
        self.diagnostics.write().await.last_omemo_error = None;
    }

    pub async fn diagnostics(&self) -> OmemoDiagnostics {
        self.diagnostics.read().await.clone()
    }

    async fn apply_metadata(&self, metadata: StoreMetadata) {
        let mut diagnostics = self.diagnostics.write().await;
        diagnostics.device_id = Some(metadata.device_id);
        diagnostics.fingerprint = Some(metadata.fingerprint);
        diagnostics.prekeys_available = metadata.prekeys_available;
        diagnostics.migration_state = metadata.migration_state.as_str().to_string();
        diagnostics.profile_tag_state = profile_tag_label(metadata.profile_tag_state);
    }
}

/// Label the supplied metadata, using `unknown` when it has no tag state.
fn profile_tag_label(state: Option<store::ProfileTagState>) -> String {
    state.map_or_else(|| "unknown".to_string(), |state| state.as_str().to_string())
}

fn local_fingerprint(local: &store::LocalSignalState) -> Result<String, OmemoError> {
    let public = local
        .identity_key_pair
        .public()
        .serialize()
        .map_err(|e| OmemoError::Signal(e.to_string()))?;
    Ok(hex::encode(public.as_slice().get(1..).unwrap_or(&[])))
}

/// Run one store operation on a blocking task, serialised against every other
/// operation on the same account.
///
/// `session_lock` is the G5 per-account lock described on
/// [`OmemoManager::session_lock`], obtained from [`account_session_lock`] so
/// that every manager over the same store directory passes the same one. It is
/// held inside the blocking closure so no async task is blocked on it, and the
/// guard is dropped when the closure returns, so no caller resumes while it is
/// still held and no caller-side lock is ever taken under it.
async fn run_blocking<F, R>(
    store: Arc<OmemoStore>,
    session_lock: Arc<tokio::sync::Mutex<()>>,
    f: F,
) -> Result<R, OmemoError>
where
    F: FnOnce(&OmemoStore) -> Result<R, OmemoError> + Send + 'static,
    R: Send + 'static,
{
    tokio::task::spawn_blocking(move || {
        let _guard = session_lock.blocking_lock();
        f(&store)
    })
    .await
    .map_err(|e| OmemoError::Task(e.to_string()))?
}

fn build_pre_key_bundle(
    context: &libsignal_protocol::Context,
    remote: &RemoteDeviceBundle,
) -> Result<PreKeyBundle, OmemoError> {
    let identity_key =
        remote.bundle.identity_key.as_ref().ok_or_else(|| {
            OmemoError::MissingBundleData(format!("identity_key for {}", remote.jid))
        })?;
    let signed_pre_key_public = remote
        .bundle
        .signed_pre_key_public
        .as_ref()
        .ok_or_else(|| {
            OmemoError::MissingBundleData(format!("signed_pre_key for {}", remote.jid))
        })?;
    let signature = remote
        .bundle
        .signed_pre_key_signature
        .as_ref()
        .ok_or_else(|| {
            OmemoError::MissingBundleData(format!("signed_pre_key_signature for {}", remote.jid))
        })?;
    let pre_key = remote
        .bundle
        .prekeys
        .as_ref()
        .and_then(|prekeys| prekeys.keys.first())
        .ok_or_else(|| OmemoError::MissingBundleData(format!("prekeys for {}", remote.jid)))?;

    let identity_key =
        libsignal_protocol::keys::PublicKey::decode_point(context, &identity_key.data)
            .map_err(|e| OmemoError::Signal(e.to_string()))?;
    let signed_pre_key =
        libsignal_protocol::keys::PublicKey::decode_point(context, &signed_pre_key_public.data)
            .map_err(|e| OmemoError::Signal(e.to_string()))?;
    let pre_key_public = libsignal_protocol::keys::PublicKey::decode_point(context, &pre_key.data)
        .map_err(|e| OmemoError::Signal(e.to_string()))?;

    PreKeyBundle::builder()
        .registration_id(registration_id_from_device_id(remote.device_id))
        .device_id(remote.device_id as i32)
        .identity_key(&identity_key)
        .pre_key(pre_key.pre_key_id, &pre_key_public)
        .signed_pre_key(
            signed_pre_key_public.signed_pre_key_id.unwrap_or(1),
            &signed_pre_key,
        )
        .signature(&signature.data)
        .build()
        .map_err(|e| OmemoError::Signal(e.to_string()))
}

fn dedupe_recipients(recipients: Vec<RemoteDeviceBundle>) -> Vec<RemoteDeviceBundle> {
    let mut seen = std::collections::HashSet::new();
    recipients
        .into_iter()
        .filter(|recipient| seen.insert((recipient.jid.clone(), recipient.device_id)))
        .collect()
}

fn bare_jid(jid: &str) -> &str {
    jid.split('/').next().unwrap_or(jid)
}

#[cfg(test)]
mod tests {
    use secrecy::SecretString;
    use tempfile::TempDir;

    use super::*;

    fn config_for(jid: &str, store_dir: PathBuf) -> XmppConfig {
        XmppConfig {
            jid: jid.to_string(),
            password: SecretString::from("password".to_string()),
            allow_from: vec!["*".to_string()],
            dm_policy: "open".to_string(),
            allow_rooms: vec![],
            encrypted_rooms: vec![],
            device_id: 0,
            omemo_store_dir: store_dir,
            allow_plaintext_fallback: false,
            max_messages_per_hour: 0,
            max_delayed_message_age_secs: 3600,
            muc_history_max_stanzas: 0,
        }
    }

    fn remote_bundle(jid: &str, device_id: u32, bundle: Bundle) -> RemoteDeviceBundle {
        RemoteDeviceBundle {
            jid: jid.to_string(),
            device_id,
            bundle,
        }
    }

    #[tokio::test]
    async fn profile_diagnostics_follow_applied_metadata_across_session_lookups() {
        let dir = TempDir::new().unwrap();
        let config = config_for("alice@example.com/laptop", dir.path().to_path_buf());
        let store = OmemoStore::new(dir.path()).unwrap();
        store.initialize(0).unwrap();
        store.retag_persisted_identity(Some(pq::TEST_PRIOR_PROFILE.to_string()));

        let manager = OmemoManager::new(&config).await.unwrap();
        assert_eq!(manager.diagnostics().await.profile_tag_state, "purged");

        assert!(!manager.has_session("bob@example.com", 9).await.unwrap());
        assert_eq!(manager.diagnostics().await.profile_tag_state, "purged");
        manager.bundle().await.unwrap();
        assert_eq!(manager.diagnostics().await.profile_tag_state, "current");
    }

    #[tokio::test]
    async fn bundle_and_device_list_are_available_after_init() {
        let dir = TempDir::new().unwrap();
        let manager = OmemoManager::new(&config_for(
            "bot@example.com/resource",
            dir.path().to_path_buf(),
        ))
        .await
        .unwrap();

        let device_list = manager.device_list().await.unwrap();
        let bundle = manager.bundle().await.unwrap();

        assert_eq!(device_list.devices.len(), 1);
        assert!(bundle.identity_key.is_some());
        assert!(bundle.signed_pre_key_public.is_some());
        assert!(
            bundle
                .prekeys
                .as_ref()
                .is_some_and(|value| !value.keys.is_empty())
        );
    }

    #[tokio::test]
    async fn first_encrypted_dm_bootstraps_session_and_decrypts() {
        let alice_dir = TempDir::new().unwrap();
        let bob_dir = TempDir::new().unwrap();

        let alice = OmemoManager::new(&config_for(
            "alice@example.com/laptop",
            alice_dir.path().to_path_buf(),
        ))
        .await
        .unwrap();
        let bob = OmemoManager::new(&config_for(
            "bob@example.com/phone",
            bob_dir.path().to_path_buf(),
        ))
        .await
        .unwrap();

        let bob_device_id = bob.device_id().await;
        let bob_bundle = bob.bundle().await.unwrap();

        let encrypted = tokio::time::timeout(
            std::time::Duration::from_secs(10),
            alice.encrypt(
                "hello bob",
                vec![remote_bundle("bob@example.com", bob_device_id, bob_bundle)],
            ),
        )
        .await
        .expect("alice encrypt should complete")
        .unwrap();

        let bob_key = encrypted
            .header
            .keys
            .iter()
            .find(|key| key.rid == bob_device_id)
            .unwrap();
        assert!(
            bob_key.prekey,
            "first message should bootstrap with a prekey"
        );

        let decrypted = tokio::time::timeout(
            std::time::Duration::from_secs(10),
            bob.decrypt("alice@example.com", alice.device_id().await, encrypted),
        )
        .await
        .expect("bob decrypt should complete")
        .unwrap();

        assert_eq!(decrypted.plaintext, "hello bob");
        assert!(decrypted.used_prekey);
    }

    #[tokio::test]
    async fn follow_up_message_uses_persisted_session_after_restart() {
        let alice_dir = TempDir::new().unwrap();
        let bob_dir = TempDir::new().unwrap();

        let alice_config = config_for("alice@example.com/laptop", alice_dir.path().to_path_buf());
        let bob_config = config_for("bob@example.com/phone", bob_dir.path().to_path_buf());

        let alice = OmemoManager::new(&alice_config).await.unwrap();
        let bob = OmemoManager::new(&bob_config).await.unwrap();

        let alice_device_id = alice.device_id().await;
        let alice_bundle = alice.bundle().await.unwrap();
        let bob_device_id = bob.device_id().await;
        let bob_bundle = bob.bundle().await.unwrap();

        let first = tokio::time::timeout(
            std::time::Duration::from_secs(10),
            alice.encrypt(
                "initial session",
                vec![remote_bundle(
                    "bob@example.com",
                    bob_device_id,
                    bob_bundle.clone(),
                )],
            ),
        )
        .await
        .expect("initial alice encrypt should complete")
        .unwrap();
        tokio::time::timeout(
            std::time::Duration::from_secs(10),
            bob.decrypt("alice@example.com", alice_device_id, first),
        )
        .await
        .expect("initial bob decrypt should complete")
        .unwrap();

        let reply = tokio::time::timeout(
            std::time::Duration::from_secs(10),
            bob.encrypt(
                "reply",
                vec![remote_bundle(
                    "alice@example.com",
                    alice_device_id,
                    alice_bundle,
                )],
            ),
        )
        .await
        .expect("bob reply encrypt should complete")
        .unwrap();
        let alice_key = reply
            .header
            .keys
            .iter()
            .find(|key| key.rid == alice_device_id)
            .unwrap();
        assert!(
            !alice_key.prekey,
            "reply after decrypt should use the established session",
        );
        tokio::time::timeout(
            std::time::Duration::from_secs(10),
            alice.decrypt("bob@example.com", bob_device_id, reply),
        )
        .await
        .expect("alice reply decrypt should complete")
        .unwrap();

        let alice_restarted = OmemoManager::new(&alice_config).await.unwrap();
        let bob_restarted = OmemoManager::new(&bob_config).await.unwrap();
        let follow_up = tokio::time::timeout(
            std::time::Duration::from_secs(10),
            alice_restarted.encrypt(
                "follow up",
                vec![remote_bundle("bob@example.com", bob_device_id, bob_bundle)],
            ),
        )
        .await
        .expect("follow-up alice encrypt should complete")
        .unwrap();

        let bob_key = follow_up
            .header
            .keys
            .iter()
            .find(|key| key.rid == bob_device_id)
            .unwrap();
        assert!(
            !bob_key.prekey,
            "follow-up message should use the persisted Signal session",
        );

        let decrypted = tokio::time::timeout(
            std::time::Duration::from_secs(10),
            bob_restarted.decrypt(
                "alice@example.com",
                alice_restarted.device_id().await,
                follow_up,
            ),
        )
        .await
        .expect("follow-up bob decrypt should complete")
        .unwrap();

        assert_eq!(decrypted.plaintext, "follow up");
        assert!(!decrypted.used_prekey);
    }

    #[tokio::test]
    async fn decrypt_bootstrap_creates_session_for_sender_device() {
        let alice_dir = TempDir::new().unwrap();
        let bob_dir = TempDir::new().unwrap();

        let alice = OmemoManager::new(&config_for(
            "alice@example.com/laptop",
            alice_dir.path().to_path_buf(),
        ))
        .await
        .unwrap();
        let bob = OmemoManager::new(&config_for(
            "bob@example.com/phone",
            bob_dir.path().to_path_buf(),
        ))
        .await
        .unwrap();

        let bob_device_id = bob.device_id().await;
        let bob_bundle = bob.bundle().await.unwrap();

        let encrypted = alice
            .encrypt(
                "hello bob",
                vec![remote_bundle("bob@example.com", bob_device_id, bob_bundle)],
            )
            .await
            .unwrap();
        let alice_device_id = alice.device_id().await;

        bob.decrypt("alice@example.com", alice_device_id, encrypted)
            .await
            .unwrap();

        assert!(
            bob.has_session("alice@example.com", alice_device_id)
                .await
                .unwrap()
        );
    }

    #[tokio::test]
    async fn remote_prekey_bundle_uses_zero_registration_id_for_legacy_omemo() {
        let bob_dir = TempDir::new().unwrap();
        let bob = OmemoManager::new(&config_for(
            "bob@example.com/phone",
            bob_dir.path().to_path_buf(),
        ))
        .await
        .unwrap();

        let remote = remote_bundle(
            "bob@example.com",
            bob.device_id().await,
            bob.bundle().await.unwrap(),
        );
        let context =
            libsignal_protocol::Context::new(libsignal_protocol::crypto::DefaultCrypto).unwrap();
        let bundle = build_pre_key_bundle(&context, &remote).unwrap();

        assert_eq!(bundle.registration_id(), 0);
    }

    #[tokio::test]
    async fn encrypt_skips_invalid_recipient_bundle_if_another_device_is_valid() {
        let alice_dir = TempDir::new().unwrap();
        let bob_dir = TempDir::new().unwrap();

        let alice = OmemoManager::new(&config_for(
            "alice@example.com/laptop",
            alice_dir.path().to_path_buf(),
        ))
        .await
        .unwrap();
        let bob = OmemoManager::new(&config_for(
            "bob@example.com/phone",
            bob_dir.path().to_path_buf(),
        ))
        .await
        .unwrap();

        let mut invalid_bundle = bob.bundle().await.unwrap();
        invalid_bundle
            .signed_pre_key_signature
            .as_mut()
            .expect("signed prekey signature")
            .data[0] ^= 0xFF;

        let valid_device_id = bob.device_id().await;
        let encrypted = alice
            .encrypt(
                "hello bob",
                vec![
                    remote_bundle("bob@example.com", 999_999, invalid_bundle),
                    remote_bundle(
                        "bob@example.com",
                        valid_device_id,
                        bob.bundle().await.unwrap(),
                    ),
                ],
            )
            .await
            .unwrap();

        assert!(
            encrypted
                .header
                .keys
                .iter()
                .any(|key| key.rid == valid_device_id)
        );
        assert!(encrypted.header.keys.iter().all(|key| key.rid != 999_999));
    }

    /// The profile in [`pq`] claims a message format and a key-agreement curve
    /// for the session this path negotiates. The library exposes neither as an
    /// algorithm identifier, so the claim is pinned to the one thing it does
    /// expose — the session version that selects `SG_CIPHER_AES_CBC_PKCS5` over
    /// AES-CTR in `session_cipher.c` — read back from a real established
    /// session rather than asserted from a constant.
    #[tokio::test]
    async fn established_session_negotiates_the_version_the_profile_assumes() {
        let alice_dir = TempDir::new().unwrap();
        let bob_dir = TempDir::new().unwrap();

        let alice = OmemoManager::new(&config_for(
            "alice@example.com/laptop",
            alice_dir.path().to_path_buf(),
        ))
        .await
        .unwrap();
        let bob = OmemoManager::new(&config_for(
            "bob@example.com/phone",
            bob_dir.path().to_path_buf(),
        ))
        .await
        .unwrap();

        let bob_device_id = bob.device_id().await;
        let bob_bundle = bob.bundle().await.unwrap();
        alice
            .encrypt(
                "establish a session",
                vec![remote_bundle("bob@example.com", bob_device_id, bob_bundle)],
            )
            .await
            .unwrap();

        let version = run_blocking(
            Arc::clone(&alice.store),
            Arc::clone(&alice.session_lock),
            move |store| {
                let open = store.open_signal_state(0)?;
                // `Address` wraps an `Rc`, so it is built inside the blocking
                // closure rather than captured by it.
                let address = Address::new("bob@example.com".as_bytes(), bob_device_id as i32);
                let record = open
                    .store_context
                    .load_session(&address)
                    .map_err(|e| OmemoError::Signal(e.to_string()))?;
                Ok(record.state().version())
            },
        )
        .await
        .unwrap();

        assert_eq!(
            version,
            pq::EXPECTED_SESSION_VERSION,
            "profile assumes message format version {}",
            pq::EXPECTED_SESSION_VERSION
        );
    }

    /// With no existing session, a tampered signed prekey must fail at
    /// bootstrap for the named device. Established sessions bypass bootstrap.
    #[tokio::test]
    async fn tampered_signed_prekey_fails_fresh_session_bootstrap() {
        let alice_dir = TempDir::new().unwrap();
        let bob_dir = TempDir::new().unwrap();

        let alice = OmemoManager::new(&config_for(
            "alice@example.com/laptop",
            alice_dir.path().to_path_buf(),
        ))
        .await
        .unwrap();
        let bob = OmemoManager::new(&config_for(
            "bob@example.com/phone",
            bob_dir.path().to_path_buf(),
        ))
        .await
        .unwrap();

        let mut tampered = bob.bundle().await.unwrap();
        tampered
            .signed_pre_key_signature
            .as_mut()
            .expect("signed prekey signature")
            .data[0] ^= 0xFF;

        let bob_device_id = bob.device_id().await;
        let result = alice
            .encrypt(
                "should not produce a key",
                vec![remote_bundle("bob@example.com", bob_device_id, tampered)],
            )
            .await;

        let err = result.expect_err("a tampered signature must not yield a session");
        let expected = format!(
            "no usable OMEMO recipients; skipped bob@example.com#{bob_device_id} (session bootstrap: "
        );
        assert!(
            matches!(&err, OmemoError::Signal(details) if details.starts_with(&expected)),
            "expected a bootstrap failure for the skipped device, got: {err}"
        );

        assert!(
            !alice
                .has_session("bob@example.com", bob_device_id)
                .await
                .unwrap(),
            "a rejected bundle must leave no session behind for that device"
        );
    }

    /// G4: under `hybrid-required` a classical session must not produce an
    /// `Encrypted` value. The path cannot negotiate post-quantum, so the send
    /// fails closed instead of quietly succeeding as a classical session.
    #[tokio::test]
    async fn hybrid_required_policy_fails_the_send_closed() {
        let alice_dir = TempDir::new().unwrap();
        let bob_dir = TempDir::new().unwrap();

        let alice = OmemoManager::new(&config_for(
            "alice@example.com/laptop",
            alice_dir.path().to_path_buf(),
        ))
        .await
        .unwrap();
        let bob = OmemoManager::new(&config_for(
            "bob@example.com/phone",
            bob_dir.path().to_path_buf(),
        ))
        .await
        .unwrap();

        let bob_device_id = bob.device_id().await;

        let err = alice
            .enforce_kex_policy(pq::OmemoKexPolicy::HybridRequired)
            .await
            .expect_err("a classical path must not satisfy hybrid-required");
        assert!(
            matches!(err, OmemoError::KexPolicyViolation { .. }),
            "expected a policy violation, got: {err}"
        );
        let rendered = err.to_string();
        assert!(rendered.contains("hybrid-required"), "{rendered}");
        assert!(
            rendered.contains(pq::WIRE_NAMESPACE),
            "the error names the algorithm profile only: {rendered}"
        );

        assert!(
            !alice
                .has_session("bob@example.com", bob_device_id)
                .await
                .unwrap(),
            "a policy violation must not leave a session behind"
        );
        assert_eq!(
            alice.diagnostics().await.last_kex_verdict.as_deref(),
            Some("downgraded")
        );
    }

    /// The default policy tolerates the classical path and records the verdict
    /// in diagnostics, with algorithm names only.
    #[tokio::test]
    async fn default_policy_classifies_the_classical_path_as_a_fallback() {
        let alice_dir = TempDir::new().unwrap();
        let alice = OmemoManager::with_kex_policy(
            &config_for("alice@example.com/laptop", alice_dir.path().to_path_buf()),
            pq::OmemoKexPolicy::HybridFirst,
        )
        .await
        .unwrap();

        let verdict = alice
            .enforce_kex_policy(alice.kex_policy())
            .await
            .expect("hybrid-first tolerates a classical session");
        assert_eq!(verdict, pq::OmemoKexVerdict::ClassicalFallback);

        let diagnostics = alice.diagnostics().await;
        assert_eq!(
            diagnostics.kex_policy,
            pq::OmemoKexPolicy::HybridFirst.to_string()
        );
        assert_eq!(
            diagnostics.last_kex_verdict.as_deref(),
            Some("classical-fallback")
        );
        let algorithms = diagnostics
            .last_kex_algorithms
            .expect("the classified algorithms are recorded");
        assert_eq!(algorithms.namespace, pq::WIRE_NAMESPACE);
        assert!(!algorithms.post_quantum);
    }

    /// A `hybrid-required` manager refuses to encrypt at all, so no ciphertext
    /// can be produced under a policy the path cannot satisfy.
    #[tokio::test]
    async fn encrypt_refuses_before_producing_ciphertext_under_hybrid_required() {
        let alice_dir = TempDir::new().unwrap();
        let bob_dir = TempDir::new().unwrap();

        let bob = OmemoManager::new(&config_for(
            "bob@example.com/phone",
            bob_dir.path().to_path_buf(),
        ))
        .await
        .unwrap();
        let bob_device_id = bob.device_id().await;
        let bob_bundle = bob.bundle().await.unwrap();

        let alice = OmemoManager::with_kex_policy(
            &config_for("alice@example.com/laptop", alice_dir.path().to_path_buf()),
            pq::OmemoKexPolicy::HybridRequired,
        )
        .await
        .unwrap();

        assert_eq!(alice.kex_policy(), pq::OmemoKexPolicy::HybridRequired);

        let err = alice
            .encrypt(
                "must not be encrypted",
                vec![remote_bundle("bob@example.com", bob_device_id, bob_bundle)],
            )
            .await
            .expect_err("encrypt must fail closed under hybrid-required");
        assert!(
            matches!(err, OmemoError::KexPolicyViolation { .. }),
            "expected a policy violation, got: {err}"
        );
        assert!(
            !alice
                .has_session("bob@example.com", bob_device_id)
                .await
                .unwrap(),
            "no session may be bootstrapped when the policy refuses the send"
        );
    }

    /// Concurrent encrypts on one session must not lose a ratchet step.
    ///
    /// Gate G5's §7.7 MUST. `OmemoStore::open_signal_state` builds a fresh
    /// [`libsignal_protocol::Context`] per call, so the library's own
    /// `signal_lock` cannot serialise two calls; without the manager's
    /// per-account lock, two concurrent `encrypt` calls could load the same
    /// session record and overwrite one another's ratchet updates.
    ///
    /// The assertion is on the receiver: every encrypted message must decrypt,
    /// and the decrypted texts must be exactly the sent set.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn concurrent_encrypts_on_one_session_all_decrypt() {
        const MESSAGES: [&str; 6] = ["one", "two", "three", "four", "five", "six"];

        let alice_dir = TempDir::new().unwrap();
        let bob_dir = TempDir::new().unwrap();

        let alice = OmemoManager::new(&config_for(
            "alice@example.com/laptop",
            alice_dir.path().to_path_buf(),
        ))
        .await
        .unwrap();
        let bob = OmemoManager::new(&config_for(
            "bob@example.com/phone",
            bob_dir.path().to_path_buf(),
        ))
        .await
        .unwrap();

        let bob_device_id = bob.device_id().await;
        let bob_bundle = bob.bundle().await.unwrap();
        let alice_device_id = alice.device_id().await;

        // Bootstrap the session first, so every concurrent call below takes
        // the same established ratchet rather than racing to build one.
        let bootstrap = alice
            .encrypt(
                "bootstrap",
                vec![remote_bundle(
                    "bob@example.com",
                    bob_device_id,
                    bob_bundle.clone(),
                )],
            )
            .await
            .unwrap();
        bob.decrypt("alice@example.com", alice_device_id, bootstrap)
            .await
            .unwrap();

        let mut tasks = Vec::new();
        for text in MESSAGES {
            let alice = alice.clone();
            let recipients = vec![remote_bundle(
                "bob@example.com",
                bob_device_id,
                bob_bundle.clone(),
            )];
            tasks.push(tokio::spawn(async move {
                alice.encrypt(text, recipients).await.map(|e| (text, e))
            }));
        }

        let mut encrypted = Vec::new();
        for task in tasks {
            encrypted.push(task.await.expect("encrypt task must not panic").unwrap());
        }

        // Every message must decrypt, and none may be a duplicate of another:
        // a lost ratchet step surfaces here as a decrypt failure or a reused
        // message key rather than as a silent success.
        let mut decrypted: Vec<String> = Vec::new();
        for (text, stanza) in encrypted {
            let result = bob
                .decrypt("alice@example.com", alice_device_id, stanza)
                .await
                .unwrap_or_else(|err| panic!("{text:?} must decrypt, got: {err}"));
            decrypted.push(result.plaintext);
        }

        let mut expected: Vec<String> = MESSAGES.iter().map(|text| text.to_string()).collect();
        decrypted.sort();
        expected.sort();
        assert_eq!(decrypted, expected, "every concurrent send must survive");
    }

    /// Two concurrent first opens and a later replacement share one identity
    /// and one lock, including when the configured directory is missing.
    #[tokio::test]
    async fn independently_built_managers_over_one_store_share_the_lock() {
        let dir = TempDir::new().unwrap();
        let config = config_for("alice@example.com/laptop", dir.path().join("new/store"));
        let (first, second) =
            tokio::try_join!(OmemoManager::new(&config), OmemoManager::new(&config)).unwrap();
        let replacement = OmemoManager::new(&config).await.unwrap();

        assert_eq!(first.device_id().await, second.device_id().await);
        assert_eq!(first.device_id().await, replacement.device_id().await);
        let _guard = first.session_lock.try_lock().unwrap();
        assert!(second.session_lock.try_lock().is_err());
        assert!(replacement.session_lock.try_lock().is_err());
    }

    /// A symlink can name the configured root or just its `v2` directory.
    /// Repointing it after construction must not redirect a manager's I/O.
    #[cfg(unix)]
    #[tokio::test]
    async fn symlinked_stores_keep_the_original_lock_and_data_directory() {
        use std::os::unix::fs::symlink;

        let dir = TempDir::new().unwrap();
        let root = dir.path().join("store");
        let root_link = dir.path().join("alias");
        let other_root = dir.path().join("other");
        let v2_link = other_root.join("v2");
        let redirected = TempDir::new().unwrap();
        let config = config_for("alice@example.com/laptop", root.clone());
        let first = OmemoManager::new(&config).await.unwrap();
        symlink(&root, &root_link).unwrap();
        std::fs::create_dir(&other_root).unwrap();
        symlink(root.join("v2"), &v2_link).unwrap();

        for (path, link) in [(&root_link, &root_link), (&other_root, &v2_link)] {
            let alias = config_for(&config.jid, path.clone());
            let manager = OmemoManager::new(&alias).await.unwrap();
            assert!(Arc::ptr_eq(&first.session_lock, &manager.session_lock));

            std::fs::remove_file(link).unwrap();
            symlink(redirected.path(), link).unwrap();
            manager.bundle().await.unwrap();
            assert_eq!(
                manager.diagnostics().await.fingerprint,
                first.diagnostics().await.fingerprint
            );
            assert!(
                std::fs::read_dir(redirected.path())
                    .unwrap()
                    .next()
                    .is_none()
            );
        }
    }

    /// Open the same fresh store concurrently through a direct path and a
    /// sibling's `..`, then alternate the sends between the two managers.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn two_managers_over_one_store_serialise_concurrent_sends() {
        const MESSAGES: [&str; 6] = ["one", "two", "three", "four", "five", "six"];

        let alice_dir = TempDir::new().unwrap();
        let bob_dir = TempDir::new().unwrap();

        let sibling = alice_dir.path().join("sibling");
        std::fs::create_dir(&sibling).unwrap();
        let alice_config = config_for("alice@example.com/laptop", alice_dir.path().join("store"));
        let alias_config = config_for(&alice_config.jid, sibling.join("../store"));
        let bob = OmemoManager::new(&config_for(
            "bob@example.com/phone",
            bob_dir.path().to_path_buf(),
        ))
        .await
        .unwrap();

        let (first, second) = tokio::try_join!(
            OmemoManager::new(&alice_config),
            OmemoManager::new(&alias_config)
        )
        .unwrap();

        assert_eq!(first.device_id().await, second.device_id().await);
        assert!(
            Arc::ptr_eq(&first.session_lock, &second.session_lock),
            "both managers must serialise on the same account lock"
        );

        let bob_device_id = bob.device_id().await;
        let bob_bundle = bob.bundle().await.unwrap();
        let alice_device_id = first.device_id().await;

        let bootstrap = first
            .encrypt(
                "bootstrap",
                vec![remote_bundle(
                    "bob@example.com",
                    bob_device_id,
                    bob_bundle.clone(),
                )],
            )
            .await
            .unwrap();
        bob.decrypt("alice@example.com", alice_device_id, bootstrap)
            .await
            .unwrap();

        let mut tasks = Vec::new();
        for (index, text) in MESSAGES.into_iter().enumerate() {
            // Alternate senders so an unsynchronised pair of managers would
            // interleave on the same session record.
            let manager = if index % 2 == 0 {
                first.clone()
            } else {
                second.clone()
            };
            let recipients = vec![remote_bundle(
                "bob@example.com",
                bob_device_id,
                bob_bundle.clone(),
            )];
            tasks.push(tokio::spawn(async move {
                manager.encrypt(text, recipients).await.map(|e| (text, e))
            }));
        }

        let mut encrypted = Vec::new();
        for task in tasks {
            encrypted.push(task.await.expect("encrypt task must not panic").unwrap());
        }

        let mut decrypted: Vec<String> = Vec::new();
        for (text, stanza) in encrypted {
            let result = bob
                .decrypt("alice@example.com", alice_device_id, stanza)
                .await
                .unwrap_or_else(|err| panic!("{text:?} must decrypt, got: {err}"));
            decrypted.push(result.plaintext);
        }

        let mut expected: Vec<String> = MESSAGES.iter().map(|text| text.to_string()).collect();
        decrypted.sort();
        expected.sort();
        assert_eq!(
            decrypted, expected,
            "every send across both managers must survive"
        );
    }

    /// Even the same JID can have two independent stores.
    #[tokio::test]
    async fn unrelated_store_directories_keep_independent_locks() {
        let dir = TempDir::new().unwrap();
        let a = config_for("alice@example.com/laptop", dir.path().join("a"));
        let b = config_for(&a.jid, dir.path().join("b"));
        let (first, second) =
            tokio::try_join!(OmemoManager::new(&a), OmemoManager::new(&b)).unwrap();

        let _guard = first.session_lock.try_lock().unwrap();
        assert!(second.session_lock.try_lock().is_ok());
    }

    /// Both directory preparation and reading state under the lock can fail.
    /// Fixing either problem must allow a later attempt to proceed.
    #[tokio::test]
    async fn a_failed_initialisation_still_permits_a_later_retry() {
        let dir = TempDir::new().unwrap();
        let config = config_for("alice@example.com/laptop", dir.path().to_path_buf());

        let v2 = dir.path().join("v2");
        std::fs::write(&v2, b"not a directory").unwrap();
        assert!(matches!(
            OmemoManager::new(&config).await,
            Err(OmemoError::Store(OmemoStoreError::Io(_)))
        ));
        std::fs::remove_file(&v2).unwrap();

        std::fs::create_dir(&v2).unwrap();
        let identity = v2.join("identity.json");
        std::fs::write(&identity, b"invalid json").unwrap();
        let failed = OmemoManager::new(&config).await;
        assert!(matches!(
            failed,
            Err(OmemoError::Store(OmemoStoreError::Json(_)))
        ));

        std::fs::remove_file(identity).unwrap();

        let retried = OmemoManager::new(&config)
            .await
            .expect("a later attempt over the same directory must succeed");
        assert!(
            retried.device_id().await > 0,
            "the retry must reach the store and resolve a device id"
        );
    }
}
