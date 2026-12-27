//! OMEMO persistence backed by libsignal-compatible serialized records.

use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::time::SystemTime;

#[cfg(test)]
use std::collections::BTreeMap;

use base64::{Engine, engine::general_purpose::STANDARD as B64};
use libsignal_protocol::Serializable;
use libsignal_protocol::crypto::DefaultCrypto;
use libsignal_protocol::keys::{IdentityKeyPair, PreKey, PublicKey, SessionSignedPreKey};
use libsignal_protocol::stores::{
    IdentityKeyStore, PreKeyStore, SerializedSession, SessionStore, SignedPreKeyStore,
};
use libsignal_protocol::{
    Address, Context, StoreContext, generate_identity_key_pair, generate_pre_keys,
    generate_signed_pre_key, store_context,
};
use serde::{Deserialize, Serialize};
use thiserror::Error;
use xmpp_parsers::legacy_omemo::{
    Bundle, IdentityKey, PreKeyPublic, Prekeys, SignedPreKeyPublic, SignedPreKeySignature,
};

use super::pq;

const STORE_VERSION: u32 = 3;
const ACTIVE_SIGNED_PRE_KEY_ID: u32 = 1;
const TARGET_PRE_KEY_COUNT: u32 = 100;
const MIN_PRE_KEY_COUNT: usize = 20;

/// Upper bound for local device IDs, including those assigned by older builds.
const MAX_DEVICE_ID: u32 = 0x7fff_ffff;

/// Directory name prefix for an in-flight profile migration.
///
/// The suffix is the single remaining staging entry, so a store that finds one
/// on open was interrupted mid-migration and can be repaired.
const PROFILE_STAGING_PREFIX: &str = ".profile-";
const PROFILE_STAGING_NEXT: &str = "next";
const PROFILE_STAGING_JOURNAL: &str = "journal";
const IDENTITY_FILE: &str = "identity.json";

/// How one successful store open resolved the persisted profile tag.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProfileTagState {
    /// A fresh store or an identity written before profile tags existed.
    Absent,
    /// The persisted identity carried this path's own tag and was kept.
    Current,
    /// An explicitly supported migration replaced the signed and one-time
    /// prekeys, retaining the local identity, device ID and peer trust pins.
    Purged,
}

impl ProfileTagState {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Absent => "absent",
            Self::Current => "current",
            Self::Purged => "purged",
        }
    }
}

#[derive(Debug, Error)]
pub enum OmemoStoreError {
    #[error("I/O error: {0}")]
    Io(#[from] io::Error),
    #[error("serialization error: {0}")]
    Json(#[from] serde_json::Error),
    #[error("base64 decode error: {0}")]
    Base64(#[from] base64::DecodeError),
    #[error("signal error: {0}")]
    Signal(String),
    #[error("record not found: {0}")]
    NotFound(String),
    #[error("unsupported OMEMO store profile")]
    UnsupportedProfile,
    #[error("incomplete replacement OMEMO prekey pool")]
    IncompletePreKeyPool,
    #[error("OMEMO profile migration rollback failed; previous records retained for recovery")]
    ProfileRollback,
    #[error("unrecoverable interrupted OMEMO profile migration; staging retained at {0:?}")]
    InterruptedMigration(PathBuf),
    #[error("interrupted OMEMO profile migration journal could not be read")]
    JournalUnreadable,
    #[error("an exported OMEMO store cannot be imported over an existing one at {0:?}")]
    ImportDestinationExists(PathBuf),
    #[error("invalid OMEMO device ID {0}: expected a positive 31-bit ID")]
    InvalidDeviceId(u32),
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum MigrationState {
    Fresh,
    LegacyIdentityPreserved,
    LegacyDeviceIdPreserved,
    LegacyDeviceIdOnly,
}

impl MigrationState {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Fresh => "fresh",
            Self::LegacyIdentityPreserved => "legacy_identity_preserved",
            Self::LegacyDeviceIdPreserved => "legacy_device_id_preserved",
            Self::LegacyDeviceIdOnly => "legacy_device_id_only",
        }
    }
}

#[derive(Debug, Clone)]
pub struct StoreMetadata {
    pub device_id: u32,
    pub fingerprint: String,
    pub migration_state: MigrationState,
    pub prekeys_available: usize,
    /// The profile tag result for the open that produced this metadata.
    pub profile_tag_state: Option<ProfileTagState>,
}

#[derive(Debug, Clone)]
pub struct LocalSignalState {
    pub device_id: u32,
    pub registration_id: u32,
    pub identity_key_pair: IdentityKeyPair,
    pub signed_pre_key_id: u32,
    pub signed_pre_key: SessionSignedPreKey,
    pub migration_state: MigrationState,
}

pub struct OpenSignalState {
    pub context: Context,
    pub store_context: StoreContext,
    pub local: LocalSignalState,
    pub prekeys_available: usize,
    pub profile_tag_state: ProfileTagState,
}

#[derive(Debug, Clone)]
pub struct OmemoStore {
    root: PathBuf,
    v2_dir: PathBuf,
}

#[derive(Debug, Serialize, Deserialize)]
struct IdentityDisk {
    version: u32,
    device_id: u32,
    registration_id: u32,
    identity_key_pair_b64: String,
    signed_pre_key_id: u32,
    signed_pre_key_b64: String,
    next_pre_key_id: u32,
    migration_state: MigrationState,
    /// Only an omitted field denotes a pre-tag store. Explicit null is invalid.
    #[serde(
        default,
        deserialize_with = "present_profile_tag",
        skip_serializing_if = "Option::is_none"
    )]
    profile_tag: Option<String>,
}

fn present_profile_tag<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<String>, D::Error> {
    String::deserialize(deserializer)
        .map(Some)
        .map_err(|_| serde::de::Error::custom("invalid OMEMO profile tag"))
}

#[derive(Debug, Serialize, Deserialize)]
struct SessionDisk {
    session_b64: String,
    extra_data_b64: Option<String>,
}

/// One completed step of a profile migration, in the order it was applied.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
enum JournalStep {
    /// The live directory was moved into the staging directory.
    Backup { name: String },
    /// A staged directory was moved into the live store.
    Install { name: String },
    /// The staged identity was moved to the live identity's temporary path.
    StageIdentity,
    /// The live identity was moved into the staging directory.
    BackupIdentity,
    /// The live identity was replaced by its temporary path.
    CommitIdentity,
}

/// Durable record of a profile migration, written before each step is applied.
///
/// Every entry is appended with its data `fsync`ed, so an interrupted
/// migration can be replayed backwards from the last entry that reached disk.
/// `completed` is set once the forward run has finished, so a later open can
/// tell a finished migration from one that is still being undone.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct MigrationJournal {
    steps: Vec<JournalStep>,
    /// Whether the forward run completed. Absent in an earlier journal.
    #[serde(default)]
    completed: bool,
    /// How many steps, counted from the start, have been undone so far.
    #[serde(default)]
    undone: usize,
}

impl MigrationJournal {
    fn new() -> Self {
        Self {
            steps: Vec::new(),
            completed: false,
            undone: 0,
        }
    }

    /// The steps still to reverse, newest forward step first.
    fn outstanding(&self) -> &[JournalStep] {
        let applied = self.steps.len().saturating_sub(self.undone);
        &self.steps[..applied]
    }

    /// Record one more reversal as durable, before the next one is applied.
    fn record_undone(&mut self, journal_path: &Path) -> io::Result<()> {
        self.undone = self.undone.saturating_add(1);
        write_journal(journal_path, self)
    }

    /// Forget recorded progress so a later open re-derives every step.
    fn reset_progress(&mut self, journal_path: &Path) -> io::Result<()> {
        self.undone = 0;
        write_journal(journal_path, self)
    }
}

#[derive(Debug, Serialize, Deserialize)]
struct DeviceListCacheDisk {
    devices: Vec<u32>,
}

#[derive(Debug, Serialize, Deserialize)]
struct BundleCacheDisk {
    bundle_xml: String,
}

#[derive(Debug, Serialize, Deserialize)]
struct LegacyIdentityDisk {
    device_id: u32,
    ik_priv: String,
    ik_pub: String,
}

impl OmemoStore {
    /// Prepare directories without reading any account state. Keep the root for
    /// legacy identity migration and resolve `v2` separately: it can itself be
    /// a symlink. The manager uses the same resolved path for locking and I/O.
    pub fn new(root: &Path) -> Result<Self, OmemoStoreError> {
        fs::create_dir_all(root)?;
        let root = root.canonicalize()?;
        let v2_dir = root.join("v2");
        fs::create_dir_all(&v2_dir)?;
        Ok(Self {
            root,
            v2_dir: v2_dir.canonicalize()?,
        })
    }

    pub fn initialize(&self, requested_device_id: u32) -> Result<StoreMetadata, OmemoStoreError> {
        let state = self.open_signal_state(requested_device_id)?;
        Ok(StoreMetadata {
            device_id: state.local.device_id,
            fingerprint: identity_fingerprint(
                state
                    .local
                    .identity_key_pair
                    .public()
                    .serialize()
                    .map_err(|e| OmemoStoreError::Signal(e.to_string()))?
                    .as_slice(),
            ),
            migration_state: state.local.migration_state.clone(),
            prekeys_available: state.prekeys_available,
            profile_tag_state: Some(state.profile_tag_state),
        })
    }

    pub fn open_signal_state(
        &self,
        requested_device_id: u32,
    ) -> Result<OpenSignalState, OmemoStoreError> {
        // Zero requests automatic selection. Reject invalid configuration
        // before recovery can change an interrupted migration's staging tree.
        if requested_device_id != 0 {
            validate_device_id(requested_device_id)?;
        }
        let context =
            Context::new(DefaultCrypto).map_err(|e| OmemoStoreError::Signal(e.to_string()))?;
        // Before any account state is read: a store interrupted mid-migration
        // must never be served from a half-installed profile.
        self.recover_interrupted_migration()?;
        let (state, profile_tag_state) =
            self.load_or_init_local_state(&context, requested_device_id)?;
        let prekeys_available = if profile_tag_state == ProfileTagState::Purged {
            // Migration checks the entire replacement pool before commit.
            TARGET_PRE_KEY_COUNT as usize
        } else {
            self.ensure_prekeys(&context, &state)?
        };
        let store_context = self.create_store_context(&context, &state)?;

        Ok(OpenSignalState {
            context,
            store_context,
            local: state,
            prekeys_available,
            profile_tag_state,
        })
    }

    pub fn build_local_bundle(
        &self,
        requested_device_id: u32,
    ) -> Result<(Bundle, StoreMetadata), OmemoStoreError> {
        let state = self.open_signal_state(requested_device_id)?;
        let bundle = self.bundle_from_state(&state.local)?;
        Ok((
            bundle,
            StoreMetadata {
                device_id: state.local.device_id,
                fingerprint: identity_fingerprint(
                    state
                        .local
                        .identity_key_pair
                        .public()
                        .serialize()
                        .map_err(|e| OmemoStoreError::Signal(e.to_string()))?
                        .as_slice(),
                ),
                migration_state: state.local.migration_state.clone(),
                prekeys_available: state.prekeys_available,
                profile_tag_state: Some(state.profile_tag_state),
            },
        ))
    }

    pub fn save_remote_device_list(
        &self,
        jid: &str,
        devices: &[u32],
    ) -> Result<(), OmemoStoreError> {
        let path = self.device_list_cache_path(jid);
        let bytes = serde_json::to_vec_pretty(&DeviceListCacheDisk {
            devices: devices.to_vec(),
        })?;
        self.atomic_write(&path, &bytes)
    }

    pub fn save_remote_bundle(
        &self,
        jid: &str,
        device_id: u32,
        bundle_xml: &str,
    ) -> Result<(), OmemoStoreError> {
        let path = self.bundle_cache_path(jid, device_id);
        let bytes = serde_json::to_vec_pretty(&BundleCacheDisk {
            bundle_xml: bundle_xml.to_string(),
        })?;
        self.atomic_write(&path, &bytes)
    }

    fn create_store_context(
        &self,
        context: &Context,
        local: &LocalSignalState,
    ) -> Result<StoreContext, OmemoStoreError> {
        let public_key = local
            .identity_key_pair
            .public()
            .serialize()
            .map_err(|e| OmemoStoreError::Signal(e.to_string()))?
            .as_slice()
            .to_vec();
        let private_key = local
            .identity_key_pair
            .private()
            .serialize()
            .map_err(|e| OmemoStoreError::Signal(e.to_string()))?
            .as_slice()
            .to_vec();

        store_context(
            context,
            FilePreKeyStore {
                dir: self.prekeys_dir(),
            },
            FileSignedPreKeyStore {
                dir: self.signed_prekeys_dir(),
            },
            FileSessionStore {
                dir: self.sessions_dir(),
            },
            FileIdentityStore {
                dir: self.trusted_identities_dir(),
                public_key,
                private_key,
                registration_id: local.registration_id,
            },
        )
        .map_err(|e| OmemoStoreError::Signal(e.to_string()))
    }

    fn load_or_init_local_state(
        &self,
        context: &Context,
        requested_device_id: u32,
    ) -> Result<(LocalSignalState, ProfileTagState), OmemoStoreError> {
        let identity_path = self.identity_path();
        if identity_path.try_exists()? {
            let disk: IdentityDisk = serde_json::from_slice(&fs::read(&identity_path)?)?;
            return self.load_persisted_state(context, disk);
        }

        let migrated = self.try_migrate_legacy_identity(context, requested_device_id)?;
        let state = if let Some((identity_key_pair, device_id, migration_state)) = migrated {
            let registration_id = registration_id_from_device_id(device_id);
            let signed_pre_key = generate_signed_pre_key(
                context,
                &identity_key_pair,
                ACTIVE_SIGNED_PRE_KEY_ID,
                SystemTime::now(),
            )
            .map_err(|e| OmemoStoreError::Signal(e.to_string()))?;
            LocalSignalState {
                device_id,
                registration_id,
                identity_key_pair,
                signed_pre_key_id: ACTIVE_SIGNED_PRE_KEY_ID,
                signed_pre_key,
                migration_state,
            }
        } else {
            let device_id = choose_device_id(requested_device_id, None);
            let identity_key_pair = generate_identity_key_pair(context)
                .map_err(|e| OmemoStoreError::Signal(e.to_string()))?;
            let registration_id = registration_id_from_device_id(device_id);
            let signed_pre_key = generate_signed_pre_key(
                context,
                &identity_key_pair,
                ACTIVE_SIGNED_PRE_KEY_ID,
                SystemTime::now(),
            )
            .map_err(|e| OmemoStoreError::Signal(e.to_string()))?;
            LocalSignalState {
                device_id,
                registration_id,
                identity_key_pair,
                signed_pre_key_id: ACTIVE_SIGNED_PRE_KEY_ID,
                signed_pre_key,
                migration_state: MigrationState::Fresh,
            }
        };

        self.persist_local_state(&state, 1)?;
        Ok((state, ProfileTagState::Absent))
    }

    /// Validate the recovered identity before any profile or envelope rewrite.
    /// Earlier releases could persist an out-of-range ID. A new configuration
    /// must never silently renumber that account.
    fn load_persisted_state(
        &self,
        context: &Context,
        disk: IdentityDisk,
    ) -> Result<(LocalSignalState, ProfileTagState), OmemoStoreError> {
        validate_device_id(disk.device_id)?;
        let tag_state = Self::resolve_profile_tag(disk.profile_tag.as_deref())?;
        let identity_key_pair =
            IdentityKeyPair::deserialize(&B64.decode(disk.identity_key_pair_b64.as_bytes())?)
                .map_err(|e| OmemoStoreError::Signal(e.to_string()))?;
        let expected_registration_id = registration_id_from_device_id(disk.device_id);

        let (signed_pre_key_id, signed_pre_key) = if tag_state == ProfileTagState::Purged {
            let replacement = generate_signed_pre_key(
                context,
                &identity_key_pair,
                ACTIVE_SIGNED_PRE_KEY_ID,
                SystemTime::now(),
            )
            .map_err(|e| OmemoStoreError::Signal(e.to_string()))?;
            (ACTIVE_SIGNED_PRE_KEY_ID, replacement)
        } else {
            let retained =
                SessionSignedPreKey::deserialize(&B64.decode(disk.signed_pre_key_b64.as_bytes())?)
                    .map_err(|e| OmemoStoreError::Signal(e.to_string()))?;
            (disk.signed_pre_key_id, retained)
        };

        let state = LocalSignalState {
            device_id: disk.device_id,
            registration_id: expected_registration_id,
            identity_key_pair,
            signed_pre_key_id,
            signed_pre_key,
            migration_state: disk.migration_state,
        };

        let envelope_stale =
            disk.version < STORE_VERSION || disk.registration_id != expected_registration_id;
        let next_pre_key_id = disk.next_pre_key_id.max(1);
        if tag_state == ProfileTagState::Purged {
            self.migrate_profile(context, &state, next_pre_key_id)?;
        } else if envelope_stale {
            let sessions_dir = self.sessions_dir();
            if sessions_dir.exists() {
                fs::remove_dir_all(&sessions_dir)?;
            }
            self.persist_local_state(&state, next_pre_key_id)?;
        }

        Ok((state, tag_state))
    }

    fn resolve_profile_tag(tag: Option<&str>) -> Result<ProfileTagState, OmemoStoreError> {
        match tag {
            None => Ok(ProfileTagState::Absent),
            Some(tag) if pq::serves_profile(tag) => Ok(ProfileTagState::Current),
            Some(tag) if pq::can_migrate_profile(tag) => Ok(ProfileTagState::Purged),
            Some(_) => {
                tracing::warn!(
                    reason = "unsupported-profile",
                    served = pq::PROFILE_TAG,
                    "refusing to open OMEMO store"
                );
                Err(OmemoStoreError::UnsupportedProfile)
            }
        }
    }

    /// Stage the full replacement on the same filesystem under the account
    /// lock. Peer trust pins stay in place throughout. The identity rename
    /// commits the new tag only after the new pool and signed prekey are live.
    ///
    /// Every step is journalled and `fsync`ed *before* it is applied, so a
    /// process killed part-way through leaves a record that
    /// [`Self::recover_interrupted_migration`] can replay backwards.
    fn migrate_profile(
        &self,
        context: &Context,
        state: &LocalSignalState,
        next_pre_key_id: u32,
    ) -> Result<(), OmemoStoreError> {
        let mut builder = tempfile::Builder::new();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            builder.permissions(fs::Permissions::from_mode(0o700));
        }
        let work = builder
            .prefix(PROFILE_STAGING_PREFIX)
            .tempdir_in(self.v2_dir())?;
        let staged = Self {
            root: self.root.clone(),
            v2_dir: work.path().join(PROFILE_STAGING_NEXT),
        };
        staged.persist_local_state(state, next_pre_key_id)?;
        if staged.ensure_prekeys(context, state)? != TARGET_PRE_KEY_COUNT as usize {
            return Err(OmemoStoreError::IncompletePreKeyPool);
        }

        let journal_path = work.path().join(PROFILE_STAGING_JOURNAL);
        let mut journal = MigrationJournal::new();
        let backup = Self {
            root: self.root.clone(),
            v2_dir: work.path().to_owned(),
        };
        let result = self.migration_plan().and_then(|plan| {
            plan.into_iter().try_for_each(|step| {
                let (from, to) = step_paths(self, &backup, &staged, &step);
                journalled_move(&journal_path, &mut journal, step, &from, &to)
            })
        });
        if result.is_err() {
            // Reverse through the journal's own progress accounting, the same
            // loop a later open uses, so a reversal interrupted again resumes
            // instead of replaying a record that is already back in place.
            if self
                .rollback_journal(work.path(), &journal_path, &mut journal)
                .is_err()
            {
                // Never let TempDir cleanup destroy an unrestored backup.
                let _ = work.keep();
                return Err(OmemoStoreError::ProfileRollback);
            }
        } else if let Err(error) = self.complete_migration(work.path(), &journal_path, &journal) {
            let _ = work.keep();
            return Err(error);
        }
        result.map_err(OmemoStoreError::Io)
    }

    /// Record the finished forward run, then retire its leftovers in order.
    ///
    /// The completion record outlives every record it describes: the retired
    /// copies go first and the journal is removed last, so an interruption
    /// part-way through cleanup leaves a staging directory that a later open
    /// still reads as "completed, finish the cleanup" rather than as an
    /// ambiguous backup.
    fn complete_migration(
        &self,
        staging: &Path,
        journal_path: &Path,
        journal: &MigrationJournal,
    ) -> Result<(), OmemoStoreError> {
        let mut completed = journal.clone();
        completed.completed = true;
        write_journal(journal_path, &completed).map_err(OmemoStoreError::Io)?;
        self.finish_completed_migration(staging, &completed)?;
        fs::remove_file(journal_path).map_err(|_| retained_err(staging))?;
        fs::remove_dir_all(staging).map_err(|_| retained_err(staging))?;
        Ok(())
    }

    /// The journalled steps a migration would apply, in order.
    fn migration_plan(&self) -> io::Result<Vec<JournalStep>> {
        let mut steps = Vec::new();
        for (name, dir) in MIGRATED_DIRS {
            if dir(self).try_exists()? {
                steps.push(JournalStep::Backup {
                    name: name.to_string(),
                });
            }
        }
        steps.extend(INSTALLED_DIRS.iter().map(|(name, _)| JournalStep::Install {
            name: name.to_string(),
        }));
        steps.push(JournalStep::StageIdentity);
        steps.push(JournalStep::BackupIdentity);
        steps.push(JournalStep::CommitIdentity);
        Ok(steps)
    }

    /// Undo an interrupted profile migration left behind by a killed process.
    ///
    /// Recovery runs before any account state is read, so a store is never
    /// served from a half-installed profile. A staging directory whose journal
    /// is missing or unreadable is retained and reported: this path never
    /// guesses which live material it might hold.
    fn recover_interrupted_migration(&self) -> Result<(), OmemoStoreError> {
        let mut staging_dirs = Vec::new();
        for entry in fs::read_dir(self.v2_dir())? {
            let entry = entry?;
            let file_name = entry.file_name();
            let is_staging = file_name
                .to_str()
                .is_some_and(|name| name.starts_with(PROFILE_STAGING_PREFIX));
            if is_staging && entry.file_type()?.is_dir() {
                staging_dirs.push(entry.path());
            }
        }
        staging_dirs.sort();
        for staging in staging_dirs {
            self.recover_one_staging_dir(&staging)?;
        }
        Ok(())
    }

    fn recover_one_staging_dir(&self, staging: &Path) -> Result<(), OmemoStoreError> {
        let retained = || retained_err(staging);
        let journal_path = staging.join(PROFILE_STAGING_JOURNAL);
        match read_journal(&journal_path)? {
            Some(journal) if journal.completed => {
                // The forward run finished, so this is cleanup rather than a
                // rollback: the live records are the migrated ones. The
                // completion record is dropped last, after every retired
                // copy, so an interruption here is never read as a rollback.
                self.finish_completed_migration(staging, &journal)?;
                fs::remove_file(&journal_path).map_err(|_| retained())?;
            }
            Some(mut journal) => {
                self.rollback_journal(staging, &journal_path, &mut journal)?;
            }
            None => {
                // No journal means no journalled step reached disk. Retired
                // live material can still be here from an older build, so only
                // a directory holding none of it may be discarded.
                if holds_retired_material(staging)? {
                    return Err(retained());
                }
            }
        }
        fs::remove_dir_all(staging).map_err(|_| retained())?;
        tracing::warn!(
            reason = "interrupted-profile-migration",
            "recovered an interrupted OMEMO profile migration"
        );
        Ok(())
    }

    /// Reverse the journalled steps this open has not reversed yet.
    ///
    /// Each reversal is recorded durably before the next one is attempted, so
    /// a rollback interrupted a second time resumes from that progress instead
    /// of replaying a step whose record is already back in place.
    fn rollback_journal(
        &self,
        staging: &Path,
        journal_path: &Path,
        journal: &mut MigrationJournal,
    ) -> Result<(), OmemoStoreError> {
        let retained = || retained_err(staging);
        let backup = Self {
            root: self.root.clone(),
            v2_dir: staging.to_path_buf(),
        };
        let staged = Self {
            root: self.root.clone(),
            v2_dir: staging.join(PROFILE_STAGING_NEXT),
        };
        let outstanding: Vec<JournalStep> = journal.outstanding().iter().rev().cloned().collect();
        for step in outstanding {
            if undo_step(self, &backup, &staged, &step).is_err() {
                return Err(retained());
            }
            if journal.record_undone(journal_path).is_err() {
                return Err(retained());
            }
        }
        if self.verify_rollback_restored(staging, journal).is_err() {
            // A rollback that cannot be verified keeps its staging directory
            // and forgets its progress, so a later open re-derives every step
            // from the journal instead of trusting a count that describes a
            // rollback which did not finish. Re-deriving is safe because an
            // already reversed step is recognised as reversed.
            let _ = journal.reset_progress(journal_path);
            return Err(retained());
        }
        Ok(())
    }

    /// Discard the retired leftovers of a migration whose forward run completed.
    ///
    /// The run is already durable, so this only removes the retired material;
    /// the live records are the migrated ones and are left alone. The journal
    /// that records the completion is not among the records removed here: its
    /// caller drops it only once every retired copy is gone.
    fn finish_completed_migration(
        &self,
        staging: &Path,
        journal: &MigrationJournal,
    ) -> Result<(), OmemoStoreError> {
        if !self.identity_path().try_exists()? {
            return Err(retained_err(staging));
        }
        for (retired, _) in self.retired_pairs(staging, journal) {
            if !retired.try_exists()? {
                continue;
            }
            let removed = if retired.is_dir() {
                fs::remove_dir_all(&retired)
            } else {
                fs::remove_file(&retired)
            };
            removed.map_err(|_| retained_err(staging))?;
        }
        Ok(())
    }

    /// Refuse to finish a rollback that did not put every record back.
    ///
    /// Every record the migration retired must be gone from staging with its
    /// live counterpart in place, and the live identity must exist. Staging
    /// that still holds retired material, or a live path that is missing,
    /// means the rollback is unfinished or the backup is gone; either way this
    /// must never be reported as a successful recovery.
    fn verify_rollback_restored(
        &self,
        staging: &Path,
        journal: &MigrationJournal,
    ) -> Result<(), OmemoStoreError> {
        if !self.identity_path().try_exists()? {
            return Err(retained_err(staging));
        }
        if journal.steps.contains(&JournalStep::StageIdentity)
            && !staging
                .join(PROFILE_STAGING_NEXT)
                .join(IDENTITY_FILE)
                .try_exists()?
        {
            // A complete rollback puts the staged replacement back where it
            // came from. Its absence means a step was skipped rather than
            // reversed, so the live identity may still be the replacement.
            return Err(retained_err(staging));
        }
        for (retired, live) in self.retired_pairs(staging, journal) {
            if retired.try_exists()? || !live.try_exists()? {
                return Err(retained_err(staging));
            }
        }
        Ok(())
    }

    /// The staging path and live path of every record a migration retired.
    fn retired_pairs(&self, staging: &Path, journal: &MigrationJournal) -> Vec<(PathBuf, PathBuf)> {
        let mut pairs: Vec<(PathBuf, PathBuf)> = journal
            .steps
            .iter()
            .filter_map(|step| match step {
                JournalStep::Backup { name } => Some((staging.join(name), self.named_path(name))),
                _ => None,
            })
            .collect();
        pairs.push((staging.join(RETIRED_IDENTITY), self.identity_path()));
        pairs
    }

    fn ensure_prekeys(
        &self,
        context: &Context,
        state: &LocalSignalState,
    ) -> Result<usize, OmemoStoreError> {
        fs::create_dir_all(self.prekeys_dir())?;
        fs::create_dir_all(self.signed_prekeys_dir())?;

        let current = self.count_files(&self.prekeys_dir())?;
        if current < MIN_PRE_KEY_COUNT {
            let next_pre_key_id = self.load_next_pre_key_id()?.max(1);
            let to_generate = TARGET_PRE_KEY_COUNT.saturating_sub(current as u32);
            if to_generate > 0 {
                let generated = generate_pre_keys(context, next_pre_key_id, to_generate)
                    .map_err(|e| OmemoStoreError::Signal(e.to_string()))?;
                let mut max_id = next_pre_key_id;
                for pre_key in generated {
                    let id = pre_key.id();
                    let bytes = pre_key
                        .serialize()
                        .map_err(|e| OmemoStoreError::Signal(e.to_string()))?;
                    self.atomic_write(&self.pre_key_path(id), bytes.as_slice())?;
                    max_id = max_id.max(id.saturating_add(1));
                }
                self.persist_local_state(state, max_id)?;
            }
        } else {
            self.persist_local_state(state, self.load_next_pre_key_id()?.max(1))?;
        }

        self.count_files(&self.prekeys_dir())
    }

    fn try_migrate_legacy_identity(
        &self,
        context: &Context,
        requested_device_id: u32,
    ) -> Result<Option<(IdentityKeyPair, u32, MigrationState)>, OmemoStoreError> {
        let legacy_path = self.root.join("identity_key.json");
        if !legacy_path.exists() {
            return Ok(None);
        }

        let legacy: LegacyIdentityDisk = serde_json::from_slice(&fs::read(legacy_path)?)?;
        // A zero ID means "generate one", so only a non-zero legacy ID is a
        // value this store could adopt.
        if legacy.device_id != 0 {
            validate_device_id(legacy.device_id)?;
        }
        let target_device_id = choose_device_id(requested_device_id, Some(legacy.device_id));

        let private_bytes = hex::decode(legacy.ik_priv)
            .map_err(|e| OmemoStoreError::Signal(format!("legacy identity decode failed: {e}")))?;
        let public_bytes =
            normalize_public_key(&hex::decode(legacy.ik_pub).map_err(|e| {
                OmemoStoreError::Signal(format!("legacy identity decode failed: {e}"))
            })?);

        let private_key =
            libsignal_protocol::keys::PrivateKey::decode_point(context, &private_bytes)
                .map_err(|e| OmemoStoreError::Signal(e.to_string()))?;
        let public_key = PublicKey::decode_point(context, &public_bytes)
            .map_err(|e| OmemoStoreError::Signal(e.to_string()))?;
        let identity_key_pair = IdentityKeyPair::new(&public_key, &private_key)
            .map_err(|e| OmemoStoreError::Signal(e.to_string()))?;

        let migration_state = if requested_device_id != 0 && requested_device_id != legacy.device_id
        {
            MigrationState::LegacyDeviceIdPreserved
        } else {
            MigrationState::LegacyIdentityPreserved
        };

        Ok(Some((identity_key_pair, target_device_id, migration_state)))
    }

    fn bundle_from_state(&self, local: &LocalSignalState) -> Result<Bundle, OmemoStoreError> {
        let identity_key = local
            .identity_key_pair
            .public()
            .serialize()
            .map_err(|e| OmemoStoreError::Signal(e.to_string()))?;
        let signed_pre_key = local
            .signed_pre_key
            .key_pair()
            .public()
            .serialize()
            .map_err(|e| OmemoStoreError::Signal(e.to_string()))?;

        let mut prekey_entries = Vec::new();
        for entry in fs::read_dir(self.prekeys_dir())? {
            let entry = entry?;
            if !entry.file_type()?.is_file() {
                continue;
            }
            let bytes = fs::read(entry.path())?;
            let pre_key =
                PreKey::deserialize(&bytes).map_err(|e| OmemoStoreError::Signal(e.to_string()))?;
            let public = pre_key
                .key_pair()
                .public()
                .serialize()
                .map_err(|e| OmemoStoreError::Signal(e.to_string()))?;
            prekey_entries.push(PreKeyPublic {
                pre_key_id: pre_key.id(),
                data: public.as_slice().to_vec(),
            });
        }
        prekey_entries.sort_by_key(|entry| entry.pre_key_id);

        Ok(Bundle {
            signed_pre_key_public: Some(SignedPreKeyPublic {
                signed_pre_key_id: Some(local.signed_pre_key_id),
                data: signed_pre_key.as_slice().to_vec(),
            }),
            signed_pre_key_signature: Some(SignedPreKeySignature {
                data: local.signed_pre_key.signature().to_vec(),
            }),
            identity_key: Some(IdentityKey {
                data: identity_key.as_slice().to_vec(),
            }),
            prekeys: Some(Prekeys {
                keys: prekey_entries,
            }),
        })
    }

    fn persist_local_state(
        &self,
        state: &LocalSignalState,
        next_pre_key_id: u32,
    ) -> Result<(), OmemoStoreError> {
        fs::create_dir_all(self.signed_prekeys_dir())?;

        let identity_key_pair = state
            .identity_key_pair
            .serialize()
            .map_err(|e| OmemoStoreError::Signal(e.to_string()))?;
        let signed_pre_key = state
            .signed_pre_key
            .serialize()
            .map_err(|e| OmemoStoreError::Signal(e.to_string()))?;

        let disk = IdentityDisk {
            version: STORE_VERSION,
            device_id: state.device_id,
            registration_id: state.registration_id,
            identity_key_pair_b64: B64.encode(identity_key_pair.as_slice()),
            signed_pre_key_id: state.signed_pre_key_id,
            signed_pre_key_b64: B64.encode(signed_pre_key.as_slice()),
            next_pre_key_id,
            migration_state: state.migration_state.clone(),
            profile_tag: Some(pq::PROFILE_TAG.to_string()),
        };

        let bytes = serde_json::to_vec_pretty(&disk)?;
        self.atomic_write(&self.identity_path(), &bytes)?;
        self.atomic_write(
            &self.signed_pre_key_path(state.signed_pre_key_id),
            signed_pre_key.as_slice(),
        )?;
        Ok(())
    }

    fn load_next_pre_key_id(&self) -> Result<u32, OmemoStoreError> {
        let path = self.identity_path();
        if !path.exists() {
            return Ok(1);
        }
        let disk: IdentityDisk = serde_json::from_slice(&fs::read(path)?)?;
        Ok(disk.next_pre_key_id.max(1))
    }

    /// Rewrite the persisted identity's algorithm tag, leaving every other
    /// field as it was on disk.
    ///
    /// Test-only: it is how a store written under another profile is staged
    /// without a second stack, which LunarWing does not have.
    #[cfg(test)]
    pub(super) fn retag_persisted_identity(&self, tag: Option<String>) {
        let path = self.identity_path();
        let mut disk: IdentityDisk = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        disk.profile_tag = tag;
        fs::write(&path, serde_json::to_vec_pretty(&disk).unwrap()).unwrap();
    }

    /// A supported migration retires sessions and caches but preserves pins.
    #[cfg(test)]
    fn stage_peer_records(&self) -> Address {
        let address = Address::new(b"bob@example.com", 9);
        let session = SessionDisk {
            session_b64: B64.encode([1u8, 2, 3]),
            extra_data_b64: None,
        };
        let session_path = self.session_path_for_addr(&address);
        fs::create_dir_all(session_path.parent().unwrap()).unwrap();
        fs::write(&session_path, serde_json::to_vec_pretty(&session).unwrap()).unwrap();

        let identity_path = self.trusted_identity_path_for_addr(&address);
        fs::create_dir_all(identity_path.parent().unwrap()).unwrap();
        fs::write(&identity_path, [9u8; 33]).unwrap();
        self.save_remote_device_list("bob@example.com", &[9])
            .unwrap();
        self.save_remote_bundle("bob@example.com", 9, "<bundle/>")
            .unwrap();
        address
    }

    fn count_files(&self, dir: &Path) -> Result<usize, OmemoStoreError> {
        if !dir.exists() {
            return Ok(0);
        }
        Ok(fs::read_dir(dir)?
            .filter_map(|entry| entry.ok())
            .filter_map(|entry| entry.file_type().ok())
            .filter(|file_type| file_type.is_file())
            .count())
    }

    fn atomic_write(&self, path: &Path, data: &[u8]) -> Result<(), OmemoStoreError> {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        let tmp = path.with_extension("tmp");
        let mut file = fs::File::create(&tmp)?;
        file.write_all(data)?;
        file.sync_all()?;
        fs::rename(tmp, path)?;
        Ok(())
    }

    pub(super) fn v2_dir(&self) -> &Path {
        &self.v2_dir
    }

    fn identity_path(&self) -> PathBuf {
        self.v2_dir().join(IDENTITY_FILE)
    }

    fn identity_tmp_path(&self) -> PathBuf {
        self.identity_path().with_extension("tmp")
    }

    /// A path under `v2` by the name used in a migration journal entry.
    fn named_path(&self, name: &str) -> PathBuf {
        self.v2_dir().join(name)
    }

    fn prekeys_dir(&self) -> PathBuf {
        self.v2_dir().join("prekeys")
    }

    fn signed_prekeys_dir(&self) -> PathBuf {
        self.v2_dir().join("signed_prekeys")
    }

    fn sessions_dir(&self) -> PathBuf {
        self.v2_dir().join("sessions")
    }

    fn trusted_identities_dir(&self) -> PathBuf {
        self.v2_dir().join("trusted_identities")
    }

    fn cache_dir(&self) -> PathBuf {
        self.v2_dir().join("cache")
    }

    fn pre_key_path(&self, id: u32) -> PathBuf {
        self.prekeys_dir().join(format!("{id}.bin"))
    }

    fn signed_pre_key_path(&self, id: u32) -> PathBuf {
        self.signed_prekeys_dir().join(format!("{id}.bin"))
    }

    fn address_dir(&self, base: &Path, name: &[u8]) -> PathBuf {
        base.join(hex::encode(name))
    }

    fn session_path_for_addr(&self, addr: &Address) -> PathBuf {
        self.address_dir(&self.sessions_dir(), addr.bytes())
            .join(format!("{}.json", addr.device_id()))
    }

    fn trusted_identity_path_for_addr(&self, addr: &Address) -> PathBuf {
        self.address_dir(&self.trusted_identities_dir(), addr.bytes())
            .join(format!("{}.bin", addr.device_id()))
    }

    fn device_list_cache_path(&self, jid: &str) -> PathBuf {
        self.cache_dir()
            .join("device_lists")
            .join(format!("{}.json", hex::encode(jid)))
    }

    fn bundle_cache_path(&self, jid: &str, device_id: u32) -> PathBuf {
        self.cache_dir()
            .join("bundles")
            .join(hex::encode(jid))
            .join(format!("{device_id}.json"))
    }
}

struct FilePreKeyStore {
    dir: PathBuf,
}

impl PreKeyStore for FilePreKeyStore {
    fn load(&self, id: u32, writer: &mut dyn Write) -> io::Result<()> {
        writer.write_all(&fs::read(self.dir.join(format!("{id}.bin")))?)
    }

    fn store(&self, id: u32, body: &[u8]) -> Result<(), libsignal_protocol::InternalError> {
        write_atomic_bytes(&self.dir.join(format!("{id}.bin")), body)
            .map_err(|_| libsignal_protocol::InternalError::Unknown)
    }

    fn contains(&self, id: u32) -> bool {
        self.dir.join(format!("{id}.bin")).exists()
    }

    fn remove(&self, id: u32) -> Result<(), libsignal_protocol::InternalError> {
        let path = self.dir.join(format!("{id}.bin"));
        if path.exists() {
            fs::remove_file(path).map_err(|_| libsignal_protocol::InternalError::Unknown)?;
        }
        Ok(())
    }
}

struct FileSignedPreKeyStore {
    dir: PathBuf,
}

impl SignedPreKeyStore for FileSignedPreKeyStore {
    fn load(&self, id: u32, writer: &mut dyn Write) -> io::Result<()> {
        writer.write_all(&fs::read(self.dir.join(format!("{id}.bin")))?)
    }

    fn store(&self, id: u32, body: &[u8]) -> Result<(), libsignal_protocol::InternalError> {
        write_atomic_bytes(&self.dir.join(format!("{id}.bin")), body)
            .map_err(|_| libsignal_protocol::InternalError::Unknown)
    }

    fn contains(&self, id: u32) -> bool {
        self.dir.join(format!("{id}.bin")).exists()
    }

    fn remove(&self, id: u32) -> Result<(), libsignal_protocol::InternalError> {
        let path = self.dir.join(format!("{id}.bin"));
        if path.exists() {
            fs::remove_file(path).map_err(|_| libsignal_protocol::InternalError::Unknown)?;
        }
        Ok(())
    }
}

struct FileSessionStore {
    dir: PathBuf,
}

impl SessionStore for FileSessionStore {
    fn load_session(
        &self,
        address: Address,
    ) -> Result<Option<SerializedSession>, libsignal_protocol::InternalError> {
        let path = address_path(&self.dir, &address, "json");
        if !path.exists() {
            return Ok(None);
        }
        let disk: SessionDisk = serde_json::from_slice(
            &fs::read(path).map_err(|_| libsignal_protocol::InternalError::Unknown)?,
        )
        .map_err(|_| libsignal_protocol::InternalError::Unknown)?;
        Ok(Some(SerializedSession {
            session: libsignal_protocol::Buffer::from(
                B64.decode(disk.session_b64.as_bytes())
                    .map_err(|_| libsignal_protocol::InternalError::Unknown)?,
            ),
            extra_data: match disk.extra_data_b64 {
                Some(extra) => Some(libsignal_protocol::Buffer::from(
                    B64.decode(extra.as_bytes())
                        .map_err(|_| libsignal_protocol::InternalError::Unknown)?,
                )),
                None => None,
            },
        }))
    }

    fn get_sub_device_sessions(
        &self,
        name: &[u8],
    ) -> Result<Vec<i32>, libsignal_protocol::InternalError> {
        let dir = self.dir.join(hex::encode(name));
        if !dir.exists() {
            return Ok(Vec::new());
        }
        let mut ids = Vec::new();
        for entry in fs::read_dir(dir).map_err(|_| libsignal_protocol::InternalError::Unknown)? {
            let entry = entry.map_err(|_| libsignal_protocol::InternalError::Unknown)?;
            let path = entry.path();
            let stem = path
                .file_stem()
                .and_then(|value| value.to_str())
                .ok_or(libsignal_protocol::InternalError::Unknown)?;
            let parsed = stem
                .parse::<i32>()
                .map_err(|_| libsignal_protocol::InternalError::Unknown)?;
            ids.push(parsed);
        }
        Ok(ids)
    }

    fn contains_session(&self, addr: Address) -> Result<bool, libsignal_protocol::InternalError> {
        Ok(address_path(&self.dir, &addr, "json").exists())
    }

    fn store_session(
        &self,
        addr: Address,
        session: SerializedSession,
    ) -> Result<(), libsignal_protocol::InternalError> {
        let path = address_path(&self.dir, &addr, "json");
        let disk = SessionDisk {
            session_b64: B64.encode(session.session.as_slice()),
            extra_data_b64: session.extra_data.map(|value| B64.encode(value.as_slice())),
        };
        let bytes = serde_json::to_vec_pretty(&disk)
            .map_err(|_| libsignal_protocol::InternalError::Unknown)?;
        write_atomic_bytes(&path, &bytes).map_err(|_| libsignal_protocol::InternalError::Unknown)
    }

    fn delete_session(&self, addr: Address) -> Result<(), libsignal_protocol::InternalError> {
        let path = address_path(&self.dir, &addr, "json");
        if path.exists() {
            fs::remove_file(path).map_err(|_| libsignal_protocol::InternalError::Unknown)?;
        }
        Ok(())
    }

    fn delete_all_sessions(&self, name: &[u8]) -> Result<usize, libsignal_protocol::InternalError> {
        let dir = self.dir.join(hex::encode(name));
        if !dir.exists() {
            return Ok(0);
        }
        let count = fs::read_dir(&dir)
            .map_err(|_| libsignal_protocol::InternalError::Unknown)?
            .filter_map(|entry| entry.ok())
            .count();
        fs::remove_dir_all(&dir).map_err(|_| libsignal_protocol::InternalError::Unknown)?;
        Ok(count)
    }
}

struct FileIdentityStore {
    dir: PathBuf,
    public_key: Vec<u8>,
    private_key: Vec<u8>,
    registration_id: u32,
}

impl IdentityKeyStore for FileIdentityStore {
    fn identity_key_pair(
        &self,
    ) -> Result<
        (libsignal_protocol::Buffer, libsignal_protocol::Buffer),
        libsignal_protocol::InternalError,
    > {
        Ok((
            libsignal_protocol::Buffer::from(self.public_key.clone()),
            libsignal_protocol::Buffer::from(self.private_key.clone()),
        ))
    }

    fn local_registration_id(&self) -> Result<u32, libsignal_protocol::InternalError> {
        Ok(self.registration_id)
    }

    fn is_trusted_identity(
        &self,
        address: Address,
        identity_key: &[u8],
    ) -> Result<bool, libsignal_protocol::InternalError> {
        let path = address_path(&self.dir, &address, "bin");
        if !path.exists() {
            return Ok(true);
        }
        let stored = fs::read(path).map_err(|_| libsignal_protocol::InternalError::Unknown)?;
        Ok(stored == identity_key)
    }

    fn save_identity(
        &self,
        address: Address,
        identity_key: &[u8],
    ) -> Result<(), libsignal_protocol::InternalError> {
        let path = address_path(&self.dir, &address, "bin");
        if identity_key.is_empty() {
            if path.exists() {
                fs::remove_file(path).map_err(|_| libsignal_protocol::InternalError::Unknown)?;
            }
            return Ok(());
        }
        write_atomic_bytes(&path, identity_key)
            .map_err(|_| libsignal_protocol::InternalError::Unknown)
    }
}

/// A directory a profile migration moves, by its name under `v2`.
type MigratedDir = (&'static str, fn(&OmemoStore) -> PathBuf);

/// Live directories a profile migration retires, by their name under `v2`.
const MIGRATED_DIRS: [MigratedDir; 4] = [
    ("sessions", OmemoStore::sessions_dir),
    ("cache", OmemoStore::cache_dir),
    ("prekeys", OmemoStore::prekeys_dir),
    ("signed_prekeys", OmemoStore::signed_prekeys_dir),
];

/// Directories a profile migration installs from its staging tree.
const INSTALLED_DIRS: [MigratedDir; 2] = [
    ("prekeys", OmemoStore::prekeys_dir),
    ("signed_prekeys", OmemoStore::signed_prekeys_dir),
];

const RETIRED_IDENTITY: &str = "identity.retired";

fn step_paths(
    live: &OmemoStore,
    backup: &OmemoStore,
    staged: &OmemoStore,
    step: &JournalStep,
) -> (PathBuf, PathBuf) {
    match step {
        JournalStep::Backup { name } => (live.named_path(name), backup.named_path(name)),
        JournalStep::Install { name } => (staged.named_path(name), live.named_path(name)),
        JournalStep::StageIdentity => (staged.identity_path(), live.identity_tmp_path()),
        JournalStep::BackupIdentity => {
            (live.identity_path(), backup.v2_dir().join(RETIRED_IDENTITY))
        }
        JournalStep::CommitIdentity => (live.identity_tmp_path(), live.identity_path()),
    }
}

/// Reverse one journalled step, distinguishing an outstanding move from a
/// move that is already reversed.
///
/// A forward move leaves its source absent, so at most one side of a step's
/// pair exists at any time. Nothing at the destination means the move was
/// journalled but never applied, and a source that is back in place means the
/// move has already been reversed — replaying it would move a restored record
/// out of the live store again. Only a move whose destination still holds the
/// record is outstanding.
///
/// The identity commit is the one step whose pair is not enough on its own:
/// reversing the two steps before it puts the original identity back and takes
/// the temporary one away, which is exactly the shape an applied commit leaves
/// behind. The retired copy still held in staging is what tells the two apart,
/// so without it the commit is already reversed and must not evict the
/// restored identity.
fn undo_step(
    live: &OmemoStore,
    backup: &OmemoStore,
    staged: &OmemoStore,
    step: &JournalStep,
) -> io::Result<()> {
    let (from, to) = step_paths(live, backup, staged, step);
    if !to.try_exists()? || from.try_exists()? {
        return Ok(());
    }
    if matches!(step, JournalStep::CommitIdentity)
        && !backup.v2_dir().join(RETIRED_IDENTITY).try_exists()?
    {
        return Ok(());
    }
    fs::rename(&to, &from)
}

fn journalled_move(
    journal_path: &Path,
    journal: &mut MigrationJournal,
    step: JournalStep,
    from: &Path,
    to: &Path,
) -> io::Result<()> {
    journal.steps.push(step);
    write_journal(journal_path, journal)?;
    fs::rename(from, to)
}

/// Write and `fsync` the next journal snapshot beside the journal.
///
/// The previous journal stays complete and readable until the snapshot is
/// renamed over it, so an interruption here never leaves an empty journal.
fn stage_journal(path: &Path, journal: &MigrationJournal) -> io::Result<PathBuf> {
    let bytes = serde_json::to_vec_pretty(journal).map_err(io::Error::other)?;
    let staged = path.with_extension("journal-tmp");
    let mut file = fs::File::create(&staged)?;
    file.write_all(&bytes)?;
    file.sync_all()?;
    Ok(staged)
}

/// Replace the journal with a complete snapshot, atomically.
fn publish_journal(staged: &Path, path: &Path) -> io::Result<()> {
    fs::rename(staged, path)
}

fn write_journal(path: &Path, journal: &MigrationJournal) -> io::Result<()> {
    let staged = stage_journal(path, journal)?;
    publish_journal(&staged, path)
}

fn read_journal(path: &Path) -> Result<Option<MigrationJournal>, OmemoStoreError> {
    match fs::read(path) {
        Ok(bytes) => serde_json::from_slice(&bytes)
            .map(Some)
            .map_err(|_| OmemoStoreError::JournalUnreadable),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(OmemoStoreError::Io(error)),
    }
}

fn holds_retired_material(staging: &Path) -> Result<bool, OmemoStoreError> {
    let mut names: Vec<String> = MIGRATED_DIRS
        .iter()
        .map(|(name, _)| (*name).to_string())
        .collect();
    names.push(RETIRED_IDENTITY.to_string());
    for name in names {
        if staging.join(name).try_exists()? {
            return Ok(true);
        }
    }
    Ok(false)
}

/// The error for a staging directory recovery could not finish.
fn retained_err(staging: &Path) -> OmemoStoreError {
    OmemoStoreError::InterruptedMigration(staging.to_path_buf())
}

fn choose_device_id(requested_device_id: u32, legacy_device_id: Option<u32>) -> u32 {
    if requested_device_id != 0 {
        requested_device_id
    } else {
        legacy_device_id
            .filter(|value| *value != 0)
            .unwrap_or_else(random_device_id)
    }
}

fn random_device_id() -> u32 {
    loop {
        let candidate = rand::random::<u32>() & MAX_DEVICE_ID;
        if candidate != 0 {
            return candidate;
        }
    }
}

fn normalize_public_key(bytes: &[u8]) -> Vec<u8> {
    if bytes.len() == 32 {
        let mut normalized = Vec::with_capacity(33);
        normalized.push(0x05);
        normalized.extend_from_slice(bytes);
        normalized
    } else {
        bytes.to_vec()
    }
}

fn write_atomic_bytes(path: &Path, body: &[u8]) -> io::Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let tmp = path.with_extension("tmp");
    let mut file = fs::File::create(&tmp)?;
    file.write_all(body)?;
    file.sync_all()?;
    fs::rename(tmp, path)?;
    Ok(())
}

fn address_path(base_dir: &Path, address: &Address, ext: &str) -> PathBuf {
    base_dir
        .join(hex::encode(address.bytes()))
        .join(format!("{}.{}", address.device_id(), ext))
}

/// Zero can request automatic selection in configuration or a legacy file.
/// An assigned `v2` identity must already have a usable ID.
fn validate_device_id(device_id: u32) -> Result<(), OmemoStoreError> {
    if !(1..=MAX_DEVICE_ID).contains(&device_id) {
        return Err(OmemoStoreError::InvalidDeviceId(device_id));
    }
    Ok(())
}

pub fn registration_id_from_device_id(device_id: u32) -> u32 {
    let _ = device_id;
    // Legacy OMEMO bundles do not transport a Signal registration ID, so
    // interoperable implementations use 0 instead of inventing one from the
    // XMPP device id.
    0
}

fn identity_fingerprint(public_key: &[u8]) -> String {
    // Legacy OMEMO clients such as Gajim display the identity fingerprint as
    // the public identity key hex without the leading type byte.
    hex::encode(public_key.get(1..).unwrap_or(public_key))
}

/// One record of a `v2` tree, keyed by its path relative to that tree.
///
/// Export and import are test-only because LunarWing has no second stack to
/// exchange them with: what they exercise is that a store's whole persisted
/// state survives a round trip and reopens unchanged.
#[cfg(test)]
#[derive(Debug, Clone, PartialEq, Eq)]
struct ExportedRecord {
    path: PathBuf,
    bytes: Vec<u8>,
}

/// Every file under `dir`, keyed by its path relative to `dir`.
#[cfg(test)]
fn export_records(dir: &Path) -> BTreeMap<PathBuf, Vec<u8>> {
    let mut records = BTreeMap::new();
    let Ok(entries) = fs::read_dir(dir) else {
        return records;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let name = PathBuf::from(entry.file_name());
        if path.is_dir() {
            for (nested, bytes) in export_records(&path) {
                records.insert(name.join(nested), bytes);
            }
        } else if let Ok(bytes) = fs::read(&path) {
            records.insert(name, bytes);
        }
    }
    records
}

/// Write an exported tree into a directory that does not exist yet.
///
/// Refusing an existing destination keeps an import from merging into, or
/// silently overwriting, a store that is already there.
#[cfg(test)]
fn import_records(dir: &Path, records: &[ExportedRecord]) -> Result<(), OmemoStoreError> {
    if dir.try_exists()? {
        return Err(OmemoStoreError::ImportDestinationExists(dir.to_path_buf()));
    }
    for record in records {
        let path = dir.join(&record.path);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        fs::write(path, &record.bytes)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use tempfile::TempDir;

    use super::*;

    pub(super) fn store_files(dir: &Path) -> BTreeMap<PathBuf, Vec<u8>> {
        let mut files = BTreeMap::new();
        for entry in fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                files.extend(store_files(&path));
            } else {
                files.insert(path.clone(), fs::read(path).unwrap());
            }
        }
        files
    }

    /// Reverse the newest outstanding step and abandon the rollback at one of
    /// three points: before any progress is written, after its snapshot has
    /// been staged, and after that snapshot has replaced the journal.
    fn interrupt_recovery(store: &OmemoStore, staging: &Path, cut: usize) {
        let journal_path = staging.join(PROFILE_STAGING_JOURNAL);
        let mut journal = read_journal(&journal_path).unwrap().unwrap();
        let (backup, staged) = staging_views(store, staging);
        let newest = journal
            .outstanding()
            .last()
            .cloned()
            .expect("an outstanding step");
        undo_step(store, &backup, &staged, &newest).unwrap();
        match cut {
            1 => {}
            2 => {
                let mut snapshot = journal.clone();
                snapshot.undone = snapshot.undone.saturating_add(1);
                stage_journal(&journal_path, &snapshot).unwrap();
            }
            _ => journal.record_undone(&journal_path).unwrap(),
        }
    }

    /// The live records only: a staging directory an interrupted migration
    /// leaves behind is not part of the tree a refusal must preserve.
    fn live_files(store: &OmemoStore) -> BTreeMap<PathBuf, Vec<u8>> {
        let mut files = BTreeMap::new();
        for entry in fs::read_dir(store.v2_dir()).unwrap() {
            let path = entry.unwrap().path();
            let is_staging = path
                .file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name.starts_with(PROFILE_STAGING_PREFIX));
            if is_staging {
                continue;
            }
            if path.is_dir() {
                files.extend(store_files(&path));
            } else {
                files.insert(path.clone(), fs::read(path).unwrap());
            }
        }
        files
    }

    fn remove_path(path: &Path) {
        if path.is_dir() {
            fs::remove_dir_all(path).unwrap();
        } else {
            fs::remove_file(path).unwrap();
        }
    }

    /// The backup and staged views a rollback of `staging` operates on.
    fn staging_views(store: &OmemoStore, staging: &Path) -> (OmemoStore, OmemoStore) {
        let backup = OmemoStore {
            root: store.root.clone(),
            v2_dir: staging.to_path_buf(),
        };
        let staged = OmemoStore {
            root: store.root.clone(),
            v2_dir: staging.join(PROFILE_STAGING_NEXT),
        };
        (backup, staged)
    }

    /// Stage the state a killed process leaves at step `step` of a real
    /// migration plan, stopped in one of the windows that step passes through.
    fn interrupt_forward_run(store: &OmemoStore, step: usize, window: &str) -> PathBuf {
        // The plan is derived from what is still live, so it has to be read
        // before the earlier steps move those directories into staging.
        let plan = store.migration_plan().unwrap();
        // Steps 1..step-1 are journalled and applied.
        let staging = interrupt_migration(store, step - 1);
        let journal_path = staging.join(PROFILE_STAGING_JOURNAL);
        let pending = plan[step - 1].clone();
        let mut journal = read_journal(&journal_path)
            .unwrap()
            .unwrap_or_else(MigrationJournal::new);
        journal.steps.push(pending);
        let (backup, staged) = staging_views(store, &staging);
        let (from, to) = step_paths(store, &backup, &staged, &journal.steps[step - 1]);
        match window {
            // The next snapshot is written but has not replaced the journal.
            "snapshot-staged" => {
                stage_journal(&journal_path, &journal).unwrap();
            }
            // The entry reached disk; its rename did not.
            "published" => write_journal(&journal_path, &journal).unwrap(),
            // The entry is published and its rename applied. A rename onto an
            // existing file replaces it, exactly as the forward run's commit
            // step does.
            "applied" => {
                write_journal(&journal_path, &journal).unwrap();
                fs::rename(from, to).unwrap();
            }
            // Stopped before this step's entry was written at all.
            _ => {}
        }
        staging
    }

    /// A store with peer records and a snapshot of its whole `v2` tree.
    fn migrated_store_fixture() -> (TempDir, OmemoStore, BTreeMap<PathBuf, Vec<u8>>) {
        let dir = TempDir::new().unwrap();
        let store = OmemoStore::new(dir.path()).unwrap();
        store.initialize(0).unwrap();
        store.stage_peer_records();
        let before = store_files(store.v2_dir());
        (dir, store, before)
    }

    /// A fully applied migration whose replacement identity a later open can
    /// serve, with the completion record published.
    fn completed_interrupted_migration_with_servable_replacement(store: &OmemoStore) -> PathBuf {
        let staging = store.v2_dir().join(".profile-interrupted");
        let (backup, staged) = staging_views(store, &staging);
        // Run the test transition on a copy to produce a signed prekey and a
        // complete, publishable one-time pool before simulating interrupted cleanup.
        fs::create_dir_all(staged.v2_dir()).unwrap();
        fs::copy(store.identity_path(), staged.identity_path()).unwrap();
        staged.retag_persisted_identity(Some(pq::TEST_PRIOR_PROFILE.to_string()));
        let replacement = staged.initialize(0).unwrap();
        assert_eq!(replacement.profile_tag_state, Some(ProfileTagState::Purged));

        let journal_path = staging.join(PROFILE_STAGING_JOURNAL);
        let mut journal = MigrationJournal::new();
        for step in store.migration_plan().unwrap() {
            let (from, to) = step_paths(store, &backup, &staged, &step);
            journalled_move(&journal_path, &mut journal, step, &from, &to).unwrap();
        }
        journal.completed = true;
        write_journal(&journal_path, &journal).unwrap();
        staging
    }

    /// Reverse the first `cut` steps of the rollback a staging directory
    /// still owes, and abandon the process before any of it is recorded.
    fn undo_first_steps_without_recording(store: &OmemoStore, staging: &Path, cut: usize) {
        let journal_path = staging.join(PROFILE_STAGING_JOURNAL);
        let journal = read_journal(&journal_path).unwrap().unwrap();
        let (backup, staged) = staging_views(store, staging);
        for step in journal.steps.iter().rev().take(cut) {
            undo_step(store, &backup, &staged, step).unwrap();
        }
        assert_eq!(read_journal(&journal_path).unwrap().unwrap().undone, 0);
    }

    /// Run `each` against a fresh store fixture with a staging directory
    /// prepared by `prepare`, then reopen twice and check the whole `v2` tree
    /// is byte-identical to the pre-migration snapshot.
    fn assert_recovery_restores_original(prepare: impl Fn(&OmemoStore) -> PathBuf, label: &str) {
        let (_dir, store, before) = migrated_store_fixture();
        let staging = prepare(&store);

        let first = store.initialize(0);
        let second = store.initialize(0);

        assert!(first.is_ok(), "{label}: first reopen: {first:?}");
        assert!(second.is_ok(), "{label}: second reopen: {second:?}");
        assert!(!staging.exists(), "{label}: staging retained");
        assert!(
            store_files(store.v2_dir()) == before,
            "{label}: tree changed"
        );
        assert!(!store.identity_tmp_path().exists(), "{label}: identity.tmp");
    }

    /// The same check for a completed migration, whose recovery must keep the
    /// migrated records instead of restoring the original ones. A prekey refill
    /// may rewrite the identity envelope, so the tree is compared between the
    /// two opens rather than against the interrupted state.
    fn assert_recovery_keeps_migrated(prepare: impl Fn(&OmemoStore) -> PathBuf, label: &str) {
        let (_dir, store, _) = migrated_store_fixture();
        let original = store.initialize(0).unwrap().fingerprint;
        let staging = prepare(&store);

        let first = store.initialize(0);
        assert!(first.is_ok(), "{label}: first reopen: {first:?}");
        let after_first = store_files(store.v2_dir());
        let second = store.initialize(0);
        assert!(second.is_ok(), "{label}: second reopen: {second:?}");

        assert!(!staging.exists(), "{label}: staging retained");
        let served = second.unwrap();
        assert_eq!(
            served.profile_tag_state,
            Some(ProfileTagState::Current),
            "{label}: served as an unfinished migration"
        );
        assert_eq!(served.fingerprint, original, "{label}: identity changed");
        assert!(
            !store.sessions_dir().exists(),
            "{label}: retired sessions restored"
        );
        assert!(
            store_files(store.v2_dir()) == after_first,
            "{label}: second open changed the tree"
        );
    }

    /// Both opens must refuse and keep the staging directory.
    fn assert_recovery_refuses(prepare: impl Fn(&OmemoStore) -> PathBuf, label: &str) {
        let (_dir, store, _) = migrated_store_fixture();
        let staging = prepare(&store);

        for attempt in ["first", "second"] {
            let err = store.initialize(0).unwrap_err();
            assert!(
                matches!(err, OmemoStoreError::InterruptedMigration(_)),
                "{label}: {attempt} open: {err:?}"
            );
            assert!(staging.exists(), "{label}: {attempt} open dropped staging");
        }
    }

    /// A refusal may restore the records it still can, but it must keep the
    /// staging directory and must not change the live tree any further on a
    /// later open.
    fn assert_refusal_preserves_live_records(
        prepare: impl Fn(&OmemoStore) -> PathBuf,
        label: &str,
    ) {
        let (_dir, store, _) = migrated_store_fixture();
        let staging = prepare(&store);

        let first = store.initialize(0).unwrap_err();
        assert!(
            matches!(first, OmemoStoreError::InterruptedMigration(_)),
            "{label}: first open: {first:?}"
        );
        assert!(staging.exists(), "{label}: first open dropped staging");
        let after_first = live_files(&store);

        let second = store.initialize(0).unwrap_err();
        assert!(
            matches!(second, OmemoStoreError::InterruptedMigration(_)),
            "{label}: second open: {second:?}"
        );
        assert!(staging.exists(), "{label}: second open dropped staging");
        assert!(
            live_files(&store) == after_first,
            "{label}: second open changed the tree"
        );
    }

    #[test]
    fn initialize_creates_v2_store_and_prekeys() {
        let dir = TempDir::new().unwrap();
        let store = OmemoStore::new(dir.path()).unwrap();

        let metadata = store.initialize(0).unwrap();

        assert_ne!(metadata.device_id, 0);
        assert!(metadata.prekeys_available >= MIN_PRE_KEY_COUNT);
        assert!(store.identity_path().exists());
        assert!(store.prekeys_dir().exists());
    }

    fn legacy_store(device_id: u32) -> (TempDir, OmemoStore) {
        let dir = TempDir::new().unwrap();
        let legacy = LegacyIdentityDisk {
            device_id,
            ik_priv: hex::encode([7u8; 32]),
            ik_pub: hex::encode([9u8; 32]),
        };
        fs::write(
            dir.path().join("identity_key.json"),
            serde_json::to_vec_pretty(&legacy).unwrap(),
        )
        .unwrap();

        let store = OmemoStore::new(dir.path()).unwrap();
        (dir, store)
    }

    #[test]
    fn migration_preserves_legacy_device_id() {
        let (_dir, store) = legacy_store(4242);
        let metadata = store.initialize(0).unwrap();
        assert_eq!(metadata.device_id, 4242);
        assert_eq!(
            metadata.migration_state,
            MigrationState::LegacyIdentityPreserved
        );
    }

    #[test]
    fn a_zero_legacy_id_selects_a_valid_id_once() {
        let (_dir, store) = legacy_store(0);
        let assigned = store.initialize(0).unwrap().device_id;
        assert!((1..=MAX_DEVICE_ID).contains(&assigned));
        assert_eq!(store.initialize(0).unwrap().device_id, assigned);
    }

    #[test]
    fn registration_id_is_zero_for_legacy_omemo() {
        assert_eq!(registration_id_from_device_id(0), 0);
        assert_eq!(registration_id_from_device_id(16_380), 0);
        assert_eq!(registration_id_from_device_id(42), 0);
    }

    #[test]
    fn identity_fingerprint_omits_signal_type_byte() {
        assert_eq!(identity_fingerprint(&[0x05, 0xaa, 0xbb, 0xcc]), "aabbcc");
        assert_eq!(identity_fingerprint(&[0xaa, 0xbb, 0xcc]), "bbcc");
        assert_eq!(identity_fingerprint(&[]), "");
    }

    #[test]
    fn unknown_and_malformed_profiles_leave_all_records_untouched() {
        let dir = TempDir::new().unwrap();
        let store = OmemoStore::new(dir.path()).unwrap();
        store.initialize(0).unwrap();
        store.stage_peer_records();
        let path = store.identity_path();
        let mut disk: serde_json::Value =
            serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        // Refusal must also precede the older envelope migration.
        disk["version"] = serde_json::json!(STORE_VERSION - 1);
        for invalid in [
            serde_json::json!(""),
            serde_json::json!("legacy-omemo-0.3.0 "),
            serde_json::json!("unknown-profile"),
            serde_json::json!("omemo-pq-1"),
            serde_json::json!(null),
            serde_json::json!(42),
            serde_json::json!({"name": pq::PROFILE_TAG}),
        ] {
            disk["profile_tag"] = invalid;
            fs::write(&path, serde_json::to_vec_pretty(&disk).unwrap()).unwrap();
            let before = store_files(store.v2_dir());
            assert!(store.initialize(0).is_err());
            assert!(store.build_local_bundle(0).is_err());
            assert!(store_files(store.v2_dir()) == before);
        }
    }

    #[test]
    fn rejected_profile_warning_omits_the_untrusted_value() {
        let dir = TempDir::new().unwrap();
        let store = OmemoStore::new(dir.path()).unwrap();
        store.initialize(0).unwrap();
        let marker = "synthetic-profile-marker";
        store.retag_persisted_identity(Some(marker.to_string()));
        let log = tempfile::NamedTempFile::new().unwrap();
        let subscriber = tracing_subscriber::fmt()
            .with_ansi(false)
            .with_writer(log.reopen().unwrap())
            .finish();
        let err =
            tracing::subscriber::with_default(subscriber, || store.initialize(0)).unwrap_err();
        assert!(matches!(err, OmemoStoreError::UnsupportedProfile));
        assert!(!format!("{err:?} {err}").contains(marker));
        let warning = fs::read_to_string(log.path()).unwrap();
        assert_eq!(warning.matches("WARN").count(), 1);
        assert!(warning.contains("unsupported-profile"));
        assert!(warning.contains(pq::PROFILE_TAG));
        assert!(!warning.contains(marker));
    }

    #[test]
    fn supported_profile_migration_replaces_prekeys_and_preserves_trust() {
        let dir = TempDir::new().unwrap();
        let store = OmemoStore::new(dir.path()).unwrap();
        let metadata = store.initialize(0).unwrap();
        assert_eq!(metadata.profile_tag_state, Some(ProfileTagState::Absent));

        let device_id = metadata.device_id;
        let fingerprint = metadata.fingerprint.clone();
        let signed_pre_key_id = store.open_signal_state(0).unwrap().local.signed_pre_key_id;
        let address = store.stage_peer_records();

        let retained = store.signed_pre_key_path(signed_pre_key_id);
        let stale_signed_pre_key = fs::read(&retained).unwrap();
        let inactive = store.signed_pre_key_path(signed_pre_key_id + 1);
        fs::write(&inactive, &stale_signed_pre_key).unwrap();
        let old_prekeys = store_files(&store.prekeys_dir());
        let pin = store.trusted_identity_path_for_addr(&address);
        let trusted = fs::read(&pin).unwrap();
        store.retag_persisted_identity(Some(pq::TEST_PRIOR_PROFILE.to_string()));

        let metadata = store.initialize(0).unwrap();

        assert_eq!(metadata.profile_tag_state, Some(ProfileTagState::Purged));
        assert_eq!(metadata.device_id, device_id);
        assert_eq!(metadata.fingerprint, fingerprint);
        assert!(!store.session_path_for_addr(&address).exists());
        assert!(!store.cache_dir().exists());
        assert_eq!(fs::read(pin).unwrap(), trusted);
        assert!(fs::read(retained).unwrap() != stale_signed_pre_key);
        assert!(!inactive.exists());
        assert_eq!(metadata.prekeys_available, TARGET_PRE_KEY_COUNT as usize);
        assert!(old_prekeys.keys().all(|path| !path.exists()));
    }

    #[test]
    fn failed_profile_rewrite_restores_the_original_store_and_allows_retry() {
        let dir = TempDir::new().unwrap();
        let store = OmemoStore::new(dir.path()).unwrap();
        store.initialize(0).unwrap();
        let address = store.stage_peer_records();
        store.retag_persisted_identity(Some(pq::TEST_PRIOR_PROFILE.to_string()));
        let blocker = store.identity_path().with_extension("tmp");
        fs::create_dir(&blocker).unwrap();
        let before = store_files(store.v2_dir());

        assert!(matches!(store.initialize(0), Err(OmemoStoreError::Io(_))));
        assert!(store_files(store.v2_dir()) == before);
        fs::remove_dir(blocker).unwrap();
        let (bundle, retry) = store.build_local_bundle(0).unwrap();
        assert_eq!(retry.profile_tag_state, Some(ProfileTagState::Purged));
        assert_eq!(retry.prekeys_available, TARGET_PRE_KEY_COUNT as usize);
        assert_eq!(bundle.prekeys.unwrap().keys.len(), retry.prekeys_available);
        assert_eq!(
            fs::read(store.trusted_identity_path_for_addr(&address)).unwrap(),
            [9u8; 33]
        );
    }

    /// Apply the first `applied` steps of a real migration plan against a
    /// synthetic staging tree, then abandon it as a killed process would.
    pub(super) fn interrupt_migration(store: &OmemoStore, applied: usize) -> PathBuf {
        interrupt_migration_up_to(store, 0, applied)
    }

    /// Apply steps `start..end` of a real migration plan against a synthetic
    /// staging tree, then abandon it as a killed process would.
    ///
    /// Publication and moves are separate so a test can stop between the two.
    /// A staging tree with no journalled step is left without a journal, which
    /// is what a process killed before its first publication leaves behind.
    fn interrupt_migration_up_to(store: &OmemoStore, start: usize, end: usize) -> PathBuf {
        let staging = store.v2_dir().join(".profile-interrupted");
        let next = staging.join(PROFILE_STAGING_NEXT);
        fs::create_dir_all(next.join("prekeys")).unwrap();
        fs::create_dir_all(next.join("signed_prekeys")).unwrap();
        fs::write(next.join("identity.json"), b"replacement-identity").unwrap();
        fs::write(next.join("prekeys/1.bin"), b"replacement-prekey").unwrap();

        let (backup, staged) = staging_views(store, &staging);
        let journal_path = staging.join(PROFILE_STAGING_JOURNAL);
        let mut journal = MigrationJournal::new();
        let plan: Vec<JournalStep> = store.migration_plan().unwrap();
        let end = end.min(plan.len());
        for step in plan.into_iter().take(end).skip(start) {
            let (from, to) = step_paths(store, &backup, &staged, &step);
            journalled_move(&journal_path, &mut journal, step, &from, &to).unwrap();
        }
        staging
    }

    /// A process killed after the live directories were retired must not lose
    /// them: the next open undoes the journalled steps before reading state.
    #[test]
    fn an_interrupted_migration_is_undone_and_the_original_store_survives() {
        let dir = TempDir::new().unwrap();
        let store = OmemoStore::new(dir.path()).unwrap();
        store.initialize(0).unwrap();
        store.stage_peer_records();
        let before = store_files(store.v2_dir());

        let staging = interrupt_migration(&store, 4);
        assert!(staging.exists());
        assert!(!store.sessions_dir().exists());

        let metadata = store.initialize(0).unwrap();

        assert_eq!(metadata.profile_tag_state, Some(ProfileTagState::Current));
        assert!(!staging.exists());
        assert!(store_files(store.v2_dir()) == before);
    }

    /// A process killed after the identity commit leaves a store that looks
    /// complete but carries the replacement identity; undoing restores the
    /// original one, including its profile tag and every retired record.
    #[test]
    fn an_interrupted_migration_after_the_commit_restores_the_original_identity() {
        let dir = TempDir::new().unwrap();
        let store = OmemoStore::new(dir.path()).unwrap();
        store.initialize(0).unwrap();
        store.stage_peer_records();
        let before = store_files(store.v2_dir());

        let staging = interrupt_migration(&store, usize::MAX);
        assert_eq!(
            fs::read(store.identity_path()).unwrap(),
            b"replacement-identity"
        );

        let metadata = store.initialize(0).unwrap();

        assert_eq!(metadata.profile_tag_state, Some(ProfileTagState::Current));
        assert!(!staging.exists());
        assert!(store_files(store.v2_dir()) == before);
    }

    /// An unreadable journal means the applied steps are unknown, so the
    /// staging tree is retained and the open fails rather than guessing.
    #[test]
    fn an_unreadable_migration_journal_retains_staging_and_refuses_the_open() {
        let dir = TempDir::new().unwrap();
        let store = OmemoStore::new(dir.path()).unwrap();
        store.initialize(0).unwrap();
        let staging = store.v2_dir().join(".profile-interrupted");
        fs::create_dir_all(&staging).unwrap();
        fs::write(staging.join(PROFILE_STAGING_JOURNAL), b"not-json").unwrap();

        let err = store.initialize(0).unwrap_err();

        assert!(matches!(err, OmemoStoreError::JournalUnreadable));
        assert!(staging.exists());
    }

    /// A staging tree written before journals existed may hold retired live
    /// material, so it is never discarded on the strength of a missing journal.
    #[test]
    fn a_journalless_staging_directory_holding_retired_material_is_retained() {
        let dir = TempDir::new().unwrap();
        let store = OmemoStore::new(dir.path()).unwrap();
        store.initialize(0).unwrap();
        let staging = store.v2_dir().join(".profile-interrupted");
        fs::create_dir_all(staging.join("sessions")).unwrap();

        let err = store.initialize(0).unwrap_err();

        assert!(matches!(err, OmemoStoreError::InterruptedMigration(_)));
        assert!(staging.exists());
    }

    /// A staging tree with neither a journal nor retired material is a
    /// leftover from a run that died before its first step, and is discarded.
    #[test]
    fn a_staging_directory_without_journal_or_records_is_discarded() {
        let dir = TempDir::new().unwrap();
        let store = OmemoStore::new(dir.path()).unwrap();
        store.initialize(0).unwrap();
        let before = store_files(store.v2_dir());
        let staging = store.v2_dir().join(".profile-interrupted");
        fs::create_dir_all(staging.join(PROFILE_STAGING_NEXT)).unwrap();

        let metadata = store.initialize(0).unwrap();

        assert_eq!(metadata.profile_tag_state, Some(ProfileTagState::Current));
        assert!(!staging.exists());
        assert!(store_files(store.v2_dir()) == before);
    }

    /// BJP-1: an interruption while the journal is being replaced must leave a
    /// complete journal behind, so two successive opens still recover.
    ///
    /// The update is staged beside the journal, so the previous journal is
    /// intact whether the stop lands before or after the snapshot is published.
    #[test]
    fn an_interrupted_journal_publication_keeps_a_complete_journal() {
        for update in [1usize, 2, 5, 9] {
            let dir = TempDir::new().unwrap();
            let store = OmemoStore::new(dir.path()).unwrap();
            store.initialize(0).unwrap();
            store.stage_peer_records();
            let before = store_files(store.v2_dir());

            let staging = interrupt_migration(&store, update);
            let journal_path = staging.join(PROFILE_STAGING_JOURNAL);
            let published = read_journal(&journal_path).unwrap().unwrap();
            // Reproduce the writer's own window: the next snapshot is staged
            // and the process dies before it replaces the journal.
            let mut journal = published.clone();
            journal.steps.push(JournalStep::StageIdentity);
            let snapshot = stage_journal(&journal_path, &journal).unwrap();
            assert!(snapshot.exists());
            // The published journal is untouched until the snapshot replaces
            // it, so it still parses to the state the last open left behind.
            let still_published = read_journal(&journal_path).unwrap().unwrap();
            assert_eq!(still_published.steps, published.steps);
            assert!(!still_published.completed);

            let first = store.initialize(0);
            let second = store.initialize(0);

            assert!(first.is_ok(), "update {update} first open: {first:?}");
            assert!(second.is_ok(), "update {update} second open: {second:?}");
            assert!(!staging.exists());
            assert!(store_files(store.v2_dir()) == before);
        }
    }

    /// Every interruption control: a stop after each journal sync and after
    /// each corresponding move must recover the original records byte for byte
    /// across two reopens, and the test transition must then still succeed.
    #[test]
    fn every_interrupted_migration_step_recovers_and_permits_a_retry() {
        let dir = TempDir::new().unwrap();
        let store = OmemoStore::new(dir.path()).unwrap();
        store.initialize(0).unwrap();
        store.stage_peer_records();
        let before = store_files(store.v2_dir());
        let steps = store.migration_plan().unwrap().len();

        for applied in 0..=steps {
            let staging = interrupt_migration(&store, applied);
            let first = store.initialize(0);
            let second = store.initialize(0);

            assert!(first.is_ok(), "after {applied} steps, first: {first:?}");
            assert!(second.is_ok(), "after {applied} steps, second: {second:?}");
            assert!(!staging.exists());
            assert!(store_files(store.v2_dir()) == before);
        }

        // The recovered store must still accept the test-only transition.
        store.retag_persisted_identity(Some(pq::TEST_PRIOR_PROFILE.to_string()));
        let retried = store.initialize(0).unwrap();
        assert_eq!(retried.profile_tag_state, Some(ProfileTagState::Purged));
        assert_eq!(retried.prekeys_available, TARGET_PRE_KEY_COUNT as usize);
    }

    /// BJP-2: a rollback interrupted after it restored the original identity
    /// must resume rather than move that identity out of the live store again.
    ///
    /// A first open reverses the last two steps, which put the original
    /// identity back and retire the replacement, and is killed before it
    /// records that progress. Both later opens must complete.
    #[test]
    fn an_interrupted_rollback_resumes_instead_of_replaying_restored_records() {
        let dir = TempDir::new().unwrap();
        let store = OmemoStore::new(dir.path()).unwrap();
        store.initialize(0).unwrap();
        store.stage_peer_records();
        let before = store_files(store.v2_dir());

        let staging = interrupt_migration(&store, usize::MAX);
        let journal = read_journal(&staging.join(PROFILE_STAGING_JOURNAL))
            .unwrap()
            .unwrap();
        let backup = OmemoStore {
            root: store.root.clone(),
            v2_dir: staging.clone(),
        };
        let staged = OmemoStore {
            root: store.root.clone(),
            v2_dir: staging.join(PROFILE_STAGING_NEXT),
        };
        for step in journal.steps.iter().rev().take(2) {
            undo_step(&store, &backup, &staged, step).unwrap();
        }
        assert_eq!(
            fs::read(store.identity_path()).unwrap(),
            before[&store.identity_path()]
        );

        let first = store.initialize(0);
        let second = store.initialize(0);

        assert!(first.is_ok(), "first reopen: {first:?}");
        assert!(second.is_ok(), "second reopen: {second:?}");
        assert!(!staging.exists());
        assert!(store_files(store.v2_dir()) == before);
    }

    /// BJS-1: an inline reversal interrupted part-way must resume from the
    /// progress it recorded, not replay every journalled forward step.
    ///
    /// Step 9 is journalled and then fails, so the journal describes a move
    /// that never happened. Each cut reverses the first `cut` steps of the
    /// inline undo and abandons the process before it records that progress.
    /// Both later opens must complete, restore the original tree byte for
    /// byte — no restored identity moved back to `identity.tmp` — and leave a
    /// store that still accepts the test-only transition.
    #[test]
    fn an_interrupted_inline_undo_resumes_from_its_recorded_progress() {
        // The ninth rename fails after its journal entry reached disk, so the
        // journal describes a move the live tree never received.
        for cut in 2..=8usize {
            assert_recovery_restores_original(
                |store| {
                    let staging = interrupt_forward_run(store, 9, "published");
                    let journal = read_journal(&staging.join(PROFILE_STAGING_JOURNAL))
                        .unwrap()
                        .unwrap();
                    assert_eq!(journal.steps.len(), 9, "cut {cut}");
                    // The killed process reversed `cut` steps and recorded none.
                    undo_first_steps_without_recording(store, &staging, cut);
                    staging
                },
                &format!("inline undo cut {cut}"),
            );
        }

        // The recovered store must still accept the test-only transition.
        let (_dir, store, _) = migrated_store_fixture();
        let staging = interrupt_forward_run(&store, 9, "published");
        undo_first_steps_without_recording(&store, &staging, 8);
        assert!(store.initialize(0).is_ok());
        store.retag_persisted_identity(Some(pq::TEST_PRIOR_PROFILE.to_string()));
        let retried = store.initialize(0).unwrap();
        assert_eq!(retried.profile_tag_state, Some(ProfileTagState::Purged));
        assert_eq!(retried.prekeys_available, TARGET_PRE_KEY_COUNT as usize);
    }

    /// The full interruption matrix from the !3506 review: 36 stops across the
    /// forward run, including the journal-replacement window at updates 2, 5
    /// and 9, and 27 stops across recovery. Every case must restore the
    /// original tree byte for byte and permit a retry.
    #[test]
    fn every_forward_and_recovery_interruption_recovers_and_permits_a_retry() {
        // 36 forward cases: a stop at each of the nine journalled steps, in
        // each of the four windows that step passes through.
        for step in 1..=9usize {
            for window in ["before-entry", "snapshot-staged", "published", "applied"] {
                assert_recovery_restores_original(
                    |store| interrupt_forward_run(store, step, window),
                    &format!("forward step {step} {window}"),
                );
            }
        }

        // 27 recovery cases: nine reversals, each stopped at one of three
        // points — before its progress is written, while it is staged, and
        // after it has replaced the journal.
        for applied in 1..=9usize {
            for cut in 1..=3usize {
                assert_recovery_restores_original(
                    |store| {
                        let staging = interrupt_migration(store, applied);
                        interrupt_recovery(store, &staging, cut);
                        staging
                    },
                    &format!("recovery step {applied} cut {cut}"),
                );
            }
        }

        let (_dir, store, _) = migrated_store_fixture();
        store.retag_persisted_identity(Some(pq::TEST_PRIOR_PROFILE.to_string()));
        let retried = store.initialize(0).unwrap();
        assert_eq!(retried.profile_tag_state, Some(ProfileTagState::Purged));
        assert_eq!(retried.prekeys_available, TARGET_PRE_KEY_COUNT as usize);
    }

    /// The five missing-backup refusals: a retired record that has disappeared
    /// is never reported as a successful recovery.
    #[test]
    fn a_missing_retired_record_is_refused_across_every_interruption_point() {
        for applied in [2usize, 3, 5, 7, 9] {
            assert_refusal_preserves_live_records(
                |store| {
                    let staging = interrupt_migration(store, applied);
                    // Nothing can restore the live sessions directory now.
                    remove_path(&staging.join("sessions"));
                    staging
                },
                &format!("missing backup after {applied} steps"),
            );
        }
    }

    /// BJS-1: a rollback that cannot put a retired record back retains its
    /// staging directory instead of reporting a partial reversal as success.
    ///
    /// `migrate_profile` routes its inline undo through this same loop, so a
    /// reversal failure there keeps the staging tree for a later open.
    #[test]
    fn a_rollback_that_cannot_restore_a_record_retains_staging() {
        let (_dir, store, _) = migrated_store_fixture();

        let staging = interrupt_migration(&store, 4);
        let journal_path = staging.join(PROFILE_STAGING_JOURNAL);
        let mut journal = read_journal(&journal_path).unwrap().unwrap();
        // A non-empty directory squatting on the live sessions path makes the
        // last reversal fail without destroying the retired backup.
        fs::create_dir_all(store.sessions_dir()).unwrap();
        fs::write(store.sessions_dir().join("squatter"), b"x").unwrap();

        let err = store
            .rollback_journal(&staging, &journal_path, &mut journal)
            .unwrap_err();
        assert!(matches!(err, OmemoStoreError::InterruptedMigration(_)));
        assert!(staging.exists());
        assert!(staging.join("sessions").exists(), "retired backup lost");

        // Once the obstruction is gone the same rollback completes, across
        // two fresh opens.
        fs::remove_dir_all(store.sessions_dir()).unwrap();
        let first = store.initialize(0);
        let second = store.initialize(0);
        assert!(first.is_ok(), "first reopen: {first:?}");
        assert!(second.is_ok(), "second reopen: {second:?}");
        assert!(!staging.exists());
    }

    /// A rollback that skips a step instead of reversing it is refused, and a
    /// later open re-derives the whole journal rather than trusting the count
    /// that described the unfinished reversal.
    #[test]
    fn an_unverifiable_rollback_forgets_its_progress_and_is_refused() {
        let (_dir, store, before) = migrated_store_fixture();

        let staging = interrupt_migration(&store, usize::MAX);
        let journal_path = staging.join(PROFILE_STAGING_JOURNAL);
        let mut journal = read_journal(&journal_path).unwrap().unwrap();
        // The forward run committed, so the staged replacement is live and its
        // staging copy is gone. Recording every step as undone claims a
        // rollback that never put it back.
        assert!(
            !staging
                .join(PROFILE_STAGING_NEXT)
                .join(IDENTITY_FILE)
                .exists()
        );
        journal.undone = journal.steps.len();
        write_journal(&journal_path, &journal).unwrap();

        let err = store
            .rollback_journal(&staging, &journal_path, &mut journal)
            .unwrap_err();
        assert!(matches!(err, OmemoStoreError::InterruptedMigration(_)));
        assert!(staging.exists());
        assert_eq!(read_journal(&journal_path).unwrap().unwrap().undone, 0);

        // The next open re-derives every step from the journal and restores
        // the original tree.
        let first = store.initialize(0);
        let second = store.initialize(0);
        assert!(first.is_ok(), "first reopen: {first:?}");
        assert!(second.is_ok(), "second reopen: {second:?}");
        assert!(!staging.exists());
        assert!(store_files(store.v2_dir()) == before);
    }

    /// BJS-2: cleanup must remove the retired records before the completion
    /// record, so an interruption leaves a staging directory a later open can
    /// still read as "finished, complete the cleanup".
    #[test]
    fn an_interrupted_cleanup_keeps_the_migrated_tree_and_never_loses_the_marker() {
        // Interrupted while the retired sessions backup still remained.
        assert_recovery_keeps_migrated(
            |store| {
                let staging = completed_interrupted_migration_with_servable_replacement(store);
                assert!(staging.join("sessions").exists());
                staging
            },
            "cleanup stopped with sessions retained",
        );

        // Interrupted after the last retired record was removed, so only the
        // completion record is left.
        assert_recovery_keeps_migrated(
            |store| {
                let staging = completed_interrupted_migration_with_servable_replacement(store);
                let journal = read_journal(&staging.join(PROFILE_STAGING_JOURNAL))
                    .unwrap()
                    .unwrap();
                for (retired, _) in store.retired_pairs(&staging, &journal) {
                    remove_path(&retired);
                }
                staging
            },
            "cleanup stopped after the last retired record",
        );
    }

    /// BJS-2: a completed migration whose journal is gone while retired
    /// material survives is genuinely ambiguous, so both opens still refuse
    /// and retain the staging directory.
    #[test]
    fn a_completed_cleanup_that_lost_its_journal_first_is_still_refused() {
        assert_recovery_refuses(
            |store| {
                let staging = completed_interrupted_migration_with_servable_replacement(store);
                // The order this change forbids: the marker goes first.
                fs::remove_file(staging.join(PROFILE_STAGING_JOURNAL)).unwrap();
                assert!(staging.join("sessions").exists());
                staging
            },
            "completed cleanup that lost its journal first",
        );
    }

    /// A completed migration whose cleanup was interrupted is cleanup, not a
    /// rollback: recovery discards the retired copies and keeps the migrated
    /// records, and a second recovery is a no-op.
    #[test]
    fn an_interrupted_cleanup_of_a_completed_migration_is_not_rolled_back() {
        let dir = TempDir::new().unwrap();
        let store = OmemoStore::new(dir.path()).unwrap();
        store.initialize(0).unwrap();
        store.stage_peer_records();

        let staging = interrupt_migration(&store, usize::MAX);
        let journal_path = staging.join(PROFILE_STAGING_JOURNAL);
        let mut journal = read_journal(&journal_path).unwrap().unwrap();
        journal.completed = true;
        write_journal(&journal_path, &journal).unwrap();

        store.recover_interrupted_migration().unwrap();
        store.recover_interrupted_migration().unwrap();

        assert!(!staging.exists());
        assert_eq!(
            fs::read(store.identity_path()).unwrap(),
            b"replacement-identity"
        );
        assert!(!store.sessions_dir().exists());
    }

    /// A rollback whose retired material has partly disappeared must never be
    /// reported as a successful recovery: the staging tree is retained and the
    /// open fails, so the missing record is not silently accepted.
    #[test]
    fn a_rollback_with_a_missing_retired_record_is_retained_and_refused() {
        let dir = TempDir::new().unwrap();
        let store = OmemoStore::new(dir.path()).unwrap();
        store.initialize(0).unwrap();
        store.stage_peer_records();

        let staging = interrupt_migration(&store, 4);
        // The backup of the retired sessions directory is gone, so nothing can
        // restore the live one.
        fs::remove_dir_all(staging.join("sessions")).unwrap();

        let err = store.initialize(0).unwrap_err();

        assert!(matches!(err, OmemoStoreError::InterruptedMigration(_)));
        assert!(staging.exists());
        assert!(!store.sessions_dir().exists());
    }

    /// The new tag prevents a second migration on the next open.
    #[test]
    fn a_purged_store_is_idempotent_on_the_next_load() {
        let dir = TempDir::new().unwrap();
        let store = OmemoStore::new(dir.path()).unwrap();
        store.initialize(0).unwrap();

        store.retag_persisted_identity(Some(pq::TEST_PRIOR_PROFILE.to_string()));
        assert_eq!(
            store.initialize(0).unwrap().profile_tag_state,
            Some(ProfileTagState::Purged)
        );

        store.stage_peer_records();
        let before = store_files(store.v2_dir());
        let second = store.initialize(0).unwrap();
        assert_eq!(second.profile_tag_state, Some(ProfileTagState::Current));
        assert!(store_files(store.v2_dir()) == before);
    }

    /// An untagged store predates the tag and has only ever held this path's
    /// own profile, so nothing may be purged and sessions must survive.
    #[test]
    fn an_untagged_store_is_served_without_purging() {
        let dir = TempDir::new().unwrap();
        let store = OmemoStore::new(dir.path()).unwrap();
        let metadata = store.initialize(0).unwrap();
        let fingerprint = metadata.fingerprint.clone();

        store.stage_peer_records();
        let tagged = store_files(store.v2_dir());
        store.retag_persisted_identity(None);
        let reopened = store.initialize(0).unwrap();

        assert_eq!(reopened.profile_tag_state, Some(ProfileTagState::Absent));
        assert_eq!(reopened.fingerprint, fingerprint);
        assert_eq!(reopened.device_id, metadata.device_id);
        assert!(store_files(store.v2_dir()) == tagged);
    }

    /// G5 point 1: a migration must leave the legacy store intact, and that
    /// includes an exported copy of it. A backup taken before an upgrade is
    /// restored after one and serves the original identity and pins.
    #[test]
    fn an_exported_store_restored_after_an_upgrade_serves_the_original_state() {
        let (dir, store, _) = migrated_store_fixture();
        let original = store.initialize(0).unwrap();
        let address = store.stage_peer_records();
        let pin = store.trusted_identity_path_for_addr(&address);
        let trusted = fs::read(&pin).unwrap();
        let exported: Vec<ExportedRecord> = export_records(store.v2_dir())
            .into_iter()
            .map(|(path, bytes)| ExportedRecord { path, bytes })
            .collect();

        store.retag_persisted_identity(Some(pq::TEST_PRIOR_PROFILE.to_string()));
        let upgraded = store.initialize(0).unwrap();
        assert_eq!(upgraded.profile_tag_state, Some(ProfileTagState::Purged));
        assert!(!store.session_path_for_addr(&address).exists());

        let backup_dir = dir.path().join("backup");
        // Export paths are relative to the `v2` directory under the store root.
        import_records(&backup_dir.join("v2"), &exported).unwrap();
        let restored = OmemoStore::new(&backup_dir).unwrap();
        let metadata = restored.initialize(0).unwrap();

        assert_eq!(metadata.fingerprint, original.fingerprint);
        assert_eq!(metadata.device_id, original.device_id);
        assert_eq!(metadata.profile_tag_state, Some(ProfileTagState::Current));
        assert_eq!(
            fs::read(restored.trusted_identity_path_for_addr(&address)).unwrap(),
            trusted
        );
        assert!(restored.session_path_for_addr(&address).exists());
    }

    /// Import must never merge into or overwrite a store that is already
    /// there: a backup restored over a live account would silently replace
    /// the newer state the operator meant to keep.
    #[test]
    fn an_import_over_an_existing_store_is_refused_and_changes_nothing() {
        let (_dir, store, _) = migrated_store_fixture();
        let exported: Vec<ExportedRecord> = export_records(store.v2_dir())
            .into_iter()
            .map(|(path, bytes)| ExportedRecord { path, bytes })
            .collect();
        let before = store_files(store.v2_dir());

        let refused = import_records(store.v2_dir(), &exported);

        assert!(matches!(
            refused,
            Err(OmemoStoreError::ImportDestinationExists(_))
        ));
        assert!(store_files(store.v2_dir()) == before);
    }

    /// G5 point 4: the retired material must not come back with the upgrade.
    /// A completed transition whose staging directory is still present is
    /// cleaned up by the next open, and the reopened store serves neither the
    /// retired sessions nor any prekey from the retired pool.
    #[test]
    fn a_completed_upgrade_never_serves_retired_key_material_after_a_reopen() {
        let (_dir, store, _) = migrated_store_fixture();
        let original = store.initialize(0).unwrap().fingerprint;
        let address = store.stage_peer_records();
        let retired_pool: BTreeSet<_> = store_files(&store.prekeys_dir()).into_values().collect();
        assert_eq!(retired_pool.len(), TARGET_PRE_KEY_COUNT as usize);
        let staging = completed_interrupted_migration_with_servable_replacement(&store);
        assert!(
            staging.join("prekeys").exists(),
            "the fixture must have retired the pool"
        );

        let first = store.initialize(0).unwrap();
        let (bundle, second) = store.build_local_bundle(0).unwrap();

        assert!(!staging.exists(), "staging retained after both opens");
        assert!(!store.session_path_for_addr(&address).exists());
        assert_eq!(second.fingerprint, original);
        assert_eq!(second.device_id, first.device_id);
        assert_eq!(second.profile_tag_state, Some(ProfileTagState::Current));
        assert_eq!(
            bundle.prekeys.unwrap().keys.len(),
            TARGET_PRE_KEY_COUNT as usize
        );
        let served_pool = store_files(&store.prekeys_dir());
        assert!(
            served_pool
                .values()
                .all(|record| !retired_pool.contains(record)),
            "the reopened pool contains a retired prekey"
        );
    }

    /// Reproduce the fresh-store writer from 8ff1a0551, which passed the
    /// requested ID directly to initialisation without a range check.
    fn prior_release_store(device_id: u32) -> (TempDir, OmemoStore) {
        let dir = TempDir::new().unwrap();
        let store = OmemoStore::new(dir.path()).unwrap();
        let context = Context::new(DefaultCrypto).unwrap();
        let (local, _) = store.load_or_init_local_state(&context, device_id).unwrap();
        assert_eq!(local.device_id, device_id);
        store.ensure_prekeys(&context, &local).unwrap();
        store.stage_peer_records();
        (dir, store)
    }

    #[test]
    fn an_upgrade_refuses_an_invalid_v2_id_without_renumbering_or_rewriting() {
        let (_dir, store) = prior_release_store(0x8000_0001);
        let before = store_files(store.v2_dir());
        let staging = store.v2_dir().join(".profile-interrupted");
        fs::create_dir(&staging).unwrap();

        for requested in [0, 42] {
            assert!(matches!(
                store.initialize(requested),
                Err(OmemoStoreError::InvalidDeviceId(0x8000_0001))
            ));
            assert!(!staging.exists());
            assert!(matches!(
                store.build_local_bundle(requested),
                Err(OmemoStoreError::InvalidDeviceId(0x8000_0001))
            ));
            assert!(store_files(store.v2_dir()) == before);
        }
    }

    #[test]
    fn an_upgrade_keeps_a_valid_v2_id_even_with_a_different_request() {
        for stored in [42, MAX_DEVICE_ID] {
            let (_dir, store) = prior_release_store(stored);
            let before = store_files(store.v2_dir());
            for requested in [0, 7] {
                let (_, metadata) = store.build_local_bundle(requested).unwrap();
                assert_eq!(metadata.device_id, stored);
                assert!(store_files(store.v2_dir()) == before);
            }
        }
    }

    #[test]
    fn an_invalid_v2_id_prevents_profile_migration() {
        let (_dir, store, _) = migrated_store_fixture();
        let path = store.identity_path();
        let mut disk: IdentityDisk = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        disk.profile_tag = Some(pq::TEST_PRIOR_PROFILE.to_string());
        for invalid in [0, MAX_DEVICE_ID + 1, u32::MAX] {
            disk.device_id = invalid;
            fs::write(&path, serde_json::to_vec_pretty(&disk).unwrap()).unwrap();
            let before = store_files(store.v2_dir());
            assert!(matches!(
                store.initialize(0),
                Err(OmemoStoreError::InvalidDeviceId(id)) if id == invalid
            ));
            assert!(store_files(store.v2_dir()) == before);
        }
    }

    #[test]
    fn an_out_of_range_requested_device_id_is_refused_before_recovery() {
        let dir = TempDir::new().unwrap();
        let store = OmemoStore::new(dir.path()).unwrap();
        let staging = store.v2_dir().join(".profile-interrupted");
        fs::create_dir(&staging).unwrap();

        for requested in [0x8000_0000u32, u32::MAX] {
            let refused = store.initialize(requested);
            assert!(
                matches!(refused, Err(OmemoStoreError::InvalidDeviceId(_))),
                "device id {requested} was accepted"
            );
            assert!(!store.identity_path().exists());
            assert!(staging.is_dir());
        }

        let accepted = store.initialize(0x7fff_ffff).unwrap();
        assert_eq!(accepted.device_id, 0x7fff_ffff);
        assert!(!staging.exists());
    }

    #[test]
    fn an_out_of_range_legacy_device_id_is_refused_after_recovery() {
        let (dir, store) = legacy_store(0x8000_0001);
        let before = store_files(dir.path());
        let staging = store.v2_dir().join(".profile-interrupted");
        fs::create_dir(&staging).unwrap();

        let refused = store.initialize(0);

        assert!(matches!(
            refused,
            Err(OmemoStoreError::InvalidDeviceId(0x8000_0001))
        ));
        assert!(!staging.exists());
        assert!(!store.identity_path().exists());
        assert!(store_files(dir.path()) == before);
    }

    /// The six prior-release device IDs and the three requests, as the
    /// 2026-12-26 upgrade matrix at !3528 recorded them.
    ///
    /// Three stored IDs are outside the 31-bit range an earlier writer could
    /// persist; three are inside it, including the largest legal value. Each
    /// store is reopened with automatic selection, a valid override and an
    /// unrelated valid override, so the matrix is 6 x 3 = 18 results.
    const MATRIX_STORED_IDS: [u32; 6] = [
        1,
        42,
        MAX_DEVICE_ID,
        0x8000_0000,
        0x8000_0001,
        u32::MAX,
    ];
    const MATRIX_REQUESTS: [u32; 3] = [0, 42, 7];

    /// One matrix cell: what an open with `requested` did to a store whose
    /// persisted ID is `stored`.
    ///
    /// `Ok(served)` means the store opened and served `served`; `Err(id)`
    /// means the open was refused, naming the offending persisted ID. The
    /// second value is whether the store's files survived the open unchanged.
    fn upgrade_matrix_cell(stored: u32, requested: u32) -> (Result<u32, u32>, bool) {
        let (_dir, store) = prior_release_store(stored);
        let before = store_files(store.v2_dir());

        let outcome = match (
            store.initialize(requested),
            store.build_local_bundle(requested),
        ) {
            (Err(OmemoStoreError::InvalidDeviceId(id)), Err(OmemoStoreError::InvalidDeviceId(_))) => {
                Err(id)
            }
            (Ok(metadata), Ok((_, bundle_metadata))) => {
                // Both entry points must agree on the served ID.
                assert_eq!(
                    metadata.device_id, bundle_metadata.device_id,
                    "stored {stored} requested {requested}: manager and bundle disagree"
                );
                Ok(metadata.device_id)
            }
            (manager, bundle) => panic!(
                "stored {stored} requested {requested}: inconsistent outcome \
                 (manager {manager:?}, bundle {bundle:?})"
            ),
        };

        (outcome, store_files(store.v2_dir()) == before)
    }

    /// Task 5 of #1240: rerun the six prior-release stores with requested IDs
    /// `0`, `42` and `7` at the current revision.
    ///
    /// Three properties are checked for all 18 combinations: an in-range
    /// persisted ID is preserved whatever is requested, an out-of-range one is
    /// refused without renumbering, and every store's files are unchanged
    /// either way.
    #[test]
    fn the_prior_release_upgrade_matrix_preserves_valid_ids_and_refuses_invalid_ones() {
        let mut cells = 0usize;
        for stored in MATRIX_STORED_IDS {
            let valid = (1..=MAX_DEVICE_ID).contains(&stored);
            for requested in MATRIX_REQUESTS {
                let (outcome, unchanged) = upgrade_matrix_cell(stored, requested);
                cells += 1;

                if valid {
                    assert_eq!(
                        outcome,
                        Ok(stored),
                        "stored {stored} requested {requested}: a valid persisted ID \
                         must be preserved"
                    );
                } else {
                    assert_eq!(
                        outcome,
                        Err(stored),
                        "stored {stored} requested {requested}: an out-of-range \
                         persisted ID must be refused, naming that ID"
                    );
                }

                assert!(
                    unchanged,
                    "stored {stored} requested {requested}: the open changed the store"
                );
            }
        }
        assert_eq!(cells, 18, "the matrix must cover all 18 combinations");
    }
}

/// One-based source lines enclosed by the test harness. Both markers must
/// compile inside the module, so braces in fixture strings cannot extend it.
#[cfg(test)]
pub(super) const STACK_SELECTION_BODY: std::ops::Range<usize> =
    (stack_selection::BEGIN + 1)..stack_selection::END;

/// Test-only harness for G5's per-conversation stack selection.
///
/// Gate G5 of `docs/plans/OMEMO_PQ_EXTENSION_PLAN.md` states three rules this
/// module makes checkable while LunarWing has no second session stack:
///
/// 1. Which stack serves a conversation is a **stored property of that
///    conversation**, never inferred from a session that happens to exist.
/// 2. The two stacks keep **separate everything** — roots, identities, device
///    lists, PEP nodes, prekeys, session records and trust data — and neither
///    may look up or consume the other's records.
/// 3. Every new persistence step is **restart-safe**: an interruption leaves
///    the previous committed record, a retry succeeds, and a refused write
///    changes nothing.
///
/// Nothing here ships. The whole module is behind `#[cfg(test)]`, so a
/// production build cannot name [`ConversationStack`] or reach a selection
/// record at all; `pq.rs` keeps the same boundary under a source scan.
///
/// The second stack is modelled by [`SecondStackTestDouble`], which is
/// explicitly **not** a post-quantum stack: it reuses the classical record
/// format at a distinct root so isolation can be proven, and it cannot
/// discharge G2 or G7.
#[cfg(test)]
mod stack_selection {
    pub(super) const BEGIN: usize = line!() as usize;

    use std::collections::BTreeSet;

    use tempfile::TempDir;

    use super::tests::{interrupt_migration, store_files};
    use super::*;
    use pq::ConversationStack;

    /// The legacy root holds account choices outside `v2`, beyond the
    /// directories retired by a profile migration.
    const SELECTION_FILE: &str = "conversation-stacks.json";
    const SELECTION_VERSION: u32 = 1;
    const LEGACY_ROOT: &str = "legacy";
    const SECOND_ROOT: &str = "second";

    const CONVERSATION_A: &str = "carol@example.com";
    const CONVERSATION_B: &str = "dave@example.com";

    /// The legacy stack's PEP nodes, as `xmpp/mod.rs` requests them.
    const LEGACY_DEVICES_NODE: &str = "eu.siacs.conversations.axolotl.devicelist";
    const LEGACY_BUNDLES_NODE: &str = "eu.siacs.conversations.axolotl.bundles";

    /// The second stack's PEP nodes, as proto-XEP 0.0.16 §4.2 states them.
    ///
    /// Names only. Production publishes nothing under either node: the
    /// advertising half of discovery stays classical.
    const SECOND_DEVICES_NODE: &str = "urn:monocles:omemo-pq:1:devices";
    const SECOND_BUNDLES_NODE: &str = "urn:monocles:omemo-pq:1:bundles";

    /// Why a selection could not be read, written or served.
    ///
    /// No variant carries a persisted label or conversation key: a rejected
    /// value is reported as a fixed reason, the same rule the profile-tag
    /// refusal follows.
    #[derive(Debug, thiserror::Error)]
    pub(super) enum StackSelectionError {
        #[error("I/O error: {0}")]
        Io(#[from] io::Error),
        #[error("malformed OMEMO stack selection record")]
        Malformed,
        #[error("unsupported OMEMO stack selection record version")]
        UnsupportedVersion,
        #[error("unsupported OMEMO stack selection label")]
        UnsupportedLabel,
        #[error("invalid OMEMO conversation key")]
        InvalidConversation,
        #[error("repeated OMEMO conversation key in the selection record")]
        DuplicateConversation,
        #[error("selected OMEMO stack store is unavailable")]
        StoreUnavailable(ConversationStack),
    }

    /// The persisted record: conversation key -> stack label.
    #[derive(Debug, Clone, Serialize, Deserialize)]
    #[serde(deny_unknown_fields)]
    struct SelectionDisk {
        version: u32,
        selections: BTreeMap<String, String>,
    }

    /// The `selections` map as written, repeated keys included.
    ///
    /// A derived map silently keeps the last entry for a key that appears
    /// twice, so a record that contradicts itself would be served as though
    /// the first choice had never been written. Reading the entries through
    /// this visitor lets a repeated conversation key be refused instead.
    struct RawSelections(Vec<(String, String)>);

    impl<'de> Deserialize<'de> for RawSelections {
        fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
            deserializer.deserialize_map(RawSelectionsVisitor)
        }
    }

    struct RawSelectionsVisitor;

    impl<'de> serde::de::Visitor<'de> for RawSelectionsVisitor {
        type Value = RawSelections;

        fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            formatter.write_str("a map of conversation key to stack label")
        }

        fn visit_map<A: serde::de::MapAccess<'de>>(
            self,
            mut map: A,
        ) -> Result<Self::Value, A::Error> {
            let mut entries = Vec::with_capacity(map.size_hint().unwrap_or(0));
            while let Some(entry) = map.next_entry::<String, String>()? {
                entries.push(entry);
            }
            Ok(RawSelections(entries))
        }
    }

    /// The persisted record, parsed without collapsing repeated keys.
    struct RawSelectionDisk {
        version: u32,
        selections: Vec<(String, String)>,
    }

    impl<'de> Deserialize<'de> for RawSelectionDisk {
        fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
            deserializer.deserialize_map(RawSelectionDiskVisitor)
        }
    }

    struct RawSelectionDiskVisitor;

    impl<'de> serde::de::Visitor<'de> for RawSelectionDiskVisitor {
        type Value = RawSelectionDisk;

        fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            formatter.write_str("an OMEMO stack selection record")
        }

        fn visit_map<A: serde::de::MapAccess<'de>>(
            self,
            mut map: A,
        ) -> Result<Self::Value, A::Error> {
            let mut version = None;
            let mut selections = None;
            while let Some(key) = map.next_key::<String>()? {
                match key.as_str() {
                    "version" => {
                        if version.is_some() {
                            return Err(serde::de::Error::duplicate_field("version"));
                        }
                        version = Some(map.next_value::<u32>()?);
                    }
                    "selections" => {
                        if selections.is_some() {
                            return Err(serde::de::Error::duplicate_field("selections"));
                        }
                        selections = Some(map.next_value::<RawSelections>()?.0);
                    }
                    other => {
                        return Err(serde::de::Error::custom(format!("unknown field `{other}`")));
                    }
                }
            }
            Ok(RawSelectionDisk {
                version: version.ok_or_else(|| serde::de::Error::missing_field("version"))?,
                selections: selections
                    .ok_or_else(|| serde::de::Error::missing_field("selections"))?,
            })
        }
    }

    impl SelectionDisk {
        fn empty() -> Self {
            Self {
                version: SELECTION_VERSION,
                selections: BTreeMap::new(),
            }
        }
    }

    /// Every conversation key the record lists, duplicates included.
    ///
    /// Repeated keys are returned as-is so the caller can refuse them; a
    /// duplicate must never be resolved by map insertion order.
    fn raw_selection_entries(body: &[u8]) -> Result<Vec<(String, String)>, StackSelectionError> {
        // A derived struct also accepts a positional sequence. Require
        // the named `selections` map even for an explicitly empty record.
        if !body.trim_ascii_start().starts_with(b"{") {
            return Err(StackSelectionError::Malformed);
        }
        let raw: RawSelectionDisk =
            serde_json::from_slice(body).map_err(|_| StackSelectionError::Malformed)?;
        if raw.version != SELECTION_VERSION {
            return Err(StackSelectionError::UnsupportedVersion);
        }
        let mut seen = BTreeSet::new();
        for (conversation, _) in &raw.selections {
            if !seen.insert(conversation.as_str()) {
                // Refused before a map could discard the earlier choice.
                return Err(StackSelectionError::DuplicateConversation);
            }
        }
        Ok(raw.selections)
    }

    fn validate_conversation(conversation: &str) -> Result<(), StackSelectionError> {
        if conversation.trim().is_empty() {
            return Err(StackSelectionError::InvalidConversation);
        }
        Ok(())
    }

    impl OmemoStore {
        /// Provisioning uses `new`. Reopening a backup must never create a
        /// missing root or let an empty `v2` stand in for the selected store.
        fn open_existing(root: &Path) -> Option<Self> {
            let root = root.canonicalize().ok()?;
            let v2_dir = root.join("v2").canonicalize().ok()?;
            let store = Self { root, v2_dir };
            store.identity_path().is_file().then_some(store)
        }

        /// Where the account's per-conversation stack choices are persisted.
        pub(super) fn selection_path(&self) -> PathBuf {
            self.root.join(SELECTION_FILE)
        }

        /// The uncommitted sibling an interrupted write leaves behind.
        pub(super) fn selection_tmp_path(&self) -> PathBuf {
            self.selection_path().with_extension("tmp")
        }

        /// Read and validate the whole record.
        ///
        /// A missing file is an empty record, which is what keeps every
        /// existing conversation on the legacy path. Anything present but not
        /// fully understood is refused — never partially served and never
        /// defaulted. A repeated conversation key is refused here, before a
        /// map could discard the first choice the record states.
        fn read_selection_record(&self) -> Result<SelectionDisk, StackSelectionError> {
            let path = self.selection_path();
            if !path.try_exists()? {
                return Ok(SelectionDisk::empty());
            }
            let body = fs::read(&path)?;
            let mut selections = BTreeMap::new();
            for (conversation, label) in raw_selection_entries(&body)? {
                validate_conversation(&conversation)?;
                if ConversationStack::from_label(&label).is_none() {
                    return Err(StackSelectionError::UnsupportedLabel);
                }
                selections.insert(conversation, label);
            }
            Ok(SelectionDisk {
                version: SELECTION_VERSION,
                selections,
            })
        }

        /// The stack that serves `conversation`.
        ///
        /// Read from the record only. A session that happens to exist in
        /// either store is never consulted: inferring the choice from cached
        /// session state is exactly what G5 point 3 forbids.
        pub(super) fn selected_stack(
            &self,
            conversation: &str,
        ) -> Result<ConversationStack, StackSelectionError> {
            validate_conversation(conversation)?;
            let disk = self.read_selection_record()?;
            match disk.selections.get(conversation) {
                None => Ok(ConversationStack::Legacy),
                Some(label) => ConversationStack::from_label(label)
                    .ok_or(StackSelectionError::UnsupportedLabel),
            }
        }

        /// Persist an explicit choice.
        ///
        /// The write is atomic: a sibling temporary file is written and
        /// `fsync`ed, then renamed over the record, so an interruption leaves
        /// either the previous committed record or the new one.
        pub(super) fn select_stack(
            &self,
            conversation: &str,
            stack: ConversationStack,
        ) -> Result<(), StackSelectionError> {
            let mut disk = self.read_selection_record()?;
            validate_conversation(conversation)?;
            disk.selections
                .insert(conversation.to_string(), stack.as_str().to_string());
            let body =
                serde_json::to_vec_pretty(&disk).map_err(|_| StackSelectionError::Malformed)?;
            write_atomic_bytes(&self.selection_path(), &body)?;
            Ok(())
        }

        /// Persist a choice named by label, refusing a label this build cannot
        /// serve. An unknown label changes nothing on disk.
        pub(super) fn select_by_label(
            &self,
            conversation: &str,
            label: &str,
        ) -> Result<ConversationStack, StackSelectionError> {
            let stack = ConversationStack::from_label(label)
                .ok_or(StackSelectionError::UnsupportedLabel)?;
            self.select_stack(conversation, stack)?;
            Ok(stack)
        }

        /// Remove the temporary file an interrupted write leaves behind.
        ///
        /// Safe because the record is published by rename: a temporary file
        /// that never reached the record is an uncommitted write.
        pub(super) fn discard_interrupted_selection_write(
            &self,
        ) -> Result<(), StackSelectionError> {
            let tmp = self.selection_tmp_path();
            if tmp.try_exists()? {
                fs::remove_file(tmp)?;
            }
            Ok(())
        }

        /// Test fixture: place arbitrary bytes where the record lives.
        fn write_raw_selection(&self, body: &[u8]) -> Result<(), StackSelectionError> {
            fs::write(self.selection_path(), body)?;
            Ok(())
        }

        /// Test fixture: an uncommitted write stopped at one of its steps.
        fn stage_interrupted_selection_write(&self, body: &[u8], window: &str) {
            let tmp = self.selection_tmp_path();
            match window {
                "tmp-created" => fs::write(&tmp, b"").unwrap(),
                "tmp-written" => {
                    let mut file = fs::File::create(&tmp).unwrap();
                    file.write_all(body).unwrap();
                    file.sync_all().unwrap();
                }
                _ => {}
            }
        }
    }

    /// A clearly labelled stand-in for the second session stack.
    ///
    /// It is **not** a post-quantum stack and cannot discharge G2 or G7: it
    /// reuses the classical record format at its own root so that isolation,
    /// selection and recovery can be proven while LunarWing has no compatible
    /// session implementation.
    struct SecondStackTestDouble {
        root: PathBuf,
        store: Option<OmemoStore>,
    }

    impl SecondStackTestDouble {
        const LABEL: &'static str = "second-stack-test-double";

        fn open(root: &Path) -> Self {
            Self {
                root: root.to_path_buf(),
                store: OmemoStore::open_existing(root),
            }
        }

        fn label(&self) -> &'static str {
            Self::LABEL
        }

        fn root(&self) -> &Path {
            &self.root
        }

        fn store(&self) -> Result<&OmemoStore, StackSelectionError> {
            self.store
                .as_ref()
                .ok_or(StackSelectionError::StoreUnavailable(
                    ConversationStack::SecondTest,
                ))
        }

        fn devices_node(&self) -> &'static str {
            SECOND_DEVICES_NODE
        }

        fn bundles_node(&self) -> &'static str {
            SECOND_BUNDLES_NODE
        }
    }

    /// One account, two stacks, and the record that says which serves what.
    struct StackHarness {
        legacy: OmemoStore,
        second: SecondStackTestDouble,
    }

    impl StackHarness {
        fn reopen(account: &Path) -> Result<Self, StackSelectionError> {
            // The legacy root also holds the account's selection record.
            let legacy = OmemoStore::open_existing(&account.join(LEGACY_ROOT)).ok_or(
                StackSelectionError::StoreUnavailable(ConversationStack::Legacy),
            )?;
            Ok(Self {
                legacy,
                second: SecondStackTestDouble::open(&account.join(SECOND_ROOT)),
            })
        }

        /// The store that serves `conversation`, refusing an unavailable
        /// selection instead of silently falling back to the legacy path.
        fn resolve(&self, conversation: &str) -> Result<&OmemoStore, StackSelectionError> {
            let stack = self.legacy.selected_stack(conversation)?;
            let store = match stack {
                ConversationStack::Legacy => &self.legacy,
                ConversationStack::SecondTest => self.second.store()?,
            };
            // The selected store may have disappeared since the account opened.
            store
                .identity_path()
                .is_file()
                .then_some(store)
                .ok_or(StackSelectionError::StoreUnavailable(stack))
        }
    }

    /// A peer address reused across both stores, so any cross-store lookup
    /// would show up as the wrong record being served.
    fn shared_address() -> Address {
        Address::new(b"bob@example.com", 9)
    }

    /// Stage one peer's session, trust pin, device list and bundle cache in
    /// `store`, keyed by the address's own name so a record belongs to the
    /// peer it was staged for.
    fn stage_peer_record(
        store: &OmemoStore,
        address: &Address,
        session: &[u8],
        pin: &[u8],
        devices: &[u32],
        bundle_xml: &str,
    ) {
        let session_path = store.session_path_for_addr(address);
        fs::create_dir_all(session_path.parent().unwrap()).unwrap();
        let disk = SessionDisk {
            session_b64: B64.encode(session),
            extra_data_b64: None,
        };
        fs::write(session_path, serde_json::to_vec_pretty(&disk).unwrap()).unwrap();

        let pin_path = store.trusted_identity_path_for_addr(address);
        fs::create_dir_all(pin_path.parent().unwrap()).unwrap();
        fs::write(pin_path, pin).unwrap();

        let jid = std::str::from_utf8(address.bytes()).unwrap();
        store.save_remote_device_list(jid, devices).unwrap();
        store
            .save_remote_bundle(jid, address.device_id() as u32, bundle_xml)
            .unwrap();
    }

    fn has_session(store: &OmemoStore, address: &Address) -> bool {
        store
            .open_signal_state(0)
            .unwrap()
            .store_context
            .contains_session(address)
            .unwrap()
    }

    fn selection_bytes(store: &OmemoStore) -> Option<Vec<u8>> {
        fs::read(store.selection_path()).ok()
    }

    /// Provision two independent roots under one exportable account.
    fn isolated_harness() -> (TempDir, StackHarness) {
        let account = TempDir::new().unwrap();
        for (root, id) in [(LEGACY_ROOT, 11), (SECOND_ROOT, 12)] {
            OmemoStore::new(&account.path().join(root))
                .unwrap()
                .initialize(id)
                .unwrap();
        }
        let harness = StackHarness::reopen(account.path()).unwrap();
        (account, harness)
    }

    /// G5 item 1: one conversation stays classical, the other is explicitly
    /// switched to the test profile, and two reopens serve the same stores.
    #[test]
    fn two_conversations_keep_their_selection_across_two_reopens() {
        let (account, harness) = isolated_harness();
        assert_eq!(
            harness.legacy.selected_stack(CONVERSATION_A).unwrap(),
            ConversationStack::Legacy,
            "a conversation with no stored selection stays on the legacy path"
        );

        harness
            .legacy
            .select_stack(CONVERSATION_B, ConversationStack::SecondTest)
            .unwrap();

        for reopen in 1..=2 {
            let reopened = StackHarness::reopen(account.path()).unwrap();
            assert_eq!(
                reopened.legacy.selected_stack(CONVERSATION_A).unwrap(),
                ConversationStack::Legacy,
                "reopen {reopen} must keep the classical conversation classical"
            );
            assert_eq!(
                reopened.legacy.selected_stack(CONVERSATION_B).unwrap(),
                ConversationStack::SecondTest,
                "reopen {reopen} must keep the switched conversation switched"
            );
            assert_eq!(
                reopened.resolve(CONVERSATION_A).unwrap().v2_dir(),
                reopened.legacy.v2_dir(),
                "reopen {reopen} must serve the classical conversation from the legacy store"
            );
            assert_eq!(
                reopened.resolve(CONVERSATION_B).unwrap().v2_dir(),
                reopened.second.store().unwrap().v2_dir(),
                "reopen {reopen} must serve the switched conversation from the second store"
            );
        }
    }

    /// G5 item 1: an existing conversation keeps working on the legacy path
    /// when another conversation is switched, and an explicitly written legacy
    /// selection is indistinguishable from no record at all.
    #[test]
    fn switching_one_conversation_leaves_the_other_on_the_legacy_path() {
        let (account, harness) = isolated_harness();
        let address = shared_address();
        stage_peer_record(
            &harness.legacy,
            &address,
            b"legacy-session",
            &[1u8; 33],
            &[9],
            "<legacy/>",
        );
        let legacy_before = store_files(harness.legacy.v2_dir());

        harness
            .legacy
            .select_stack(CONVERSATION_B, ConversationStack::SecondTest)
            .unwrap();
        harness
            .legacy
            .select_stack(CONVERSATION_A, ConversationStack::Legacy)
            .unwrap();

        let reopened = StackHarness::reopen(account.path()).unwrap();
        assert_eq!(
            reopened.legacy.selected_stack(CONVERSATION_A).unwrap(),
            ConversationStack::Legacy
        );
        assert!(
            has_session(&reopened.legacy, &address),
            "the legacy session must still serve the classical conversation"
        );
        let legacy_after = store_files(reopened.legacy.v2_dir());
        for (path, bytes) in &legacy_before {
            let relative = path.strip_prefix(reopened.legacy.v2_dir()).unwrap();
            if relative.starts_with("sessions") || relative.starts_with("trusted_identities") {
                assert_eq!(
                    legacy_after.get(path),
                    Some(bytes),
                    "switching must not rewrite {relative:?}"
                );
            }
        }
        let session_records = legacy_after
            .keys()
            .filter(|path| path.starts_with(reopened.legacy.sessions_dir()))
            .count();
        assert_eq!(
            session_records, 1,
            "the legacy store must keep exactly its own session record"
        );
        assert!(
            !has_session(reopened.second.store().unwrap(), &address),
            "the second store must not have gained a legacy session"
        );
    }

    /// G5 item 1: selection is read from the record alone. A session that
    /// happens to exist in either store never decides which stack serves a
    /// conversation.
    ///
    /// Both sessions belong to the peers actually being selected — each in
    /// the store the record does *not* name for that conversation — so an
    /// inference from cached session state would show up as the wrong
    /// routing rather than as a coincidental match.
    #[test]
    fn selection_is_never_inferred_from_a_cached_session() {
        let (_account, harness) = isolated_harness();
        let carol = Address::new(CONVERSATION_A.as_bytes(), 9);
        let dave = Address::new(CONVERSATION_B.as_bytes(), 9);
        // Carol's session sits in the second store and Dave's in the legacy
        // store, while the record selects neither conversation.
        stage_peer_record(
            harness.second.store().unwrap(),
            &carol,
            b"second-session-carol",
            &[2u8; 33],
            &[9],
            "<second/>",
        );
        stage_peer_record(
            &harness.legacy,
            &dave,
            b"legacy-session-dave",
            &[3u8; 33],
            &[9],
            "<legacy/>",
        );

        assert!(has_session(harness.second.store().unwrap(), &carol));
        assert!(has_session(&harness.legacy, &dave));
        assert!(
            !has_session(&harness.legacy, &carol),
            "the legacy store must hold no session for Carol"
        );
        assert!(
            !has_session(harness.second.store().unwrap(), &dave),
            "the second store must hold no session for Dave"
        );
        assert_eq!(
            harness.legacy.selected_stack(CONVERSATION_A).unwrap(),
            ConversationStack::Legacy,
            "a second-store session must not switch an unselected conversation"
        );
        assert_eq!(
            harness.legacy.selected_stack(CONVERSATION_B).unwrap(),
            ConversationStack::Legacy,
            "a legacy session must not decide an unselected conversation either"
        );
        assert_eq!(
            harness.resolve(CONVERSATION_A).unwrap().v2_dir(),
            harness.legacy.v2_dir(),
            "Carol must be served from the legacy store, not from the second"
        );
        assert_eq!(
            harness.resolve(CONVERSATION_B).unwrap().v2_dir(),
            harness.legacy.v2_dir(),
            "Dave must be served from the legacy store"
        );
    }

    /// G5 items 1 and 2: explicit selection controls routing in both
    /// directions, and neither store consumes the other's session or trust
    /// data.
    ///
    /// Each conversation's peer has a cached session in the *opposite* store,
    /// so a selection that inferred from session state — or a store that
    /// looked across roots — would serve the wrong record. The account is
    /// exported, restored into a fresh tree and reopened twice.
    #[test]
    fn explicit_selection_routes_both_directions_through_a_restore_and_two_reopens() {
        let (account, harness) = isolated_harness();
        let carol = Address::new(CONVERSATION_A.as_bytes(), 9);
        let dave = Address::new(CONVERSATION_B.as_bytes(), 9);

        // Carol is selected to the second stack, whose session for her lives
        // in the legacy store; Dave stays classical, whose session for him
        // lives in the second store.
        stage_peer_record(
            &harness.legacy,
            &carol,
            b"legacy-session-carol",
            &[1u8; 33],
            &[9],
            "<legacy/>",
        );
        stage_peer_record(
            harness.second.store().unwrap(),
            &dave,
            b"second-session-dave",
            &[2u8; 33],
            &[9],
            "<second/>",
        );
        harness
            .legacy
            .select_stack(CONVERSATION_A, ConversationStack::SecondTest)
            .unwrap();
        // BKM-3: persist Dave's choice explicitly rather than relying on the
        // missing-key default. A restored record that names both conversations
        // is the only way to tell a persisted `Legacy` from an absent entry,
        // which is what makes the reopen assertions below meaningful.
        harness
            .legacy
            .select_stack(CONVERSATION_B, ConversationStack::Legacy)
            .unwrap();
        let exported_selection = selection_bytes(&harness.legacy)
            .expect("the harness must have written a selection record");
        assert!(
            String::from_utf8_lossy(&exported_selection).contains(CONVERSATION_B),
            "the exported record must name Dave explicitly"
        );

        let exported: Vec<ExportedRecord> = export_records(account.path())
            .into_iter()
            .map(|(path, bytes)| ExportedRecord { path, bytes })
            .collect();
        account.close().unwrap();

        let fresh = TempDir::new().unwrap();
        let restored_root = fresh.path().join("restored");
        import_records(&restored_root, &exported).unwrap();

        for reopen in 1..=2 {
            let restored = StackHarness::reopen(&restored_root).unwrap();
            assert_eq!(
                restored.legacy.selected_stack(CONVERSATION_A).unwrap(),
                ConversationStack::SecondTest,
                "reopen {reopen} must keep Carol switched"
            );
            assert_eq!(
                restored.legacy.selected_stack(CONVERSATION_B).unwrap(),
                ConversationStack::Legacy,
                "reopen {reopen} must keep Dave classical"
            );
            // BKM-3: check the saved entry itself on each reopen, so a
            // restored record that silently lost Dave's key — and fell back
            // to the missing-key default — cannot pass as a persisted choice.
            assert_eq!(
                selection_bytes(&restored.legacy).as_deref(),
                Some(exported_selection.as_slice()),
                "reopen {reopen} must restore the selection record byte for byte"
            );
            let entries = raw_selection_entries(&exported_selection)
                .expect("the exported record must still parse");
            assert!(
                entries
                    .iter()
                    .any(|(conversation, label)| conversation == CONVERSATION_B
                        && label == ConversationStack::Legacy.as_str()),
                "reopen {reopen}: Dave's persisted entry must name {CONVERSATION_B} explicitly"
            );

            let carol_store = restored.resolve(CONVERSATION_A).unwrap();
            let dave_store = restored.resolve(CONVERSATION_B).unwrap();
            assert_eq!(
                carol_store.v2_dir(),
                restored.second.store().unwrap().v2_dir(),
                "reopen {reopen} must route Carol to the second store"
            );
            assert_eq!(
                dave_store.v2_dir(),
                restored.legacy.v2_dir(),
                "reopen {reopen} must route Dave to the legacy store"
            );

            assert!(
                !has_session(carol_store, &carol),
                "reopen {reopen}: the selected store must not consume the \
                 opposite store's session for Carol"
            );
            assert!(
                !carol_store.trusted_identity_path_for_addr(&carol).exists(),
                "reopen {reopen}: the selected store must not consume the \
                 opposite store's trust pin for Carol"
            );
            assert!(
                !has_session(dave_store, &dave),
                "reopen {reopen}: the legacy store must not consume the \
                 second store's session for Dave"
            );
            assert!(
                !dave_store.trusted_identity_path_for_addr(&dave).exists(),
                "reopen {reopen}: the legacy store must not consume the \
                 second store's trust pin for Dave"
            );

            // The opposite stores keep their own records untouched.
            assert!(has_session(&restored.legacy, &carol));
            assert!(has_session(restored.second.store().unwrap(), &dave));
            assert_eq!(
                fs::read(restored.legacy.trusted_identity_path_for_addr(&carol)).unwrap(),
                [1u8; 33],
                "reopen {reopen} must leave the legacy pin for Carol intact"
            );
            assert_eq!(
                fs::read(
                    restored
                        .second
                        .store()
                        .unwrap()
                        .trusted_identity_path_for_addr(&dave)
                )
                .unwrap(),
                [2u8; 33],
                "reopen {reopen} must leave the second-store pin for Dave intact"
            );
        }
    }

    /// G5 item 1: a record that names one conversation twice contradicts
    /// itself, so it is refused for reads and updates alike, and the original
    /// bytes survive both.
    ///
    /// A map would keep whichever choice came last and silently drop the
    /// first; refusing keeps the record the writer intended from being
    /// destroyed by an unrelated update.
    #[test]
    fn a_repeated_conversation_key_is_refused_on_read_and_update() {
        let (_account, harness) = isolated_harness();
        let legacy = &harness.legacy;
        let second = harness.second.store().unwrap();
        stage_shared_peer(legacy, second);

        for bytes in [
            // The conflicting order from the review: second profile first,
            // then legacy.
            &br#"{"version":1,"selections":{"carol@example.com":"test-second-omemo-profile","carol@example.com":"legacy-omemo-0.3.0"}}"#[..],
            // The reverse order, so the refusal cannot depend on which
            // choice a map would have kept.
            &br#"{"version":1,"selections":{"carol@example.com":"legacy-omemo-0.3.0","carol@example.com":"test-second-omemo-profile"}}"#[..],
            // A repeat alongside an unrelated conversation.
            &br#"{"version":1,"selections":{"dave@example.com":"legacy-omemo-0.3.0","carol@example.com":"test-second-omemo-profile","carol@example.com":"test-second-omemo-profile"}}"#[..],
        ] {
            legacy.write_raw_selection(bytes).unwrap();
            let before = store_files(&account_path_of(legacy));
            let legacy_before = store_files(legacy.v2_dir());
            let second_before = store_files(second.v2_dir());

            for conversation in [CONVERSATION_A, CONVERSATION_B] {
                let read = legacy.selected_stack(conversation);
                assert!(
                    matches!(read, Err(StackSelectionError::DuplicateConversation)),
                    "reading {conversation} from {bytes:?} must be refused, got {read:?}"
                );
                let routed = harness.resolve(conversation);
                assert!(
                    matches!(routed, Err(StackSelectionError::DuplicateConversation)),
                    "routing {conversation} from {bytes:?} must be refused, got {routed:?}"
                );
                // An update to an unrelated conversation must be refused too.
                let update = legacy.select_stack(conversation, ConversationStack::Legacy);
                assert!(
                    matches!(update, Err(StackSelectionError::DuplicateConversation)),
                    "updating {conversation} from {bytes:?} must be refused, got {update:?}"
                );
                let labelled = legacy.select_by_label(conversation, pq::PROFILE_TAG);
                assert!(
                    matches!(labelled, Err(StackSelectionError::DuplicateConversation)),
                    "labelled update of {conversation} from {bytes:?} must be refused, \
                     got {labelled:?}"
                );
            }

            assert_eq!(
                fs::read(legacy.selection_path()).unwrap(),
                bytes,
                "a refused duplicate must leave the original bytes unchanged"
            );
            assert!(
                !legacy.selection_tmp_path().exists(),
                "a refused duplicate must leave no uncommitted file"
            );
            assert!(store_files(legacy.v2_dir()) == legacy_before);
            assert!(store_files(second.v2_dir()) == second_before);
            assert!(store_files(&account_path_of(legacy)) == before);
        }

        // A unique-key record still reads and updates.
        legacy
            .write_raw_selection(
                br#"{"version":1,"selections":{"dave@example.com":"test-second-omemo-profile"}}"#,
            )
            .unwrap();
        assert_eq!(
            legacy.selected_stack(CONVERSATION_A).unwrap(),
            ConversationStack::Legacy
        );
        assert_eq!(
            legacy.selected_stack(CONVERSATION_B).unwrap(),
            ConversationStack::SecondTest
        );
        legacy
            .select_stack(CONVERSATION_A, ConversationStack::SecondTest)
            .unwrap();
        assert_eq!(
            legacy.selected_stack(CONVERSATION_A).unwrap(),
            ConversationStack::SecondTest
        );
    }

    /// The account directory holding both roots and the selection record.
    fn account_path_of(store: &OmemoStore) -> PathBuf {
        store
            .root
            .parent()
            .map(Path::to_path_buf)
            .unwrap_or_else(|| store.root.clone())
    }

    /// G5 item 1: an invalid choice is refused and leaves no record behind.
    #[test]
    fn an_invalid_choice_is_refused_without_writing_a_record() {
        let (_account, harness) = isolated_harness();
        let before = selection_bytes(&harness.legacy);

        for label in [
            "",
            "urn:monocles:omemo-pq:1",
            "legacy-omemo-0.3.0 ",
            "Legacy-Omemo-0.3.0",
            "second-stack",
        ] {
            let refused = harness.legacy.select_by_label(CONVERSATION_A, label);
            assert!(
                matches!(refused, Err(StackSelectionError::UnsupportedLabel)),
                "label {label:?} must be refused, got {refused:?}"
            );
        }
        assert_eq!(
            selection_bytes(&harness.legacy),
            before,
            "a refused choice must not create or change the record"
        );

        let refused = harness.legacy.select_stack("", ConversationStack::Legacy);
        assert!(matches!(
            refused,
            Err(StackSelectionError::InvalidConversation)
        ));
        assert_eq!(selection_bytes(&harness.legacy), before);
    }

    /// G5 item 1: an unavailable selected store is refused. There is no silent
    /// fallback to the legacy stack.
    #[test]
    fn an_unavailable_selected_store_is_refused_without_falling_back() {
        let (account, harness) = isolated_harness();
        harness
            .legacy
            .select_stack(CONVERSATION_B, ConversationStack::SecondTest)
            .unwrap();

        let missing = account.path().join(SECOND_ROOT);
        fs::remove_dir_all(&missing).unwrap();
        let before = store_files(account.path());
        assert!(matches!(
            harness.resolve(CONVERSATION_B),
            Err(StackSelectionError::StoreUnavailable(
                ConversationStack::SecondTest
            ))
        ));
        for _ in 0..2 {
            let reopened = StackHarness::reopen(account.path()).unwrap();
            assert!(matches!(
                reopened.resolve(CONVERSATION_B),
                Err(StackSelectionError::StoreUnavailable(
                    ConversationStack::SecondTest
                ))
            ));
            assert!(reopened.resolve(CONVERSATION_A).is_ok());
            assert!(!missing.exists(), "reopening created a replacement store");
            assert!(store_files(account.path()) == before);
        }

        // A partial restore can leave directories without the original identity.
        fs::create_dir_all(missing.join("v2")).unwrap();
        let reopened = StackHarness::reopen(account.path()).unwrap();
        assert!(matches!(
            reopened.resolve(CONVERSATION_B),
            Err(StackSelectionError::StoreUnavailable(
                ConversationStack::SecondTest
            ))
        ));
        assert!(store_files(account.path()) == before);
    }

    #[test]
    fn a_missing_legacy_root_cannot_be_replaced_by_a_new_account() {
        let (account, harness) = isolated_harness();
        let legacy = account.path().join(LEGACY_ROOT);
        fs::remove_dir_all(&legacy).unwrap();
        let before = store_files(account.path());
        assert!(matches!(
            harness.resolve(CONVERSATION_A),
            Err(StackSelectionError::StoreUnavailable(
                ConversationStack::Legacy
            ))
        ));
        assert!(matches!(
            StackHarness::reopen(account.path()),
            Err(StackSelectionError::StoreUnavailable(
                ConversationStack::Legacy
            ))
        ));
        assert!(!legacy.exists());
        assert!(store_files(account.path()) == before);
    }

    /// G5 item 2: distinct roots, identities, device IDs, device lists, PEP
    /// nodes, prekey pools, session records and trust data.
    #[test]
    fn the_two_stacks_share_no_root_identity_device_list_or_pep_node() {
        let (_account, harness) = isolated_harness();
        let legacy = &harness.legacy;
        let second = harness.second.store().unwrap();

        assert_ne!(legacy.v2_dir(), second.v2_dir(), "roots must differ");
        assert_ne!(legacy.root, second.root);

        let legacy_meta = legacy.initialize(0).unwrap();
        let second_meta = second.initialize(0).unwrap();
        assert_ne!(
            legacy_meta.fingerprint, second_meta.fingerprint,
            "each stack must own its identity"
        );
        assert_ne!(
            legacy_meta.device_id, second_meta.device_id,
            "each stack must own its device ID"
        );

        let address = shared_address();
        stage_peer_record(
            legacy,
            &address,
            b"legacy-session",
            &[1u8; 33],
            &[9, 11],
            "<legacy/>",
        );
        stage_peer_record(
            second,
            &address,
            b"second-session",
            &[2u8; 33],
            &[9, 12],
            "<second/>",
        );

        let legacy_device_list =
            fs::read(legacy.device_list_cache_path("bob@example.com")).unwrap();
        let second_device_list =
            fs::read(second.device_list_cache_path("bob@example.com")).unwrap();
        assert_ne!(
            legacy_device_list, second_device_list,
            "device lists must be separate records"
        );
        assert_ne!(
            fs::read(legacy.bundle_cache_path("bob@example.com", 9)).unwrap(),
            fs::read(second.bundle_cache_path("bob@example.com", 9)).unwrap(),
            "bundle caches must be separate records"
        );

        let legacy_prekeys: BTreeSet<Vec<u8>> =
            store_files(&legacy.prekeys_dir()).into_values().collect();
        let second_prekeys: BTreeSet<Vec<u8>> =
            store_files(&second.prekeys_dir()).into_values().collect();
        assert!(
            legacy_prekeys.is_disjoint(&second_prekeys),
            "the two prekey pools must not share key material"
        );

        assert_eq!(
            LEGACY_DEVICES_NODE,
            "eu.siacs.conversations.axolotl.devicelist"
        );
        assert_eq!(
            LEGACY_BUNDLES_NODE,
            "eu.siacs.conversations.axolotl.bundles"
        );
        assert_eq!(
            harness.second.devices_node(),
            "urn:monocles:omemo-pq:1:devices"
        );
        assert_eq!(
            harness.second.bundles_node(),
            "urn:monocles:omemo-pq:1:bundles"
        );
        assert_ne!(harness.second.devices_node(), LEGACY_DEVICES_NODE);
        assert_ne!(harness.second.bundles_node(), LEGACY_BUNDLES_NODE);
        assert_eq!(harness.second.label(), "second-stack-test-double");
        assert_eq!(
            harness.second.root(),
            second.root.as_path(),
            "the double must report its own root"
        );
    }

    fn stage_shared_peer(legacy: &OmemoStore, second: &OmemoStore) -> Address {
        let address = shared_address();
        stage_peer_record(
            legacy,
            &address,
            b"legacy-session",
            &[1u8; 33],
            &[9],
            "<legacy/>",
        );
        stage_peer_record(
            second,
            &address,
            b"second-session",
            &[2u8; 33],
            &[9],
            "<second/>",
        );
        address
    }

    /// G5 item 2: reusing one peer address across both stores proves there is
    /// no cross-store lookup — each store serves only its own record.
    #[test]
    fn one_peer_address_in_both_stores_never_serves_the_other_records() {
        let (_account, harness) = isolated_harness();
        let legacy = &harness.legacy;
        let second = harness.second.store().unwrap();
        let address = stage_shared_peer(legacy, second);
        assert!(has_session(legacy, &address));
        assert!(has_session(second, &address));

        let legacy_session = fs::read(legacy.session_path_for_addr(&address)).unwrap();
        let second_session = fs::read(second.session_path_for_addr(&address)).unwrap();
        assert_ne!(
            legacy_session, second_session,
            "the same address must not resolve to one shared record"
        );
        assert!(String::from_utf8_lossy(&legacy_session).contains("bGVnYWN5"));
        assert!(String::from_utf8_lossy(&second_session).contains("c2Vjb25k"));

        let legacy_pin = fs::read(legacy.trusted_identity_path_for_addr(&address)).unwrap();
        let second_pin = fs::read(second.trusted_identity_path_for_addr(&address)).unwrap();
        assert_eq!(legacy_pin, [1u8; 33]);
        assert_eq!(second_pin, [2u8; 33]);

        // A peer that exists only in the second store must be invisible to the
        // legacy stack.
        let second_only = Address::new(b"erin@example.com", 9);
        stage_peer_record(
            second,
            &second_only,
            b"second-only",
            &[4u8; 33],
            &[9],
            "<second/>",
        );
        assert!(
            !has_session(legacy, &second_only),
            "the legacy stack must not see a second-store session"
        );
        assert!(has_session(second, &second_only));
    }

    /// G5 item 2: switching a conversation to the second stack leaves the
    /// legacy session and pins intact, and switching back cannot consume
    /// second-store records.
    #[test]
    fn switching_in_both_directions_leaves_both_stores_intact() {
        let (_account, harness) = isolated_harness();
        let legacy = &harness.legacy;
        let second = harness.second.store().unwrap();
        let address = stage_shared_peer(legacy, second);
        let legacy_before = store_files(legacy.v2_dir());
        let second_before = store_files(second.v2_dir());

        legacy
            .select_stack(CONVERSATION_A, ConversationStack::SecondTest)
            .unwrap();
        assert_eq!(
            legacy.selected_stack(CONVERSATION_A).unwrap(),
            ConversationStack::SecondTest
        );
        assert_eq!(
            store_files(legacy.v2_dir()),
            legacy_before,
            "switching away must not delete or rewrite a legacy record"
        );
        assert!(
            legacy.session_path_for_addr(&address).exists(),
            "the legacy session must survive the switch"
        );
        assert_eq!(
            fs::read(legacy.trusted_identity_path_for_addr(&address)).unwrap(),
            [1u8; 33],
            "the legacy pin must survive the switch"
        );

        legacy
            .select_stack(CONVERSATION_A, ConversationStack::Legacy)
            .unwrap();
        assert_eq!(
            legacy.selected_stack(CONVERSATION_A).unwrap(),
            ConversationStack::Legacy
        );
        assert_eq!(
            store_files(second.v2_dir()),
            second_before,
            "switching back must not consume or rewrite a second-store record"
        );
        assert_eq!(
            store_files(legacy.v2_dir()),
            legacy_before,
            "switching back must leave the legacy store exactly as it was"
        );
        assert_ne!(
            fs::read(legacy.session_path_for_addr(&address)).unwrap(),
            fs::read(second.session_path_for_addr(&address)).unwrap(),
            "switching back must not make the legacy store read the second record"
        );
    }

    /// One account whose record already commits conversation A to the legacy
    /// stack, plus the bytes a write of conversation B would publish.
    fn committed_selection_fixture() -> (TempDir, OmemoStore, Vec<u8>, Vec<u8>) {
        let dir = TempDir::new().unwrap();
        let store = OmemoStore::new(dir.path()).unwrap();
        store.initialize(0).unwrap();
        store
            .select_stack(CONVERSATION_A, ConversationStack::Legacy)
            .unwrap();
        let committed = selection_bytes(&store).unwrap();

        let mut next = SelectionDisk::empty();
        next.selections.insert(
            CONVERSATION_A.to_string(),
            ConversationStack::Legacy.as_str().to_string(),
        );
        next.selections.insert(
            CONVERSATION_B.to_string(),
            ConversationStack::SecondTest.as_str().to_string(),
        );
        let next_body = serde_json::to_vec_pretty(&next).unwrap();
        (dir, store, committed, next_body)
    }

    /// G5 item 3: an interrupted write leaves the previous committed record,
    /// never serves the uncommitted choice, and permits a retry that a reopen
    /// then serves.
    ///
    /// Each window starts from the same committed record, so the comparison
    /// against the pre-commit state is exact rather than cumulative.
    #[test]
    fn an_interrupted_selection_write_keeps_the_committed_record_and_permits_a_retry() {
        for window in ["before-write", "tmp-created", "tmp-written"] {
            let (dir, store, committed, next_body) = committed_selection_fixture();
            store.stage_interrupted_selection_write(&next_body, window);

            assert_eq!(
                selection_bytes(&store),
                Some(committed.clone()),
                "window {window} must leave the previous committed record"
            );
            assert_eq!(
                store.selected_stack(CONVERSATION_B).unwrap(),
                ConversationStack::Legacy,
                "window {window} must not serve an uncommitted selection"
            );
            assert_eq!(
                store.selected_stack(CONVERSATION_A).unwrap(),
                ConversationStack::Legacy,
                "window {window} must keep the committed selection"
            );

            store.discard_interrupted_selection_write().unwrap();
            assert!(
                !store.selection_tmp_path().exists(),
                "window {window} must leave no uncommitted file after cleanup"
            );
            assert_eq!(
                selection_bytes(&store),
                Some(committed),
                "window {window} must still hold the committed record after cleanup"
            );

            store
                .select_stack(CONVERSATION_B, ConversationStack::SecondTest)
                .unwrap();
            let reopened = OmemoStore::new(dir.path()).unwrap();
            assert_eq!(
                reopened.selected_stack(CONVERSATION_B).unwrap(),
                ConversationStack::SecondTest,
                "window {window} must permit a retry that a reopen serves"
            );
            assert_eq!(
                reopened.selected_stack(CONVERSATION_A).unwrap(),
                ConversationStack::Legacy,
                "window {window} must not disturb the other conversation"
            );
        }
    }

    /// G5 item 3: new, current, unsupported and malformed records.
    #[test]
    fn every_record_shape_is_either_served_or_refused_without_changing_files() {
        let (_account, harness) = isolated_harness();
        let legacy = &harness.legacy;

        // New account: no record at all.
        assert_eq!(
            legacy.selected_stack(CONVERSATION_A).unwrap(),
            ConversationStack::Legacy
        );

        // Current record.
        legacy
            .select_stack(CONVERSATION_B, ConversationStack::SecondTest)
            .unwrap();
        let current = selection_bytes(legacy).unwrap();
        let current_files = store_files(legacy.v2_dir());

        // An unsupported version.
        legacy
            .write_raw_selection(br#"{"version": 99, "selections": {}}"#)
            .unwrap();
        assert!(matches!(
            legacy.selected_stack(CONVERSATION_A),
            Err(StackSelectionError::UnsupportedVersion)
        ));
        assert!(
            matches!(
                legacy.selected_stack(CONVERSATION_B),
                Err(StackSelectionError::UnsupportedVersion)
            ),
            "a record this build cannot read is refused for every conversation, \
             not just the one being asked about"
        );

        // An unknown label.
        legacy
            .write_raw_selection(
                br#"{"version": 1, "selections": {"carol@example.com": "urn:monocles:omemo-pq:1"}}"#,
            )
            .unwrap();
        assert!(matches!(
            legacy.selected_stack(CONVERSATION_A),
            Err(StackSelectionError::UnsupportedLabel)
        ));

        // Malformed JSON, a shape that is not an object, and an empty key.
        for body in [
            &b"{"[..],
            &b"[]"[..],
            &br#"{"version": 1, "selections": "nope"}"#[..],
            &br#"{"version": 1, "selections": {"": "legacy-omemo-0.3.0"}}"#[..],
        ] {
            legacy.write_raw_selection(body).unwrap();
            let refused = legacy.selected_stack(CONVERSATION_A);
            assert!(
                refused.is_err(),
                "body {body:?} must be refused, got {refused:?}"
            );
        }

        assert_eq!(
            store_files(legacy.v2_dir()),
            current_files,
            "a refused record must not change any store file"
        );

        // Restoring the committed record serves it again.
        fs::write(legacy.selection_path(), &current).unwrap();
        assert_eq!(
            legacy.selected_stack(CONVERSATION_B).unwrap(),
            ConversationStack::SecondTest
        );
        assert_eq!(
            legacy.selected_stack(CONVERSATION_A).unwrap(),
            ConversationStack::Legacy
        );
    }

    #[test]
    fn an_incomplete_selection_record_blocks_reads_and_updates_for_the_whole_account() {
        let (_account, harness) = isolated_harness();
        let legacy = &harness.legacy;
        let second = harness.second.store().unwrap();
        stage_shared_peer(legacy, second);
        legacy
            .write_raw_selection(br#"{"version":1,"selections":{}}"#)
            .unwrap();
        assert_eq!(
            legacy.selected_stack(CONVERSATION_B).unwrap(),
            ConversationStack::Legacy
        );
        legacy
            .select_stack(CONVERSATION_B, ConversationStack::SecondTest)
            .unwrap();
        let committed = fs::read(legacy.selection_path()).unwrap();
        let legacy_before = store_files(legacy.v2_dir());
        let second_before = store_files(second.v2_dir());

        for bytes in [
            &br#"{"version":1}"#[..],
            br#"{"version":1,"selection":{"dave@example.com":"test-second-omemo-profile"}}"#,
            br#"{"version":1,"selections":{},"selection":{}}"#,
            br#"{"version":1,"selections":null}"#,
            br#"[1,{}]"#,
            // A repeated top-level field is as ambiguous as a repeated
            // conversation key, so it is refused rather than resolved by
            // whichever occurrence a derived struct happened to keep.
            br#"{"version":1,"version":1,"selections":{}}"#,
            br#"{"version":1,"selections":{},"selections":{}}"#,
        ] {
            legacy.write_raw_selection(bytes).unwrap();
            for conversation in [CONVERSATION_A, CONVERSATION_B] {
                assert!(matches!(
                    harness.resolve(conversation),
                    Err(StackSelectionError::Malformed)
                ));
                assert!(matches!(
                    legacy.select_stack(conversation, ConversationStack::Legacy),
                    Err(StackSelectionError::Malformed)
                ));
            }
            assert!(fs::read(legacy.selection_path()).unwrap() == bytes);
            assert!(!legacy.selection_tmp_path().exists());
            assert!(store_files(legacy.v2_dir()) == legacy_before);
            assert!(store_files(second.v2_dir()) == second_before);
        }

        legacy.write_raw_selection(&committed).unwrap();
        assert_eq!(
            harness.resolve(CONVERSATION_B).unwrap().v2_dir(),
            second.v2_dir()
        );
    }

    /// G5 item 3: a protected export restores the selection with the stores,
    /// and an import over an existing account is refused.
    #[test]
    fn a_protected_export_restores_the_selection_and_refuses_an_existing_account() {
        let (account, harness) = isolated_harness();
        let legacy = &harness.legacy;
        let second = harness.second.store().unwrap();
        let address = stage_shared_peer(legacy, second);
        legacy
            .select_stack(CONVERSATION_A, ConversationStack::Legacy)
            .unwrap();
        legacy
            .select_stack(CONVERSATION_B, ConversationStack::SecondTest)
            .unwrap();
        let selection = fs::read(legacy.selection_path()).unwrap();
        let expected = [
            (CONVERSATION_A, LEGACY_ROOT, export_records(legacy.v2_dir())),
            (CONVERSATION_B, SECOND_ROOT, export_records(second.v2_dir())),
        ];
        let before = store_files(account.path());
        let exported: Vec<ExportedRecord> = export_records(account.path())
            .into_iter()
            .map(|(path, bytes)| ExportedRecord { path, bytes })
            .collect();

        let refused = import_records(account.path(), &exported);
        assert!(
            matches!(refused, Err(OmemoStoreError::ImportDestinationExists(_))),
            "an import over a live account must be refused, got {refused:?}"
        );
        assert!(store_files(account.path()) == before);
        account.close().unwrap();

        let fresh = TempDir::new().unwrap();
        let restored_root = fresh.path().join("restored");
        import_records(&restored_root, &exported).unwrap();
        for _ in 0..2 {
            let restored = StackHarness::reopen(&restored_root).unwrap();
            assert!(fs::read(restored.legacy.selection_path()).unwrap() == selection);
            for (conversation, root, files) in &expected {
                let store = restored.resolve(conversation).unwrap();
                assert_eq!(store.root, restored_root.join(root).canonicalize().unwrap());
                // Compare every record before a normal open can refill prekeys.
                assert!(export_records(store.v2_dir()) == *files);
                assert!(has_session(store, &address));
                assert!(store.trusted_identity_path_for_addr(&address).is_file());
                let (bundle, _) = store.build_local_bundle(0).unwrap();
                assert_eq!(
                    bundle.prekeys.unwrap().keys.len(),
                    TARGET_PRE_KEY_COUNT as usize
                );
                assert!(export_records(store.v2_dir()) == *files);
            }
        }
    }

    /// G5 item 3: the existing invalid-ID and recovery regressions still hold
    /// next to a persisted selection.
    #[test]
    fn a_persisted_selection_does_not_disturb_device_id_validation_or_recovery() {
        let dir = TempDir::new().unwrap();
        let store = OmemoStore::new(dir.path()).unwrap();
        store.initialize(0).unwrap();
        store
            .select_stack(CONVERSATION_A, ConversationStack::Legacy)
            .unwrap();

        let refused = store.open_signal_state(MAX_DEVICE_ID + 1).err();
        assert!(
            matches!(refused, Some(OmemoStoreError::InvalidDeviceId(_))),
            "an out-of-range requested ID must still be refused, got {refused:?}"
        );
        assert_eq!(
            store.selected_stack(CONVERSATION_A).unwrap(),
            ConversationStack::Legacy,
            "a refused open must not change the selection"
        );

        // An interrupted profile migration is still recovered, and the
        // selection record — which lives outside `v2` — is untouched by it.
        let staging = interrupt_migration(&store, 1);
        assert!(staging.exists());
        store.initialize(0).unwrap();
        assert!(!staging.exists(), "recovery must still complete");
        assert_eq!(
            store.selected_stack(CONVERSATION_A).unwrap(),
            ConversationStack::Legacy
        );
    }

    pub(super) const END: usize = line!() as usize;
}
