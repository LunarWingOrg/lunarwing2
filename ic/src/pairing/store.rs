//! Pairing store: pending requests and allowFrom list.
//!
//! Stored in ~/.lunarwing/{channel}-pairing.json and {channel}-allowFrom.json.

use std::collections::HashSet;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use rand::Rng;
use rand::rngs::OsRng;
use serde::{Deserialize, Serialize};
use tracing::warn;

use crate::bootstrap::lunarwing_base_dir;

const PAIRING_CODE_LENGTH: usize = 8;
const PAIRING_ALPHABET: &[u8] = b"ABCDEFGHJKLMNPQRSTUVWXYZ23456789";
/// TTL for pending pairing requests (minutes, not hours — reduces brute-force window).
const PAIRING_PENDING_TTL_SECS: u64 = 15 * 60;
const PAIRING_PENDING_MAX: usize = 3;
/// Max failed approve attempts per channel before rate limit kicks in.
const PAIRING_APPROVE_RATE_LIMIT: usize = 10;
/// Time window for rate limit (seconds).
const PAIRING_APPROVE_RATE_WINDOW_SECS: u64 = 5 * 60;

/// Read and parse the approve-attempts snapshot.
///
/// Fails closed with [`PairingStoreError::ApproveAttemptsDamaged`] when the
/// file exists but does not deserialize. The old `unwrap_or_default()` turned
/// any damaged snapshot into "zero failures — not rate limited", silently
/// resetting the brute-force counter and letting the next window's guesses
/// through unthrottled.
fn read_approve_attempts_snapshot(path: &Path) -> Result<ApproveAttemptsFile, PairingStoreError> {
    let content = match fs::read(path) {
        Ok(c) => c,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Ok(ApproveAttemptsFile::default());
        }
        Err(e) => return Err(e.into()),
    };
    serde_json::from_slice(&content).map_err(|e| {
        warn!(
            category = ?e.classify(),
            line = e.line(),
            column = e.column(),
            "approve-attempts snapshot is damaged; failing closed"
        );
        PairingStoreError::ApproveAttemptsDamaged
    })
}

/// Error from pairing store operations.
#[derive(Debug, thiserror::Error)]
pub enum PairingStoreError {
    #[error("Invalid channel: {0}")]
    InvalidChannel(String),

    #[error("Invalid path: {0}")]
    InvalidPath(String),

    #[error("IO error: {0}")]
    Io(#[from] std::io::Error),

    #[error("JSON error: {0}")]
    Json(#[from] serde_json::Error),

    #[error("Rate limit: too many failed approve attempts; try again later")]
    ApproveRateLimited,

    /// Neither reads nor approvals may replace a damaged grant history.
    #[error(
        "allowFrom store is damaged; pairing access is withheld. Stop writers, \
         preserve the damaged file and restore a verified snapshot. Without a backup, \
         explicitly decide whether to rebuild grants. Only after recovery, retry an unexpired code."
    )]
    AllowFromDamaged,

    /// An under-counted failure history would let a code-guessing client
    /// past the approve rate limit, so damaged attempts state fails closed.
    #[error(
        "approve-attempts store is damaged; approval is withheld. Preserve the \
         damaged file and restore a verified snapshot. Removing it resets the \
         failed-attempt count."
    )]
    ApproveAttemptsDamaged,
}

/// Once a grant is published, cleanup failures cannot revoke it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ApprovalStatus {
    Complete,
    PendingCleanupFailed,
    UnlockFailed,
}

impl ApprovalStatus {
    /// Operator-facing messages must not include sender IDs, codes or file contents.
    pub fn message(self) -> &'static str {
        match self {
            Self::Complete => "Pairing approved.",
            Self::PendingCleanupFailed => {
                "Pairing approved; access is active. Pending request cleanup failed. \
                 Retry the same code if still pending and unexpired."
            }
            Self::UnlockFailed => {
                "Pairing approved; access is active. Lock release failed, \
                 but the request was removed. Do not retry."
            }
        }
    }

    fn after_grant(
        allow_from_unlock: std::io::Result<()>,
        cleanup: Result<(), PairingStoreError>,
        pairing_unlock: std::io::Result<()>,
    ) -> Self {
        // Whether the code is still pending determines the safe retry advice,
        // even when a lock release also failed.
        let status = if cleanup.is_err() {
            Self::PendingCleanupFailed
        } else if allow_from_unlock.is_err() || pairing_unlock.is_err() {
            Self::UnlockFailed
        } else {
            return Self::Complete;
        };
        let cleanup_io = match cleanup {
            Err(PairingStoreError::Io(e)) => Some(e.kind()),
            _ => None,
        };
        warn!(
            ?cleanup_io,
            allow_from_unlock = ?allow_from_unlock.err().map(|e| e.kind()),
            pairing_unlock = ?pairing_unlock.err().map(|e| e.kind()),
            "{}",
            status.message()
        );
        status
    }
}

/// Result of upserting a pairing request.
#[derive(Debug)]
pub struct UpsertResult {
    pub code: String,
    pub created: bool,
}

/// A pending pairing request.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PairingRequest {
    pub id: String,
    pub code: String,
    pub created_at: String,
    pub last_seen_at: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub meta: Option<serde_json::Value>,
}

#[derive(Debug, Serialize, Deserialize)]
struct PairingStoreFile {
    version: u8,
    requests: Vec<PairingRequest>,
}

#[derive(Debug, Serialize, Deserialize)]
struct AllowFromStoreFile {
    version: u8,
    #[serde(rename = "allowFrom")]
    allow_from: Vec<String>,
}

fn default_pairing_dir() -> PathBuf {
    lunarwing_base_dir()
}

fn safe_channel_key(channel: &str) -> Result<String, PairingStoreError> {
    let raw = channel.trim().to_lowercase();
    if raw.is_empty() {
        return Err(PairingStoreError::InvalidChannel("empty".to_string()));
    }
    let safe = raw
        .chars()
        .map(|c| match c {
            '\\' | '/' | ':' | '*' | '?' | '"' | '<' | '>' | '|' => '_',
            _ => c,
        })
        .collect::<String>()
        .replace("..", "_");
    if safe.is_empty() || safe == "_" {
        return Err(PairingStoreError::InvalidChannel(channel.to_string()));
    }
    Ok(safe)
}

fn pairing_path(base_dir: &Path, channel: &str) -> Result<PathBuf, PairingStoreError> {
    let key = safe_channel_key(channel)?;
    Ok(base_dir.join(format!("{}-pairing.json", key)))
}

fn allow_from_path(base_dir: &Path, channel: &str) -> Result<PathBuf, PairingStoreError> {
    let key = safe_channel_key(channel)?;
    Ok(base_dir.join(format!("{}-allowFrom.json", key)))
}

fn approve_attempts_path(base_dir: &Path, channel: &str) -> Result<PathBuf, PairingStoreError> {
    let key = safe_channel_key(channel)?;
    Ok(base_dir.join(format!("{}-approve-attempts.json", key)))
}

fn pairing_lock_path(base_dir: &Path, channel: &str) -> Result<PathBuf, PairingStoreError> {
    let key = safe_channel_key(channel)?;
    Ok(base_dir.join(format!("{}-pairing.json.lock", key)))
}

fn allow_from_lock_path(base_dir: &Path, channel: &str) -> Result<PathBuf, PairingStoreError> {
    let key = safe_channel_key(channel)?;
    Ok(base_dir.join(format!("{}-allowFrom.json.lock", key)))
}

fn approve_attempts_lock_path(
    base_dir: &Path,
    channel: &str,
) -> Result<PathBuf, PairingStoreError> {
    let key = safe_channel_key(channel)?;
    Ok(base_dir.join(format!("{}-approve-attempts.json.lock", key)))
}

/// Read and parse the pairing snapshot.
///
/// `parsed` is `false` when the file exists but does not deserialize — the
/// possible result of a torn write. This lets list_pending repair the file
/// even if there are no expired requests. Approval never grants from bad data.
fn read_pairing_snapshot(path: &Path) -> Result<(PairingStoreFile, bool), PairingStoreError> {
    // A legacy write could stop inside a UTF-8 code point. Let the decoder
    // classify malformed bytes, but propagate real filesystem errors.
    let content = match fs::read(path) {
        Ok(content) => content,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Ok((
                PairingStoreFile {
                    version: 1,
                    requests: Vec::new(),
                },
                true,
            ));
        }
        Err(e) => return Err(e.into()),
    };

    match serde_json::from_slice::<PairingStoreFile>(&content) {
        Ok(store) => Ok((store, true)),
        Err(err) => {
            // Serde's Display message can quote the offending request value.
            warn!(
                category = ?err.classify(),
                line = err.line(),
                column = err.column(),
                "invalid pairing snapshot; treating pending requests as empty until rewritten"
            );
            Ok((
                PairingStoreFile {
                    version: 1,
                    requests: Vec::new(),
                },
                false,
            ))
        }
    }
}

/// Read and parse the allowFrom snapshot.
///
/// The file is read as bytes so a legacy write that stopped inside a UTF-8 code
/// point is classified by the parser (damaged) instead of surfacing as an
/// `InvalidData` read error. A snapshot that exists but does not deserialize is
/// reported as [`PairingStoreError::AllowFromDamaged`] rather than as an empty
/// allowlist: "damaged" and "legitimately empty" must never collapse, because
/// the writer used to overwrite the only copy of every prior grant with the
/// empty list it parsed from a torn file.
fn read_allow_from_snapshot(path: &Path) -> Result<AllowFromStoreFile, PairingStoreError> {
    let content = match fs::read(path) {
        Ok(content) => content,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Ok(AllowFromStoreFile {
                version: 1,
                allow_from: Vec::new(),
            });
        }
        Err(e) => return Err(e.into()),
    };

    match serde_json::from_slice::<AllowFromStoreFile>(&content) {
        Ok(store) => Ok(store),
        Err(err) => {
            // Serde's Display message can quote an offending entry, so only the
            // value-free classification and position reach the log.
            warn!(
                category = ?err.classify(),
                line = err.line(),
                column = err.column(),
                "{}",
                PairingStoreError::AllowFromDamaged
            );
            Err(PairingStoreError::AllowFromDamaged)
        }
    }
}

/// Best-effort fsync of the directory so the rename that published a snapshot
/// is itself durable. Failure here is not fatal: the snapshot is already
/// complete on disk.
fn sync_dir_best_effort(dir: &Path) {
    if let Ok(handle) = fs::File::open(dir) {
        let _ = handle.sync_all();
    }
}

/// Publish `payload` at `path` so a crash at any point leaves either the
/// previous complete snapshot or the new complete snapshot, never a truncated
/// one: a sibling temp file is written, fsynced and renamed over the target.
/// Rewriting in place through `set_len(0)` + `write_all` left exactly that torn
/// window, which deserializes to zero rows — the pending list and the allowlist
/// both lost their whole contents permanently.
fn publish_snapshot_atomically(path: &Path, payload: &[u8]) -> Result<(), PairingStoreError> {
    let parent = path.parent().ok_or_else(|| {
        PairingStoreError::InvalidPath(format!("path has no parent: {}", path.display()))
    })?;
    fs::create_dir_all(parent)?;

    let mut temp = tempfile::NamedTempFile::new_in(parent)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        temp.as_file()
            .set_permissions(fs::Permissions::from_mode(0o600))?;
    }
    temp.write_all(payload)?;
    temp.as_file_mut().sync_all()?;
    temp.persist(path)
        .map_err(|e| PairingStoreError::Io(e.error))?;
    sync_dir_best_effort(parent);
    Ok(())
}

/// Preserve approve's "no pairing file" contract without holding an open
/// handle on a file the atomic writer may replace underneath us.
fn require_pairing_file(path: &Path) -> Result<(), PairingStoreError> {
    match fs::metadata(path) {
        Ok(_) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Err(
            PairingStoreError::InvalidChannel("no pairing file".to_string()),
        ),
        Err(e) => Err(PairingStoreError::Io(e)),
    }
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct ApproveAttemptsFile {
    failed_at: Vec<u64>,
}

fn now_iso() -> String {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    #[allow(clippy::cast_possible_wrap)]
    chrono::DateTime::from_timestamp(now.as_secs() as i64, 0)
        .map(|dt| dt.to_rfc3339())
        .unwrap_or_else(|| now.as_secs().to_string())
}

fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn parse_timestamp(value: &str) -> Option<u64> {
    chrono::DateTime::parse_from_rfc3339(value)
        .ok()
        .map(|dt| dt.timestamp() as u64)
        .or_else(|| value.parse::<u64>().ok())
}

fn is_expired(req: &PairingRequest, now_secs: u64) -> bool {
    let created = parse_timestamp(&req.created_at).unwrap_or(0);
    now_secs.saturating_sub(created) > PAIRING_PENDING_TTL_SECS
}

fn random_code() -> String {
    let mut rng = OsRng;
    (0..PAIRING_CODE_LENGTH)
        .map(|_| {
            let idx = rng.gen_range(0..PAIRING_ALPHABET.len());
            PAIRING_ALPHABET[idx] as char
        })
        .collect()
}

fn generate_unique_code(existing: &HashSet<String>) -> String {
    let mut rng = OsRng;
    for _ in 0..500 {
        let code = random_code();
        if !existing.contains(&code) {
            return code;
        }
    }
    // Fallback: add suffix
    format!("{}{:04}", random_code(), rng.gen_range(0..10000))
}

/// Pairing store for a channel.
#[derive(Debug, Clone)]
pub struct PairingStore {
    base_dir: PathBuf,
}

impl PairingStore {
    /// Create a new pairing store using default directory (~/.lunarwing).
    pub fn new() -> Self {
        Self {
            base_dir: default_pairing_dir(),
        }
    }

    /// Create a pairing store with a custom base directory (for testing).
    pub fn with_base_dir(base_dir: PathBuf) -> Self {
        Self { base_dir }
    }

    /// List pending pairing requests for a channel.
    ///
    /// The read, the expiry prune and the rewrite are one critical section
    /// under the same exclusive flock `upsert_request` and `approve` take.
    /// Reading without the lock and writing the pruned snapshot back both lost
    /// requests another writer had committed and resurrected rows a concurrent
    /// approve had removed.
    ///
    /// A snapshot that exists but does not parse is healed here: the rewrite
    /// condition is "pruned something *or* the file was unreadable", because a
    /// torn snapshot deserializes to zero rows and would otherwise compare
    /// equal to its own empty replacement forever.
    pub fn list_pending(&self, channel: &str) -> Result<Vec<PairingRequest>, PairingStoreError> {
        let path = pairing_path(&self.base_dir, channel)?;

        // Skip lock creation only for a missing snapshot. An existing snapshot
        // may need its sidecar lock created, even when no rewrite is needed.
        if !path.try_exists()? {
            return Ok(Vec::new());
        }

        let lock = self.lock_pairing(channel)?;
        let (store, parsed) = read_pairing_snapshot(&path)?;

        let now = now_secs();
        let original_len = store.requests.len();
        let mut requests: Vec<_> = store
            .requests
            .into_iter()
            .filter(|r| !is_expired(r, now))
            .collect();

        if !parsed || requests.len() != original_len {
            self.write_pairing_file_locked(&path, &requests)?;
        }
        lock.unlock()?;

        requests.sort_by(|a, b| a.created_at.cmp(&b.created_at));
        Ok(requests)
    }

    /// Upsert a pairing request. Returns (code, created).
    pub fn upsert_request(
        &self,
        channel: &str,
        id: &str,
        meta: Option<serde_json::Value>,
    ) -> Result<UpsertResult, PairingStoreError> {
        let path = pairing_path(&self.base_dir, channel)?;
        let parent = path.parent().ok_or_else(|| {
            PairingStoreError::InvalidPath(format!("path has no parent: {}", path.display()))
        })?;
        fs::create_dir_all(parent)?;

        let lock = self.lock_pairing(channel)?;

        let (mut store, _parsed) = read_pairing_snapshot(&path)?;

        let now = now_iso();
        let now_secs = now_secs();
        let id = id.trim().to_string();
        if id.is_empty() {
            lock.unlock()?;
            return Err(PairingStoreError::InvalidChannel("empty id".to_string()));
        }

        store.requests.retain(|r| !is_expired(r, now_secs));
        let existing_codes: HashSet<String> = store
            .requests
            .iter()
            .map(|r| r.code.to_uppercase())
            .collect();

        if let Some(idx) = store.requests.iter().position(|r| r.id == id) {
            let req = &mut store.requests[idx];
            let code = if req.code.is_empty() {
                generate_unique_code(&existing_codes)
            } else {
                req.code.clone()
            };
            req.last_seen_at = now.clone();
            req.code = code.clone();
            if let Some(m) = meta {
                req.meta = Some(m);
            }
            self.write_pairing_file_locked(&path, &store.requests)?;
            lock.unlock()?;
            return Ok(UpsertResult {
                code,
                created: false,
            });
        }

        if store.requests.len() >= PAIRING_PENDING_MAX {
            lock.unlock()?;
            return Ok(UpsertResult {
                code: String::new(),
                created: false,
            });
        }

        let code = generate_unique_code(&existing_codes);
        store.requests.push(PairingRequest {
            id: id.clone(),
            code: code.clone(),
            created_at: now.clone(),
            last_seen_at: now,
            meta,
        });

        self.write_pairing_file_locked(&path, &store.requests)?;
        lock.unlock()?;

        Ok(UpsertResult {
            code,
            created: true,
        })
    }

    /// Take the exclusive flock guarding one channel's approve-attempts
    /// snapshot. The lock lives on a dedicated sibling file that is never
    /// renamed over, so writers racing the atomic publish still serialize on
    /// the same inode.
    fn lock_approve_attempts(&self, channel: &str) -> Result<fs::File, PairingStoreError> {
        let lock_path = approve_attempts_lock_path(&self.base_dir, channel)?;
        if let Some(parent) = lock_path.parent() {
            fs::create_dir_all(parent)?;
        }
        let file = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&lock_path)?;
        file.lock()?;
        Ok(file)
    }

    /// Take the shared flock guarding one channel's approve-attempts
    /// snapshot for reading. Returns the held handle; the lock releases
    /// when it drops.
    fn lock_approve_attempts_shared(&self, channel: &str) -> Result<fs::File, PairingStoreError> {
        let lock_path = approve_attempts_lock_path(&self.base_dir, channel)?;
        if let Some(parent) = lock_path.parent() {
            fs::create_dir_all(parent)?;
        }
        let file = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&lock_path)?;
        file.lock_shared()?;
        Ok(file)
    }

    fn is_approve_rate_limited(&self, channel: &str) -> Result<bool, PairingStoreError> {
        let path = approve_attempts_path(&self.base_dir, channel)?;
        if !path.try_exists()? {
            return Ok(false);
        }
        // Shared flock so the read cannot interleave with a writer's publish.
        // The publish is atomic (rename), so a shared lock on the sibling
        // makes the observation all-or-nothing; without it a torn or stale
        // read fail-opens to "zero failures, not rate limited".
        let _shared = self.lock_approve_attempts_shared(channel)?;
        let data = read_approve_attempts_snapshot(&path)?;
        let now = now_secs();
        let cutoff = now.saturating_sub(PAIRING_APPROVE_RATE_WINDOW_SECS);
        let in_window = data.failed_at.iter().filter(|&&t| t >= cutoff).count();
        Ok(in_window >= PAIRING_APPROVE_RATE_LIMIT)
    }

    fn record_failed_approve(&self, channel: &str) -> Result<(), PairingStoreError> {
        let path = approve_attempts_path(&self.base_dir, channel)?;
        // Hold the sibling lock across the whole read-modify-publish: the
        // attempts snapshot is published by rename, so a lock on the data
        // file's own inode would not serialize writers against each other or
        // against the reader above.
        let lock = self.lock_approve_attempts(channel)?;

        // A damaged snapshot must never be silently replaced by a fresh
        // empty history: that would under-count failed approvals and let a
        // code-guessing client past the rate limit.
        let mut data = read_approve_attempts_snapshot(&path)?;

        let now = now_secs();
        data.failed_at.push(now);
        let cutoff = now.saturating_sub(PAIRING_APPROVE_RATE_WINDOW_SECS);
        data.failed_at.retain(|&t| t >= cutoff);

        let json = serde_json::to_string_pretty(&data)?;
        publish_snapshot_atomically(&path, json.as_bytes())?;
        lock.unlock()?;
        Ok(())
    }

    /// Return the approved request once access is active. Operator interfaces
    /// should use [`Self::approve_with_status`] to also report cleanup warnings.
    pub fn approve(
        &self,
        channel: &str,
        code: &str,
    ) -> Result<Option<PairingRequest>, PairingStoreError> {
        Ok(self
            .approve_with_status(channel, code)?
            .map(|(request, _)| request))
    }

    /// An error occurs before grant publication. Once committed, access is
    /// reported as a success even if the pending row could not be retired.
    pub fn approve_with_status(
        &self,
        channel: &str,
        code: &str,
    ) -> Result<Option<(PairingRequest, ApprovalStatus)>, PairingStoreError> {
        let code = code.trim().to_uppercase();
        if code.is_empty() {
            return Ok(None);
        }

        if self.is_approve_rate_limited(channel)? {
            return Err(PairingStoreError::ApproveRateLimited);
        }

        let path = pairing_path(&self.base_dir, channel)?;
        require_pairing_file(&path)?;

        let lock = self.lock_pairing(channel)?;

        // Another process may have spent the last attempt while we waited.
        // Hold pending through a miss's publication; nested locks always
        // go pending -> attempts, never the other way around.
        if self.is_approve_rate_limited(channel)? {
            return Err(PairingStoreError::ApproveRateLimited);
        }

        let (mut store, _parsed) = read_pairing_snapshot(&path)?;

        let now_secs = now_secs();
        store.requests.retain(|r| !is_expired(r, now_secs));

        let idx = store
            .requests
            .iter()
            .position(|r| r.code.to_uppercase() == code);

        let entry = match idx {
            Some(i) => store.requests.remove(i),
            None => {
                self.record_failed_approve(channel)?;
                lock.unlock()?;
                return Ok(None);
            }
        };

        // Publish the grant before the request is consumed. Removing the
        // pending row first meant a crash — or a failed grant publish — left
        // the sender approved nowhere and unapprovable without a fresh DM.
        // `add_allow_from` takes the allowFrom flock, never the pairing flock,
        // so this cannot deadlock against `list_pending` or `upsert_request`;
        // the pairing flock is held throughout to keep the remove and the
        // grant one critical section against concurrent approvers.
        let allow_from_unlock = self.add_allow_from(channel, &entry.id)?.unlock();
        let cleanup = self.write_pairing_file_locked(&path, &store.requests);
        let status = ApprovalStatus::after_grant(allow_from_unlock, cleanup, lock.unlock());
        Ok(Some((entry, status)))
    }

    /// Read the allowFrom list for a channel.
    ///
    /// Fails closed on a damaged file: a torn allowlist reports
    /// [`PairingStoreError::AllowFromDamaged`] instead of an empty list, so
    /// callers that deny on error (`is_sender_allowed`, the channel gates) can
    /// never mistake lost authorization state for "no senders approved".
    pub fn read_allow_from(&self, channel: &str) -> Result<Vec<String>, PairingStoreError> {
        let path = allow_from_path(&self.base_dir, channel)?;
        Ok(read_allow_from_snapshot(&path)?.allow_from)
    }

    /// Check if a sender is allowed (by id or username).
    pub fn is_sender_allowed(
        &self,
        channel: &str,
        id: &str,
        username: Option<&str>,
    ) -> Result<bool, PairingStoreError> {
        let allow = self.read_allow_from(channel)?;
        let id = id.trim();
        let id_ok = allow.iter().any(|e| e.trim() == id);
        if id_ok {
            return Ok(true);
        }
        if let Some(u) = username {
            let u = u.trim().to_lowercase();
            let u_norm = u.strip_prefix('@').unwrap_or(&u);
            if allow.iter().any(|e| {
                e.trim().to_lowercase() == u || e.trim().to_lowercase() == format!("@{}", u_norm)
            }) {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// Grant a sender on the channel allowlist.
    ///
    /// Return the held lock once the grant is published (or already present)
    /// so the caller can distinguish a failed unlock from a failed grant.
    /// A damaged allowlist must never be overwritten.
    fn add_allow_from(&self, channel: &str, entry: &str) -> Result<fs::File, PairingStoreError> {
        let entry = entry.trim();
        if entry.is_empty() {
            return Err(PairingStoreError::InvalidChannel("empty id".to_string()));
        }

        let path = allow_from_path(&self.base_dir, channel)?;
        let lock = self.lock_allow_from(channel)?;
        self.publish_allow_from_locked(&path, channel, entry)?;
        Ok(lock)
    }

    /// Read-modify-publish one allowlist grant. The caller must hold the
    /// channel's allowFrom flock for the whole call: the lock lives on a
    /// sibling file that is never renamed over, so writers racing the publish
    /// still serialize on the same inode.
    fn publish_allow_from_locked(
        &self,
        path: &Path,
        channel: &str,
        entry: &str,
    ) -> Result<(), PairingStoreError> {
        let mut store = read_allow_from_snapshot(path)?;

        // IRC already applied its own case mapping. Unicode lowercasing
        // would collapse distinct principals that the channel compares
        // exactly, leaving the second sender denied after a "successful" grant.
        let canonical_irc = match safe_channel_key(channel)?.as_str() {
            "darkirc" => entry.starts_with("darkirc:nick:"),
            "weechat" => entry.starts_with("nick:") || entry.starts_with("account:"),
            _ => false,
        };
        let present = if canonical_irc {
            store.allow_from.iter().any(|e| e == entry)
        } else {
            let normalized = entry.to_lowercase();
            store
                .allow_from
                .iter()
                .any(|e| e.to_lowercase() == normalized)
        };
        if present {
            return Ok(());
        }

        store.allow_from.push(entry.to_string());
        let json = serde_json::to_string_pretty(&store)?;
        publish_snapshot_atomically(path, json.as_bytes())
    }

    /// Take the exclusive flock guarding one channel's allowFrom snapshot.
    fn lock_allow_from(&self, channel: &str) -> Result<fs::File, PairingStoreError> {
        let lock_path = allow_from_lock_path(&self.base_dir, channel)?;
        if let Some(parent) = lock_path.parent() {
            fs::create_dir_all(parent)?;
        }
        let file = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&lock_path)?;
        file.lock()?;
        Ok(file)
    }

    /// Take the exclusive flock guarding one channel's pairing snapshot.
    ///
    /// The lock lives on a dedicated sibling file that is never renamed over,
    /// so every reader and writer of the snapshot — including ones racing a
    /// rename — serializes on the same inode.
    fn lock_pairing(&self, channel: &str) -> Result<fs::File, PairingStoreError> {
        let lock_path = pairing_lock_path(&self.base_dir, channel)?;
        if let Some(parent) = lock_path.parent() {
            fs::create_dir_all(parent)?;
        }
        let file = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&lock_path)?;
        file.lock()?;
        Ok(file)
    }

    /// Publish a new pairing snapshot atomically.
    ///
    /// The caller must hold the channel's pairing flock for the whole
    /// read-modify-write this belongs to.
    fn write_pairing_file_locked(
        &self,
        path: &Path,
        requests: &[PairingRequest],
    ) -> Result<(), PairingStoreError> {
        // The child test process dies at the first attempt to retire the
        // request. Reopening must show the prior snapshot AND the new grant.
        #[cfg(test)]
        if std::env::var_os("LUNARWING_TEST_CHILD_BASE_DIR").as_deref()
            == Some(self.base_dir.as_os_str())
        {
            std::process::exit(77);
        }
        let store = PairingStoreFile {
            version: 1,
            requests: requests.to_vec(),
        };
        let json = serde_json::to_string_pretty(&store)?;
        publish_snapshot_atomically(path, json.as_bytes())
    }
}

impl Default for PairingStore {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn test_safe_channel_key() {
        assert_eq!(safe_channel_key("xmpp").unwrap(), "xmpp");
        assert_eq!(safe_channel_key("XMPP").unwrap(), "xmpp");
        safe_channel_key("").unwrap_err();
    }

    #[test]
    fn test_random_code() {
        let c = random_code();
        assert_eq!(c.len(), PAIRING_CODE_LENGTH);
        assert!(c.chars().all(|c| PAIRING_ALPHABET.contains(&(c as u8))));
    }

    fn test_store() -> (PairingStore, TempDir) {
        let dir = TempDir::new().unwrap();
        let store = PairingStore::with_base_dir(dir.path().to_path_buf());
        (store, dir)
    }

    #[test]
    fn test_list_pending_empty() {
        let (store, _) = test_store();
        let requests = store.list_pending("xmpp").unwrap();
        assert!(requests.is_empty());
    }

    #[test]
    fn test_upsert_request_creates_new() {
        let (store, _) = test_store();
        let result = store
            .upsert_request("xmpp", "user123", Some(serde_json::json!({"chat_id": 456})))
            .unwrap();
        assert!(result.created);
        assert_eq!(result.code.len(), PAIRING_CODE_LENGTH);
        assert!(
            result
                .code
                .chars()
                .all(|c| PAIRING_ALPHABET.contains(&(c as u8)))
        );
    }

    #[test]
    fn test_upsert_request_updates_existing() {
        let (store, _) = test_store();
        let r1 = store.upsert_request("xmpp", "user123", None).unwrap();
        assert!(r1.created);
        let r2 = store
            .upsert_request("xmpp", "user123", Some(serde_json::json!({"x": 1})))
            .unwrap();
        assert!(!r2.created);
        assert_eq!(r1.code, r2.code);

        let pending = store.list_pending("xmpp").unwrap();
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0].id, "user123");
        assert_eq!(pending[0].meta, Some(serde_json::json!({"x": 1})));
    }

    #[test]
    fn test_approve_adds_to_allow_from() {
        let (store, _) = test_store();
        let r = store.upsert_request("xmpp", "user456", None).unwrap();
        assert!(r.created);

        let approved = store.approve("xmpp", &r.code).unwrap();
        assert!(approved.is_some());
        assert_eq!(approved.unwrap().id, "user456");

        let allow = store.read_allow_from("xmpp").unwrap();
        assert_eq!(allow, vec!["user456"]);
    }

    #[test]
    fn test_approving_second_sender_preserves_first_allow_from_entry() {
        let (store, _) = test_store();
        let first = store.upsert_request("xmpp", "user-a", None).unwrap();
        let second = store.upsert_request("xmpp", "user-b", None).unwrap();

        store.approve("xmpp", &first.code).unwrap().unwrap();
        store.approve("xmpp", &second.code).unwrap().unwrap();

        assert_eq!(
            store.read_allow_from("xmpp").unwrap(),
            vec!["user-a", "user-b"]
        );
    }

    #[test]
    fn canonical_irc_grants_require_the_exact_principal() {
        for (channel, prior, sender) in [
            ("darkirc", "darkirc:nick:Äda", "darkirc:nick:äda"),
            ("weechat", "nick:example:Äda", "nick:example:äda"),
            ("weechat", "account:example:Äda", "account:example:äda"),
            ("WeeChat", "NICK:EXAMPLE:ADA", "nick:example:ada"),
        ] {
            let (store, _dir) = test_store();
            store.add_allow_from(channel, prior).unwrap();
            assert!(!store.is_sender_allowed(channel, sender, None).unwrap());
            for _ in 0..2 {
                let req = store.upsert_request(channel, sender, None).unwrap();
                let (_, status) = store
                    .approve_with_status(channel, &req.code)
                    .unwrap()
                    .unwrap();
                assert_eq!(status, ApprovalStatus::Complete);
                assert!(store.is_sender_allowed(channel, sender, None).unwrap());
                assert_eq!(store.read_allow_from(channel).unwrap(), [prior, sender]);
                assert!(store.list_pending(channel).unwrap().is_empty());
            }
        }
    }

    #[test]
    fn test_duplicate_allow_from_entry_does_not_rewrite_file() {
        let (store, dir) = test_store();
        store.add_allow_from("xmpp", "user-a").unwrap();
        let path = allow_from_path(dir.path(), "xmpp").unwrap();
        let before_content = fs::read(&path).unwrap();
        let before_modified = fs::metadata(&path).unwrap().modified().unwrap();

        // Cross filesystems with coarse timestamp resolution while still
        // asserting the duplicate path performs no write at all.
        std::thread::sleep(std::time::Duration::from_millis(1_100));
        store.add_allow_from("xmpp", "USER-A").unwrap();

        assert_eq!(fs::read(&path).unwrap(), before_content);
        assert_eq!(
            fs::metadata(&path).unwrap().modified().unwrap(),
            before_modified
        );
    }

    #[test]
    fn test_legacy_username_entry_matches_by_username() {
        // Legacy compatibility contract (WI #184 design): an allowFrom entry
        // written as `@Alice` must keep authorizing a sender whose id is a
        // platform id and whose username is `alice`. Username matching is
        // case-insensitive and tolerates the `@` prefix on the stored entry.
        // These regressions pin today's file-store semantics so the
        // secrets-store migration preserves them (P2 finding on !1294).
        let (store, dir) = test_store();
        let path = allow_from_path(dir.path(), "xmpp").unwrap();
        fs::write(
            &path,
            serde_json::to_string_pretty(&AllowFromStoreFile {
                version: 1,
                allow_from: vec!["@Alice".to_string()],
            })
            .unwrap(),
        )
        .unwrap();

        assert!(
            store
                .is_sender_allowed("xmpp", "platform-id", Some("alice"))
                .unwrap()
        );
        assert!(
            store
                .is_sender_allowed("xmpp", "platform-id", Some("Alice"))
                .unwrap()
        );
        // The id itself never matches a username-only entry, and an unrelated
        // username must not be authorized by it.
        assert!(
            !store
                .is_sender_allowed("xmpp", "platform-id", None)
                .unwrap()
        );
        assert!(
            !store
                .is_sender_allowed("xmpp", "platform-id", Some("bob"))
                .unwrap()
        );
    }

    #[test]
    fn test_legacy_trimmed_id_entry_matches_exact_id() {
        // Legacy entries may carry surrounding whitespace; the id comparison
        // is exact on trimmed strings, never case-folded.
        let (store, dir) = test_store();
        let path = allow_from_path(dir.path(), "weechat").unwrap();
        fs::write(
            &path,
            serde_json::to_string_pretty(&AllowFromStoreFile {
                version: 1,
                allow_from: vec!["  nick:libera:alice  ".to_string()],
            })
            .unwrap(),
        )
        .unwrap();

        assert!(
            store
                .is_sender_allowed("weechat", "nick:libera:alice", None)
                .unwrap()
        );
        // Case differences and separator variants stay distinct principals.
        assert!(
            !store
                .is_sender_allowed("weechat", "nick:libera:alice_bob", None)
                .unwrap()
        );
        assert!(
            !store
                .is_sender_allowed("weechat", "nick:libera:alice-bob", None)
                .unwrap()
        );
    }

    #[test]
    fn test_concurrent_add_allow_from_preserves_all_grants() {
        // Regression for the wipe under concurrency: eight approvers taking
        // the file lock in turn must never observe a truncated allowlist.
        let (store, _dir) = test_store();
        let senders: Vec<String> = (0..8).map(|i| format!("user-{i}")).collect();

        std::thread::scope(|s| {
            for sender in &senders {
                let store = store.clone();
                let sender = sender.clone();
                s.spawn(move || {
                    store.add_allow_from("xmpp", &sender).unwrap();
                });
            }
        });

        let mut allow = store.read_allow_from("xmpp").unwrap();
        allow.sort();
        let mut expected = senders;
        expected.sort();
        assert_eq!(allow, expected, "every concurrent grant must survive");
    }

    /// Write a pairing file directly: one already-expired row and one live row,
    /// so `list_pending` always takes its prune-and-rewrite branch.
    fn seed_expired_and_live(dir: &TempDir, channel: &str, live_id: &str) {
        let path = pairing_path(dir.path(), channel).unwrap();
        let expired_at = chrono::DateTime::from_timestamp(
            now_secs().saturating_sub(PAIRING_PENDING_TTL_SECS + 60) as i64,
            0,
        )
        .unwrap()
        .to_rfc3339();
        let live_at = chrono::DateTime::from_timestamp(now_secs() as i64, 0)
            .unwrap()
            .to_rfc3339();
        fs::write(
            &path,
            serde_json::to_string_pretty(&PairingStoreFile {
                version: 1,
                requests: vec![
                    PairingRequest {
                        id: "expired-sender".to_string(),
                        code: "EXPIRED1".to_string(),
                        created_at: expired_at,
                        last_seen_at: live_at.clone(),
                        meta: None,
                    },
                    PairingRequest {
                        id: live_id.to_string(),
                        code: "LIVE0001".to_string(),
                        created_at: live_at.clone(),
                        last_seen_at: live_at,
                        meta: None,
                    },
                ],
            })
            .unwrap(),
        )
        .unwrap();
        // No list_pending call here: it would prune the expired row before the
        // concurrent phase and the prune-and-rewrite branch would never run.
        let seeded: PairingStoreFile =
            serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(seeded.requests.len(), 2, "seed must keep the expired row");
    }

    #[test]
    fn test_concurrent_list_pending_and_upsert_preserves_new_request() {
        // A DM arriving while the settings page polls the list must never be
        // dropped by the prune-and-rewrite: the whole read/prune/write is one
        // critical section under the same flock the writers take.
        for round in 0..25 {
            let (store, dir) = test_store();
            seed_expired_and_live(&dir, "xmpp", "live-sender");

            let store_a = store.clone();
            let store_b = store.clone();
            std::thread::scope(|s| {
                s.spawn(move || store_a.upsert_request("xmpp", "new-sender", None).unwrap());
                s.spawn(move || {
                    store_b.list_pending("xmpp").unwrap();
                });
            });

            let ids: Vec<String> = store
                .list_pending("xmpp")
                .unwrap()
                .into_iter()
                .map(|r| r.id)
                .collect();
            assert!(
                ids.contains(&"new-sender".to_string()),
                "round {round}: concurrent upsert lost, pending = {ids:?}"
            );
            assert!(
                ids.contains(&"live-sender".to_string()),
                "round {round}: live request lost, pending = {ids:?}"
            );
            assert!(
                !ids.contains(&"expired-sender".to_string()),
                "round {round}: expired request survived, pending = {ids:?}"
            );
        }
    }

    #[test]
    fn test_concurrent_list_pending_and_approve_keeps_removal() {
        // Listing must not resurrect a row a concurrent approve removed, and
        // the approved sender must never reappear in the pending list.
        for round in 0..25 {
            let (store, dir) = test_store();
            seed_expired_and_live(&dir, "xmpp", "live-sender");

            let store_a = store.clone();
            let store_b = store.clone();
            std::thread::scope(|s| {
                s.spawn(move || {
                    store_a.approve("xmpp", "LIVE0001").unwrap().unwrap();
                });
                s.spawn(move || {
                    store_b.list_pending("xmpp").unwrap();
                });
            });

            let ids: Vec<String> = store
                .list_pending("xmpp")
                .unwrap()
                .into_iter()
                .map(|r| r.id)
                .collect();
            assert!(
                ids.is_empty(),
                "round {round}: approved request resurrected, pending = {ids:?}"
            );
            assert_eq!(store.read_allow_from("xmpp").unwrap(), vec!["live-sender"]);
        }
    }

    #[test]
    fn test_list_pending_never_creates_pairing_file() {
        // Polling an empty channel must stay read-only on disk.
        let (store, dir) = test_store();
        assert!(store.list_pending("xmpp").unwrap().is_empty());
        assert!(!pairing_path(dir.path(), "xmpp").unwrap().exists());
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 0);
    }

    #[cfg(unix)]
    #[test]
    fn test_list_pending_propagates_lookup_failure() {
        // A non-directory parent makes metadata fail even for privileged CI.
        let file = tempfile::NamedTempFile::new().unwrap();
        let store = PairingStore::with_base_dir(file.path().to_owned());
        assert!(matches!(
            store.list_pending("xmpp"),
            Err(PairingStoreError::Io(err)) if err.kind() == std::io::ErrorKind::NotADirectory
        ));
    }

    #[test]
    fn test_list_pending_does_not_rewrite_without_expired_rows() {
        let (store, dir) = test_store();
        let meta = serde_json::json!({"name": "Renée"});
        store
            .upsert_request("xmpp", "user123", Some(meta.clone()))
            .unwrap();
        let path = pairing_path(dir.path(), "xmpp").unwrap();
        let before = fs::read(&path).unwrap();
        #[cfg(unix)]
        let original = fs::File::open(&path).unwrap();

        let pending = store.list_pending("xmpp").unwrap();
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0].meta.as_ref(), Some(&meta));
        assert_eq!(fs::read(&path).unwrap(), before);
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            assert_eq!(
                original.metadata().unwrap().ino(),
                fs::metadata(path).unwrap().ino()
            );
        }
    }

    /// Legacy partial writes, including the first byte of `é` in metadata.
    /// A failed parse and a legitimately empty list both yield zero rows.
    const TORN_SNAPSHOTS: [&[u8]; 4] = [
        b"",
        br#"{"version": 1, "requests": ["#,
        br#"{"version":1,"requests":[{"id":"user1","code":"ABCD1234","created_at":"#,
        b"{\"version\":1,\"requests\":[{\"id\":\"user1\",\"code\":\"ABCD1234\",\"meta\":{\"name\":\"\xc3",
    ];

    #[test]
    fn test_list_pending_heals_torn_snapshot() {
        for torn in TORN_SNAPSHOTS {
            let (store, dir) = test_store();
            let path = pairing_path(dir.path(), "xmpp").unwrap();
            fs::write(&path, torn).unwrap();

            assert!(
                store.list_pending("xmpp").unwrap().is_empty(),
                "torn snapshot must read as empty: {torn:?}"
            );

            let healed = fs::read_to_string(&path).unwrap();
            serde_json::from_str::<PairingStoreFile>(&healed)
                .unwrap_or_else(|e| panic!("torn snapshot {torn:?} not healed: {e}"));
        }
    }

    #[test]
    fn test_upsert_over_torn_snapshot_keeps_new_request() {
        for torn in TORN_SNAPSHOTS {
            let (store, dir) = test_store();
            let path = pairing_path(dir.path(), "xmpp").unwrap();
            fs::write(&path, torn).unwrap();

            let result = store.upsert_request("xmpp", "user123", None).unwrap();
            assert!(
                result.created,
                "torn snapshot {torn:?} must not swallow the upsert"
            );

            let pending = store.list_pending("xmpp").unwrap();
            assert_eq!(
                pending.iter().map(|r| r.id.as_str()).collect::<Vec<_>>(),
                vec!["user123"],
                "torn snapshot {torn:?} must not erase the new request"
            );
        }
    }

    #[test]
    fn test_approve_over_torn_snapshot_fails_closed() {
        for torn in TORN_SNAPSHOTS {
            let (store, dir) = test_store();
            let path = pairing_path(dir.path(), "xmpp").unwrap();
            fs::write(&path, torn).unwrap();

            assert!(store.approve("xmpp", "ABCD1234").unwrap().is_none());
            assert!(store.read_allow_from("xmpp").unwrap().is_empty());
        }
    }

    #[test]
    fn test_invalid_snapshot_warning_omits_request_values() {
        let (store, dir) = test_store();
        let path = pairing_path(dir.path(), "xmpp").unwrap();
        fs::write(path, r#"{"version":1,"requests":["private-marker"]}"#).unwrap();
        let log = tempfile::NamedTempFile::new().unwrap();
        let subscriber = tracing_subscriber::fmt()
            .with_ansi(false)
            .with_writer(log.reopen().unwrap())
            .finish();
        tracing::subscriber::with_default(subscriber, || {
            assert!(store.list_pending("xmpp").unwrap().is_empty());
        });
        let warning = fs::read_to_string(log.path()).unwrap();
        assert!(warning.contains("invalid pairing snapshot"));
        assert!(warning.contains("category=Data"));
        assert!(!warning.contains("private-marker"));
    }

    #[test]
    fn test_write_leaves_no_temp_files_behind() {
        let (store, dir) = test_store();
        store.upsert_request("xmpp", "user123", None).unwrap();
        store.add_allow_from("xmpp", "user123").unwrap();

        let names: Vec<String> = fs::read_dir(dir.path())
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert!(
            names
                .iter()
                .all(|n| n.ends_with(".json") || n.ends_with(".json.lock")),
            "atomic write left stray files: {names:?}"
        );
        // The allowlist publish must land on the published name, not on a
        // sibling the rename never replaced.
        assert!(names.iter().any(|n| n == "xmpp-allowFrom.json"));
        assert!(names.iter().any(|n| n == "xmpp-allowFrom.json.lock"));
    }

    /// Damaged allowlists, including a legacy write that stopped inside the
    /// first byte of `é`. None of these may read as a legitimately empty list.
    const TORN_ALLOWLISTS: [&[u8]; 5] = [
        b"",
        br#"{"version": 1, "allowFrom": ["#,
        br#"{"version":1,"allowFrom":["alice","bob""#,
        b"{\"version\":1,\"allowFrom\":[\"caf\xc3",
        br#"{"version":1,"allowFrom":"private-marker"}"#,
    ];

    #[test]
    fn test_read_allow_from_reports_damage_instead_of_empty() {
        // WI#1177: a torn allowlist used to deserialize through
        // `unwrap_or(empty)` and read as "no senders approved", which is
        // indistinguishable from a legitimately empty allowlist.
        for torn in TORN_ALLOWLISTS {
            let (store, dir) = test_store();
            let path = allow_from_path(dir.path(), "xmpp").unwrap();
            fs::write(&path, torn).unwrap();

            assert!(
                matches!(
                    store.read_allow_from("xmpp"),
                    Err(PairingStoreError::AllowFromDamaged)
                ),
                "torn allowlist {torn:?} must not read as an empty allowlist"
            );
            // Callers that gate on `Ok(false)` (the Signal/XMPP/wasm DM gates)
            // deny on this error, so damage must surface as an error and never
            // as an empty list they would read as "no senders approved".
            assert!(
                matches!(
                    store.is_sender_allowed("xmpp", "alice", None),
                    Err(PairingStoreError::AllowFromDamaged)
                ),
                "torn allowlist {torn:?} must fail closed"
            );
        }
    }

    #[test]
    fn test_read_allow_from_accepts_valid_empty_and_missing() {
        let (store, dir) = test_store();
        // Missing file: no allowlist has ever been written.
        assert!(store.read_allow_from("xmpp").unwrap().is_empty());

        let path = allow_from_path(dir.path(), "xmpp").unwrap();
        fs::write(&path, br#"{"version":1,"allowFrom":[]}"#).unwrap();
        assert!(
            store.read_allow_from("xmpp").unwrap().is_empty(),
            "a legitimately empty allowlist must stay distinguishable from damage"
        );
    }

    #[test]
    fn test_add_allow_from_refuses_to_overwrite_damaged_list() {
        // The torn bytes are the only copy of the prior grants; overwriting
        // them with a one-entry list erased every other approved sender.
        for torn in TORN_ALLOWLISTS {
            let (store, dir) = test_store();
            let path = allow_from_path(dir.path(), "xmpp").unwrap();
            fs::write(&path, torn).unwrap();

            assert!(
                matches!(
                    store.add_allow_from("xmpp", "erin"),
                    Err(PairingStoreError::AllowFromDamaged)
                ),
                "torn allowlist {torn:?} must not be overwritten"
            );
            assert_eq!(
                fs::read(&path).unwrap(),
                torn,
                "damaged allowlist bytes must survive a refused grant"
            );
        }
    }

    #[test]
    fn test_approve_over_damaged_allowlist_keeps_request_recoverable() {
        for damaged in TORN_ALLOWLISTS {
            let (store, dir) = test_store();
            store.add_allow_from("xmpp", "prior").unwrap();
            let path = allow_from_path(dir.path(), "xmpp").unwrap();
            let backup = fs::read(&path).unwrap();
            let req = store.upsert_request("xmpp", "new-sender", None).unwrap();
            fs::write(&path, damaged).unwrap();

            let log = tempfile::NamedTempFile::new().unwrap();
            let subscriber = tracing_subscriber::fmt()
                .with_ansi(false)
                .with_writer(log.reopen().unwrap())
                .finish();
            tracing::subscriber::with_default(subscriber, || {
                for _ in 0..2 {
                    assert!(matches!(
                        store.approve("xmpp", &req.code),
                        Err(PairingStoreError::AllowFromDamaged)
                    ));
                }
            });
            let warning = fs::read_to_string(log.path()).unwrap();
            let recovery = PairingStoreError::AllowFromDamaged.to_string();
            assert!(warning.contains(&recovery));
            assert!(recovery.contains("preserve the damaged file"));
            assert!(recovery.contains("restore a verified snapshot"));
            assert!(recovery.contains("retry an unexpired code"));
            assert!(!warning.contains("consumed"));
            assert!(!warning.contains("private-marker"));
            assert!(!warning.contains("new-sender"));
            assert!(!warning.contains(&req.code));
            assert!(fs::read(&path).unwrap() == damaged);

            let reopened = PairingStore::with_base_dir(dir.path().to_owned());
            assert!(reopened.list_pending("xmpp").unwrap()[0].code == req.code);
            fs::write(&path, backup).unwrap();
            reopened.approve("xmpp", &req.code).unwrap().unwrap();
            assert_eq!(
                reopened.read_allow_from("xmpp").unwrap(),
                ["prior", "new-sender"]
            );
            assert!(reopened.list_pending("xmpp").unwrap().is_empty());
            assert!(!approve_attempts_path(dir.path(), "xmpp").unwrap().exists());
        }
    }

    #[test]
    fn test_unlock_failures_cannot_undo_a_grant_or_mask_pending_cleanup() {
        let failure = || std::io::Error::other("unlock failed");
        for status in [
            ApprovalStatus::after_grant(Err(failure()), Ok(()), Ok(())),
            ApprovalStatus::after_grant(Ok(()), Ok(()), Err(failure())),
        ] {
            assert_eq!(status, ApprovalStatus::UnlockFailed);
            assert!(status.message().contains("access is active"));
            assert!(status.message().contains("Do not retry"));
        }
        let status = ApprovalStatus::after_grant(Err(failure()), Err(failure().into()), Ok(()));
        assert_eq!(status, ApprovalStatus::PendingCleanupFailed);
        assert!(status.message().contains("Retry the same code"));
    }

    #[test]
    fn test_allow_from_publish_preserves_open_reader() {
        use std::io::Read;

        let (store, dir) = test_store();
        store.add_allow_from("xmpp", "prior").unwrap();
        let path = allow_from_path(dir.path(), "xmpp").unwrap();
        let before = fs::read(&path).unwrap();
        let mut reader = fs::File::open(&path).unwrap();
        let req = store.upsert_request("xmpp", "next", None).unwrap();
        store.approve("xmpp", &req.code).unwrap().unwrap();

        // An in-place rewrite changes the bytes even on a previously opened
        // descriptor. A new open alone cannot distinguish it from a rename.
        let mut retained = Vec::new();
        reader.read_to_end(&mut retained).unwrap();
        assert_eq!(retained, before);
        assert_eq!(store.read_allow_from("xmpp").unwrap(), ["prior", "next"]);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn test_approve_interrupted_snapshot_writes() {
        use nix::sys::resource::{Resource, setrlimit};
        use nix::sys::signal::{SigSet, Signal};

        // RLIMIT_FSIZE is process-wide. Confine it to one child and block
        // SIGXFSZ there so write_all returns EFBIG on the real publish path.
        const LIMIT: &str = "WI1177_CHILD_FILE_LIMIT";
        const IRC: &str = "WI1177_CHILD_IRC";
        let principals = |irc| {
            if irc {
                ("weechat", "nick:example:Äda", "nick:example:äda")
            } else {
                ("xmpp", "previous-sender", "approved-sender")
            }
        };
        if let Ok(limit) = std::env::var(LIMIT) {
            let (channel, _, sender) = principals(std::env::var_os(IRC).is_some());
            let limit = limit.parse().unwrap();
            let store = PairingStore::with_base_dir(std::env::current_dir().unwrap());
            let req = store
                .list_pending(channel)
                .unwrap()
                .into_iter()
                .find(|r| r.id == sender)
                .unwrap();
            let mut signals = SigSet::empty();
            signals.add(Signal::SIGXFSZ);
            signals.thread_block().unwrap();
            setrlimit(Resource::RLIMIT_FSIZE, limit, limit).unwrap();

            let result = store.approve_with_status(channel, &req.code);
            if limit == 512 {
                assert!(matches!(
                    result,
                    Ok(Some((_, ApprovalStatus::PendingCleanupFailed)))
                ));
            } else {
                // NamedTempFile wraps the OS error with its path.
                assert!(matches!(
                    result,
                    Err(PairingStoreError::Io(e)) if e.kind() == std::io::ErrorKind::FileTooLarge
                ));
            }
            return;
        }

        // The first four limits interrupt the grant; at 512 bytes the grant
        // fits but the remaining pending row forces the second write to fail.
        for (limit, irc) in [
            (0, false),
            (10, false),
            (40, false),
            (70, false),
            (512, false),
            (512, true),
        ] {
            let (channel, prior, sender) = principals(irc);
            let (store, dir) = test_store();
            store.add_allow_from(channel, prior).unwrap();
            let req = store.upsert_request(channel, sender, None).unwrap();
            let meta = serde_json::json!({"padding": "x".repeat(4096)});
            let other = store.upsert_request(channel, "other", Some(meta)).unwrap();
            let allow = allow_from_path(dir.path(), channel).unwrap();
            let pending = pairing_path(dir.path(), channel).unwrap();
            let attempts = approve_attempts_path(dir.path(), channel).unwrap();
            let old_allow = fs::read(&allow).unwrap();
            let old_pending = fs::read(&pending).unwrap();
            let child = std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "pairing::store::tests::test_approve_interrupted_snapshot_writes",
                ])
                .env_clear()
                .current_dir(dir.path())
                .envs(irc.then_some((IRC, "1")))
                .env(LIMIT, limit.to_string())
                .output()
                .unwrap();
            assert!(child.status.success(), "child failed at {limit} bytes");

            let reopened = PairingStore::with_base_dir(dir.path().to_owned());
            assert!(fs::read(&pending).unwrap() == old_pending);
            assert!(!attempts.exists());
            assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 4);
            assert_eq!(
                reopened.is_sender_allowed(channel, sender, None).unwrap(),
                limit == 512
            );
            if limit != 512 {
                assert_eq!(fs::read(&allow).unwrap(), old_allow);
            }

            let (_, status) = reopened
                .approve_with_status(channel, &req.code)
                .unwrap()
                .unwrap();
            assert_eq!(status, ApprovalStatus::Complete);
            assert_eq!(reopened.read_allow_from(channel).unwrap(), [prior, sender]);
            let remaining = reopened.list_pending(channel).unwrap();
            assert_eq!(remaining.len(), 1);
            assert!(remaining[0].code == other.code);
            assert!(!attempts.exists());
        }
    }

    #[test]
    fn test_allow_from_is_never_observed_torn_by_unlocked_reader() {
        // The old in-place `set_len(0)` + `write_all` window was observable by
        // any reader that takes no lock. Publishing through a rename means an
        // unlocked reader only ever sees a complete allowlist.
        let (store, dir) = test_store();
        // Every distinct entry must survive the concurrent rewrites.
        const ENTRIES: usize = 64;
        store.add_allow_from("xmpp", "user-a").unwrap();
        store.add_allow_from("xmpp", "user-b").unwrap();
        let path = allow_from_path(dir.path(), "xmpp").unwrap();

        let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let reader_stop = stop.clone();
        let reader_path = path.clone();
        let reader = std::thread::spawn(move || {
            let mut observed = 0u32;
            while !reader_stop.load(std::sync::atomic::Ordering::Relaxed) {
                if let Ok(content) = fs::read(&reader_path) {
                    if let Err(e) = serde_json::from_slice::<AllowFromStoreFile>(&content) {
                        return Err(format!("observed torn allowlist ({e}): {content:?}"));
                    }
                    observed += 1;
                }
            }
            Ok(observed)
        });

        for i in 0..200 {
            let entry = format!("user-{}", i % ENTRIES);
            store.add_allow_from("xmpp", &entry).unwrap();
        }

        stop.store(true, std::sync::atomic::Ordering::Relaxed);
        let observed = reader.join().unwrap().expect("allowlist was observed torn");
        assert!(observed > 0, "reader thread never read the allowlist");
        assert_eq!(store.read_allow_from("xmpp").unwrap().len(), ENTRIES + 2);
    }

    #[cfg(unix)]
    #[test]
    fn test_allow_from_file_is_owner_only() {
        use std::os::unix::fs::PermissionsExt;
        let (store, dir) = test_store();
        store.add_allow_from("xmpp", "alice").unwrap();

        let mode = fs::metadata(allow_from_path(dir.path(), "xmpp").unwrap())
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o600, "allowlist must stay owner-only");
    }

    #[test]
    fn test_read_allow_from_never_creates_files() {
        // The read path stays read-only on disk: gating a DM must not create a
        // lock file or an allowlist for a channel nobody has paired with.
        let (store, dir) = test_store();
        assert!(store.read_allow_from("xmpp").unwrap().is_empty());
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 0);
    }

    #[test]
    fn test_snapshot_is_never_observed_torn_by_unlocked_reader() {
        // The in-place set_len(0) + write_all window is observable by any
        // reader that does not take the lock. Publishing through a rename
        // means an unlocked reader only ever sees a complete snapshot.
        let (store, dir) = test_store();
        store.upsert_request("xmpp", "user-a", None).unwrap();
        store.upsert_request("xmpp", "user-b", None).unwrap();
        let path = pairing_path(dir.path(), "xmpp").unwrap();

        let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let reader_stop = stop.clone();
        let reader_path = path.clone();
        let reader = std::thread::spawn(move || {
            let mut observed = 0u32;
            while !reader_stop.load(std::sync::atomic::Ordering::Relaxed) {
                if let Ok(content) = fs::read_to_string(&reader_path) {
                    if let Err(e) = serde_json::from_str::<PairingStoreFile>(&content) {
                        return Err(format!("observed torn snapshot ({e}): {content:?}"));
                    }
                    observed += 1;
                }
            }
            Ok(observed)
        });

        // Existing ids take the update branch, so every iteration rewrites the
        // snapshot without ever hitting PAIRING_PENDING_MAX.
        for i in 0..100 {
            let id = if i % 2 == 0 { "user-a" } else { "user-b" };
            store.upsert_request("xmpp", id, None).unwrap();
        }

        stop.store(true, std::sync::atomic::Ordering::Relaxed);
        let observed = reader.join().unwrap().expect("snapshot was observed torn");
        assert!(observed > 0, "reader thread never read the snapshot");
        assert_eq!(store.list_pending("xmpp").unwrap().len(), 2);
    }

    #[test]
    fn test_weechat_pairing_request_approval_flow() {
        let (store, _) = test_store();
        assert!(!store.is_sender_allowed("weechat", "alice", None).unwrap());

        let first = store
            .upsert_request(
                "weechat",
                "alice",
                Some(serde_json::json!({"buffer": "irc.libera.alice"})),
            )
            .unwrap();
        assert!(first.created, "first request should trigger instructions");

        let repeated = store.upsert_request("weechat", "alice", None).unwrap();
        assert!(
            !repeated.created,
            "repeat request must not resend instructions"
        );
        assert_eq!(repeated.code, first.code);

        let approved = store.approve("weechat", &first.code).unwrap().unwrap();
        assert_eq!(approved.id, "alice");
        assert!(store.list_pending("weechat").unwrap().is_empty());
        assert!(store.is_sender_allowed("weechat", "alice", None).unwrap());
    }

    #[test]
    fn test_approve_case_insensitive_code() {
        let (store, _) = test_store();
        let r = store.upsert_request("xmpp", "user789", None).unwrap();
        let code_lower = r.code.to_lowercase();
        let approved = store.approve("xmpp", &code_lower).unwrap();
        assert!(approved.is_some());
    }

    #[test]
    fn test_approve_invalid_code_returns_none() {
        let (store, _) = test_store();
        store.upsert_request("xmpp", "user123", None).unwrap();
        let approved = store.approve("xmpp", "BADCODE1").unwrap();
        assert!(approved.is_none());
    }

    #[test]
    fn test_approve_grant_failure_keeps_request_pending_and_code_valid() {
        // An allowlist write that fails must not consume the code: the sender
        // stays unapproved and the request stays pending so a retry can finish.
        let (store, dir) = test_store();
        let dave = store.upsert_request("xmpp", "dave", None).unwrap();
        store.upsert_request("xmpp", "erin", None).unwrap();

        // A directory at the allowlist path makes the locked open fail.
        fs::create_dir(allow_from_path(dir.path(), "xmpp").unwrap()).unwrap();
        let err = store.approve("xmpp", &dave.code).unwrap_err();
        assert!(matches!(err, PairingStoreError::Io(_)), "got {err:?}");

        fs::remove_dir(allow_from_path(dir.path(), "xmpp").unwrap()).unwrap();

        let ids: Vec<String> = store
            .list_pending("xmpp")
            .unwrap()
            .into_iter()
            .map(|r| r.id)
            .collect();
        assert_eq!(
            ids,
            vec!["dave", "erin"],
            "request must survive a failed grant"
        );
        assert!(store.read_allow_from("xmpp").unwrap().is_empty());
        assert!(
            !approve_attempts_path(dir.path(), "xmpp").unwrap().exists(),
            "a failed grant must not spend a rate-limit slot"
        );

        // The same code still works once the allowlist is writable again.
        let approved = store.approve("xmpp", &dave.code).unwrap().unwrap();
        assert_eq!(approved.id, "dave");
        assert_eq!(store.read_allow_from("xmpp").unwrap(), vec!["dave"]);
        assert_eq!(store.list_pending("xmpp").unwrap().len(), 1);
    }

    #[test]
    fn test_approve_retry_after_lost_cleanup_is_idempotent_and_free() {
        // The post-crash state: the sender already reached allowFrom but the
        // pending request was never retired. Retrying the same code must finish
        // the cleanup, keep exactly one grant and spend no rate-limit slot.
        let (store, dir) = test_store();
        store.add_allow_from("xmpp", "carol").unwrap();
        store.add_allow_from("xmpp", "dave").unwrap();
        let dave = store.upsert_request("xmpp", "dave", None).unwrap();
        store.upsert_request("xmpp", "erin", None).unwrap();

        let approved = store.approve("xmpp", &dave.code).unwrap().unwrap();
        assert_eq!(approved.id, "dave");
        assert_eq!(
            store.read_allow_from("xmpp").unwrap(),
            vec!["carol", "dave"]
        );

        let ids: Vec<String> = store
            .list_pending("xmpp")
            .unwrap()
            .into_iter()
            .map(|r| r.id)
            .collect();
        assert_eq!(ids, vec!["erin"], "only the approved row is retired");
        assert!(
            !approve_attempts_path(dir.path(), "xmpp").unwrap().exists(),
            "a consumed-and-found code must never be charged a failed attempt"
        );
    }

    #[test]
    fn test_approve_unknown_code_still_spends_a_slot() {
        // Guard against over-correcting: a code that matches no pending request
        // is still a failed attempt.
        let (store, dir) = test_store();
        store.upsert_request("xmpp", "dave", None).unwrap();
        assert!(store.approve("xmpp", "WRONG01").unwrap().is_none());
        let path = approve_attempts_path(dir.path(), "xmpp").unwrap();
        let data: ApproveAttemptsFile =
            serde_json::from_str(&fs::read_to_string(path).unwrap()).unwrap();
        assert_eq!(data.failed_at.len(), 1);
    }

    /// Child half of `test_process_exit_between_grant_and_cleanup_recovers_on_retry`.
    ///
    /// Inert unless the parent passes the fixture directory, so an ordinary
    /// test run stays quiet. The parent re-executes the test binary with
    /// `--exact` on this name, which makes the crash seam live.
    #[test]
    fn child_approve_exits_after_grant() {
        let Some(dir) = std::env::var_os("LUNARWING_TEST_CHILD_BASE_DIR") else {
            return;
        };
        let store = PairingStore::with_base_dir(PathBuf::from(dir));
        let code = store
            .list_pending("xmpp")
            .unwrap()
            .into_iter()
            .find(|r| r.id == "dave")
            .expect("dave must be pending")
            .code;
        let _ = store.approve("xmpp", &code);
        unreachable!("approve must have exited the process at the crash seam");
    }

    #[test]
    fn test_process_exit_between_grant_and_cleanup_recovers_on_retry() {
        // A real process death in the window between the durable allowlist
        // grant and the pending-request cleanup. The old consume-then-grant
        // order lost both the code and the approval here.
        let (store, dir) = test_store();
        store.add_allow_from("xmpp", "carol").unwrap();
        let dave = store.upsert_request("xmpp", "dave", None).unwrap();
        store.upsert_request("xmpp", "erin", None).unwrap();
        let snapshot = pairing_path(dir.path(), "xmpp").unwrap();
        let before = fs::read(&snapshot).unwrap();

        let status = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "pairing::store::tests::child_approve_exits_after_grant",
            ])
            .env_clear()
            .env("LUNARWING_TEST_CHILD_BASE_DIR", dir.path())
            .status()
            .unwrap();
        assert_eq!(
            status.code(),
            Some(77),
            "child must die at the grant/cleanup boundary"
        );

        // Reopen the store the way a restarted daemon would.
        assert_eq!(fs::read(snapshot).unwrap(), before);
        let reopened = PairingStore::with_base_dir(dir.path().to_path_buf());
        let allow = reopened.read_allow_from("xmpp").unwrap();
        assert_eq!(allow, vec!["carol", "dave"], "grant must survive the crash");

        let pending = reopened.list_pending("xmpp").unwrap();
        assert_eq!(pending.len(), 2, "no request may be consumed by the crash");

        let code = pending
            .iter()
            .find(|r| r.id == "dave")
            .expect("dave must still be pending")
            .code
            .clone();
        assert_eq!(code, dave.code);
        let approved = reopened
            .approve("xmpp", &code)
            .unwrap()
            .expect("retrying the same code must complete");
        assert_eq!(approved.id, "dave");

        assert_eq!(
            reopened.read_allow_from("xmpp").unwrap(),
            vec!["carol", "dave"]
        );
        let ids: Vec<String> = reopened
            .list_pending("xmpp")
            .unwrap()
            .into_iter()
            .map(|r| r.id)
            .collect();
        assert_eq!(ids, vec!["erin"]);
        assert!(
            !approve_attempts_path(dir.path(), "xmpp").unwrap().exists(),
            "the crash retry must not spend a rate-limit slot"
        );
    }

    #[test]
    fn test_approve_rate_limited_after_many_failures() {
        let (store, _) = test_store();
        store.upsert_request("xmpp", "user123", None).unwrap();
        for _ in 0..PAIRING_APPROVE_RATE_LIMIT {
            let _ = store.approve("xmpp", "WRONG01");
        }
        let err = store.approve("xmpp", "WRONG02").unwrap_err();
        assert!(matches!(err, PairingStoreError::ApproveRateLimited));
    }

    #[test]
    fn damaged_attempts_never_log_contents_or_paths() {
        let (store, dir) = test_store();
        let path = approve_attempts_path(dir.path(), "xmpp").unwrap();
        let log = tempfile::NamedTempFile::new().unwrap();
        let subscriber = tracing_subscriber::fmt()
            .with_ansi(false)
            .with_writer(log.reopen().unwrap())
            .finish();
        tracing::subscriber::with_default(subscriber, || {
            for bytes in [br#"{"failed_at":["private-marker"]}"#.as_slice(), b"\xff"] {
                fs::write(&path, bytes).unwrap();
                assert!(matches!(
                    store.approve("xmpp", "wrong"),
                    Err(PairingStoreError::ApproveAttemptsDamaged)
                ));
                assert!(matches!(
                    store.record_failed_approve("xmpp"),
                    Err(PairingStoreError::ApproveAttemptsDamaged)
                ));
                assert_eq!(fs::read(&path).unwrap(), bytes);
            }
        });
        let warning = fs::read_to_string(log.path()).unwrap();
        assert!(warning.contains("category=Data"));
        assert!(!warning.contains("private-marker"));
        assert!(!warning.contains(path.to_str().unwrap()));
    }

    #[test]
    fn concurrent_approvals_share_the_last_available_attempt() {
        let (store, dir) = test_store();
        store.upsert_request("xmpp", "user123", None).unwrap();
        for _ in 1..PAIRING_APPROVE_RATE_LIMIT {
            assert!(store.approve("xmpp", "wrong").unwrap().is_none());
        }
        let start = std::sync::Arc::new(std::sync::Barrier::new(2));
        let workers = [0, 1].map(|_| {
            let store = PairingStore::with_base_dir(dir.path().to_owned());
            let start = start.clone();
            std::thread::spawn(move || {
                start.wait();
                match store.approve_with_status("xmpp", "wrong") {
                    Ok(None) => 1,
                    Err(PairingStoreError::ApproveRateLimited) => 0,
                    other => panic!("unexpected approval result: {other:?}"),
                }
            })
        });
        assert_eq!(
            workers
                .into_iter()
                .map(|h| h.join().unwrap())
                .sum::<usize>(),
            1
        );
        let path = approve_attempts_path(dir.path(), "xmpp").unwrap();
        assert_eq!(
            read_approve_attempts_snapshot(&path)
                .unwrap()
                .failed_at
                .len(),
            PAIRING_APPROVE_RATE_LIMIT
        );
        assert!(store.read_allow_from("xmpp").unwrap().is_empty());
    }

    #[test]
    fn test_concurrent_failed_approvals_are_all_accounted() {
        // The attempts file must record every failure: writers serialize on
        // the sibling lock and publish atomically, so no entry may be lost
        // even with the check and the increment in separate operations.
        let (store, dir) = test_store();
        store.upsert_request("xmpp", "user123", None).unwrap();
        const WORKERS: usize = 4;
        const FAILURES: usize = 25;
        let mut handles = Vec::new();
        for _ in 0..WORKERS {
            let store = std::sync::Arc::new(PairingStore::with_base_dir(dir.path().to_path_buf()));
            handles.push(std::thread::spawn(move || {
                for _ in 0..FAILURES {
                    // record_failed_approve directly: the per-window rate
                    // limit would otherwise stop recording before every
                    // worker gets to write.
                    store.record_failed_approve("xmpp").unwrap();
                }
            }));
        }
        for h in handles {
            h.join().unwrap();
        }
        let path = approve_attempts_path(dir.path(), "xmpp").unwrap();
        let data: ApproveAttemptsFile =
            serde_json::from_str(&fs::read_to_string(path).unwrap()).unwrap();
        assert_eq!(
            data.failed_at.len(),
            WORKERS * FAILURES,
            "every failed approval must be persisted, none clobbered"
        );
        // Reopened store must see the committed count, not file contents alone.
        let reopened = PairingStore::with_base_dir(dir.path().to_path_buf());
        assert!(reopened.is_approve_rate_limited("xmpp").unwrap());
    }

    #[test]
    fn test_rate_limit_reader_never_observes_torn_attempts_file() {
        // The reader takes the shared flock; even a fully unlocked observer
        // must never see a torn snapshot because publication is a rename.
        // A torn read used to fail open to "zero failures".
        let (store, dir) = test_store();
        store.upsert_request("xmpp", "user123", None).unwrap();
        store.record_failed_approve("xmpp").unwrap();
        let path = approve_attempts_path(dir.path(), "xmpp").unwrap();

        let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let reader_stop = stop.clone();
        let reader_path = path.clone();
        let reader = std::thread::spawn(move || {
            let mut observed = 0u32;
            while !reader_stop.load(std::sync::atomic::Ordering::Relaxed) {
                if let Ok(content) = fs::read_to_string(&reader_path) {
                    if let Err(e) = serde_json::from_str::<ApproveAttemptsFile>(&content) {
                        return Err(format!("observed torn attempts file ({e}): {content:?}"));
                    }
                    observed += 1;
                }
            }
            Ok(observed)
        });

        for _ in 0..200 {
            store.record_failed_approve("xmpp").unwrap();
        }

        stop.store(true, std::sync::atomic::Ordering::Relaxed);
        let observed = reader.join().unwrap().expect("attempts file observed torn");
        assert!(observed > 0, "reader thread never read the attempts file");
    }

    #[test]
    fn test_damaged_attempts_file_fails_closed() {
        // The old unwrap_or_default turned a damaged snapshot into "zero
        // failures - not rate limited", silently resetting the counter.
        let (store, dir) = test_store();
        store.upsert_request("xmpp", "user123", None).unwrap();
        let path = approve_attempts_path(dir.path(), "xmpp").unwrap();
        fs::write(&path, "{not json").unwrap();

        assert!(matches!(
            store.is_approve_rate_limited("xmpp").unwrap_err(),
            PairingStoreError::ApproveAttemptsDamaged
        ));
        assert!(matches!(
            store.approve("xmpp", "WRONG01").unwrap_err(),
            PairingStoreError::ApproveAttemptsDamaged
        ));
        assert_eq!(
            fs::read_to_string(&path).unwrap(),
            "{not json",
            "a failed write must leave the previous file byte-identical"
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn test_interrupted_attempts_write_preserves_previous_history() {
        // Durability check independent of concurrency: with a child-process
        // file-size limit below the payload, the publish must fail while the
        // previous complete snapshot survives byte-identical (temp file +
        // rename, never in-place truncation).
        use nix::sys::resource::{Resource, setrlimit};
        use nix::sys::signal::{SigSet, Signal};

        const LIMIT: &str = "WI1068_CHILD_FILE_LIMIT";
        if let Ok(limit) = std::env::var(LIMIT) {
            let limit = limit.parse().unwrap();
            let store = PairingStore::with_base_dir(std::env::current_dir().unwrap());
            let mut signals = SigSet::empty();
            signals.add(Signal::SIGXFSZ);
            signals.thread_block().unwrap();
            setrlimit(Resource::RLIMIT_FSIZE, limit, limit).unwrap();

            let result = store.record_failed_approve("xmpp");
            assert!(matches!(
                result,
                Err(PairingStoreError::Io(e))
                    if e.kind() == std::io::ErrorKind::FileTooLarge
            ));
            return;
        }

        let (store, dir) = test_store();
        store.record_failed_approve("xmpp").unwrap();
        let path = approve_attempts_path(dir.path(), "xmpp").unwrap();
        let before = fs::read(&path).unwrap();
        assert!(!before.is_empty());

        let child = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "pairing::store::tests::test_interrupted_attempts_write_preserves_previous_history",
            ])
            .env_clear()
            .current_dir(dir.path())
            .env(LIMIT, (before.len() + 4).to_string())
            .output()
            .unwrap();
        assert!(
            child.status.success(),
            "child failed: {}",
            String::from_utf8_lossy(&child.stderr)
        );

        assert_eq!(
            fs::read(&path).unwrap(),
            before,
            "a failed attempts publish must preserve the previous complete history"
        );
        let entries: Vec<_> = fs::read_dir(dir.path())
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(
            entries.len(),
            2,
            "no temp file may be left behind, got {entries:?}"
        );
        // The committed count survives and stays readable after reopening.
        let reopened = PairingStore::with_base_dir(dir.path().to_path_buf());
        let data: ApproveAttemptsFile =
            serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(data.failed_at.len(), 1);
        assert!(!reopened.is_approve_rate_limited("xmpp").unwrap());
    }

    #[test]
    fn test_is_sender_allowed_by_id() {
        let (store, _) = test_store();
        let r = store.upsert_request("xmpp", "user999", None).unwrap();
        store.approve("xmpp", &r.code).unwrap();

        assert!(store.is_sender_allowed("xmpp", "user999", None).unwrap());
        assert!(!store.is_sender_allowed("xmpp", "other", None).unwrap());
    }

    #[test]
    fn test_is_sender_allowed_by_username() {
        let (store, _) = test_store();
        store
            .upsert_request(
                "xmpp",
                "alice",
                Some(serde_json::json!({"username": "alice"})),
            )
            .unwrap();
        let pending = store.list_pending("xmpp").unwrap();
        store.approve("xmpp", &pending[0].code).unwrap();

        // approve adds id to allow_from. For username we need to add it manually.
        // Actually approve adds entry.id which is "alice". So is_sender_allowed("xmpp", "alice", None) would work.
        assert!(store.is_sender_allowed("xmpp", "alice", None).unwrap());
        assert!(
            store
                .is_sender_allowed("xmpp", "alice", Some("alice"))
                .unwrap()
        );
    }

    #[test]
    fn test_channel_normalization() {
        let (store, _) = test_store();
        store.upsert_request("XMPP", "u1", None).unwrap();
        let pending = store.list_pending("xmpp").unwrap();
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0].id, "u1");
    }

    #[test]
    fn test_invalid_channel_rejected() {
        let (store, _) = test_store();
        store.upsert_request("xmpp", "u1", None).unwrap();
        store.list_pending("").unwrap_err();
        store.upsert_request("", "u1", None).unwrap_err();
    }
}
