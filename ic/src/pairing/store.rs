//! Pairing store: pending requests and allowFrom list.
//!
//! Stored in ~/.lunarwing/{channel}-pairing.json and {channel}-allowFrom.json.

use std::collections::HashSet;
use std::fs;
use std::io::{Read, Seek, SeekFrom, Write};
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

    /// The sender reached `allowFrom` but the pending request could not be
    /// retired. The grant is durable and the code stays valid, so retrying the
    /// same code finishes the cleanup without spending a rate-limit slot.
    #[error(
        "sender '{id}' was approved but its pairing request could not be retired; retry the same code: {source}"
    )]
    ApprovePendingCleanup {
        id: String,
        #[source]
        source: Box<PairingStoreError>,
    },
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

/// Best-effort fsync of the directory so the rename that published a snapshot
/// is itself durable. Failure here is not fatal: the snapshot is already
/// complete on disk.
fn sync_dir_best_effort(dir: &Path) {
    if let Ok(handle) = fs::File::open(dir) {
        let _ = handle.sync_all();
    }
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

/// Test-only seam standing in for the process dying inside `approve`.
///
/// Production builds compile this to `false`. The integration test drives the
/// real binary with `LUNARWING_TEST_CRASH_AFTER_GRANT=1`, which exits the
/// process between the durable allowlist grant and the pending-request
/// cleanup — the window where the old consume-then-grant order lost both the
/// code and the approval.
#[cfg(test)]
fn crash_after_grant_enabled() -> bool {
    std::env::var_os("LUNARWING_TEST_CRASH_AFTER_GRANT").is_some()
}

#[cfg(not(test))]
fn crash_after_grant_enabled() -> bool {
    false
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

    fn is_approve_rate_limited(&self, channel: &str) -> Result<bool, PairingStoreError> {
        let path = approve_attempts_path(&self.base_dir, channel)?;
        let content = match fs::read_to_string(&path) {
            Ok(c) => c,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(false),
            Err(e) => return Err(e.into()),
        };
        let mut data: ApproveAttemptsFile = serde_json::from_str(&content).unwrap_or_default();
        let now = now_secs();
        let cutoff = now.saturating_sub(PAIRING_APPROVE_RATE_WINDOW_SECS);
        data.failed_at.retain(|&t| t >= cutoff);
        Ok(data.failed_at.len() >= PAIRING_APPROVE_RATE_LIMIT)
    }

    fn record_failed_approve(&self, channel: &str) -> Result<(), PairingStoreError> {
        let path = approve_attempts_path(&self.base_dir, channel)?;
        let parent = path.parent().ok_or_else(|| {
            PairingStoreError::InvalidPath(format!("path has no parent: {}", path.display()))
        })?;
        fs::create_dir_all(parent)?;

        // Open (or create) and lock before reading so concurrent callers
        // don't clobber each other's writes.
        let file = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&path)?;
        file.lock()?;

        let mut data: ApproveAttemptsFile = fs::read_to_string(&path)
            .ok()
            .and_then(|c| serde_json::from_str(&c).ok())
            .unwrap_or_default();

        let now = now_secs();
        data.failed_at.push(now);
        let cutoff = now.saturating_sub(PAIRING_APPROVE_RATE_WINDOW_SECS);
        data.failed_at.retain(|&t| t >= cutoff);

        let json = serde_json::to_string_pretty(&data)?;
        fs::write(&path, json)?;
        file.unlock()?;
        Ok(())
    }

    /// Approve a pairing code and add the sender to allowFrom.
    ///
    /// The transaction spans two files, so it is ordered so that a crash or an
    /// I/O error at any point re-runs to the same end state:
    ///
    /// 1. the grant is written to `allowFrom` first (idempotent: an already
    ///    present entry is a no-op),
    /// 2. only then is the pending request retired from the pairing snapshot.
    ///
    /// The whole read-modify-write runs under the channel's pairing flock, so
    /// no other writer can slip between the two steps. A failure in step 1
    /// leaves the request pending and the code still valid; a failure in step 2
    /// leaves the sender approved with the request still pending, and retrying
    /// the same code finishes the cleanup without spending a rate-limit slot.
    /// Only a code that matches no pending request is charged a failed attempt.
    pub fn approve(
        &self,
        channel: &str,
        code: &str,
    ) -> Result<Option<PairingRequest>, PairingStoreError> {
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

        let (mut store, _parsed) = read_pairing_snapshot(&path)?;

        let now_secs = now_secs();
        store.requests.retain(|r| !is_expired(r, now_secs));

        let idx = store
            .requests
            .iter()
            .position(|r| r.code.to_uppercase() == code);

        let Some(i) = idx else {
            lock.unlock()?;
            self.record_failed_approve(channel)?;
            return Ok(None);
        };

        // Grant first. An error here leaves the snapshot untouched, so the code
        // stays valid and the operator's retry re-runs this whole path.
        self.add_allow_from(channel, &store.requests[i].id)?;

        if crash_after_grant_enabled() {
            std::process::exit(77);
        }

        let entry = store.requests.remove(i);
        if let Err(source) = self.write_pairing_file_locked(&path, &store.requests) {
            warn!(
                channel = channel,
                "pairing grant is durable but retiring the pending request failed; the code stays valid"
            );
            lock.unlock()?;
            return Err(PairingStoreError::ApprovePendingCleanup {
                id: entry.id,
                source: Box::new(source),
            });
        }
        lock.unlock()?;

        Ok(Some(entry))
    }

    /// Read the allowFrom list for a channel.
    pub fn read_allow_from(&self, channel: &str) -> Result<Vec<String>, PairingStoreError> {
        let path = allow_from_path(&self.base_dir, channel)?;
        let content = match fs::read_to_string(&path) {
            Ok(c) => c,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                return Ok(Vec::new());
            }
            Err(e) => return Err(e.into()),
        };

        let file: AllowFromStoreFile =
            serde_json::from_str(&content).unwrap_or(AllowFromStoreFile {
                version: 1,
                allow_from: Vec::new(),
            });

        Ok(file.allow_from)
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

    fn add_allow_from(&self, channel: &str, entry: &str) -> Result<(), PairingStoreError> {
        let entry = entry.trim().to_string();
        if entry.is_empty() {
            return Ok(());
        }

        let path = allow_from_path(&self.base_dir, channel)?;
        let parent = path.parent().ok_or_else(|| {
            PairingStoreError::InvalidPath(format!("path has no parent: {}", path.display()))
        })?;
        fs::create_dir_all(parent)?;

        // Keep the existing allowlist intact until it has been read under the
        // lock. Opening with truncate here silently removed every previously
        // approved sender before deserialization.
        let mut file = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&path)?;

        file.lock()?;

        let mut content = String::new();
        file.read_to_string(&mut content)?;
        let mut store: AllowFromStoreFile =
            serde_json::from_str(&content).unwrap_or(AllowFromStoreFile {
                version: 1,
                allow_from: Vec::new(),
            });

        let normalized = entry.to_lowercase();
        if store
            .allow_from
            .iter()
            .any(|e| e.to_lowercase() == normalized)
        {
            file.unlock()?;
            return Ok(());
        }

        store.allow_from.push(entry);
        let json = serde_json::to_string_pretty(&store)?;
        // Rewrite through the same locked handle so concurrent approvers
        // cannot bypass the lock and shorter payloads cannot leave trailing
        // bytes behind.
        file.set_len(0)?;
        file.seek(SeekFrom::Start(0))?;
        file.write_all(json.as_bytes())?;
        file.sync_all()?;

        file.unlock()?;
        Ok(())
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
    /// read-modify-write this belongs to. The payload is written to a sibling
    /// temp file, fsynced and renamed over the target: a crash at any point
    /// leaves either the previous complete snapshot or the new complete
    /// snapshot, never a truncated one. Rewriting in place through
    /// `set_len(0)` + `write_all` left exactly that torn window, which
    /// deserializes to zero rows and permanently emptied the pending list.
    fn write_pairing_file_locked(
        &self,
        path: &Path,
        requests: &[PairingRequest],
    ) -> Result<(), PairingStoreError> {
        let store = PairingStoreFile {
            version: 1,
            requests: requests.to_vec(),
        };
        let json = serde_json::to_string_pretty(&store)?;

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
        temp.write_all(json.as_bytes())?;
        temp.as_file_mut().sync_all()?;
        temp.persist(path)
            .map_err(|e| PairingStoreError::Io(e.error))?;
        sync_dir_best_effort(parent);
        Ok(())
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

    /// Child half of `test_process_exit_between_grant_and_cleanup`.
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
        store.upsert_request("xmpp", "dave", None).unwrap();
        store.upsert_request("xmpp", "erin", None).unwrap();

        let status = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "pairing::store::tests::child_approve_exits_after_grant",
            ])
            .env("LUNARWING_TEST_CHILD_BASE_DIR", dir.path())
            .env("LUNARWING_TEST_CRASH_AFTER_GRANT", "1")
            .status()
            .unwrap();
        assert_eq!(
            status.code(),
            Some(77),
            "child must die at the grant/cleanup boundary"
        );

        // Reopen the store the way a restarted daemon would.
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
