//! Task hand-off protocol for the coordination room (WI#1081, design 1).
//!
//! The room can already share findings (`KNOW:`) and elect who answers
//! (`QUERY:`). This module adds durable delegation:
//!
//! ```text
//! TASK: NEW    | <task-id> | @<owner>    | <goal-or-pointer>
//! TASK: ACCEPT | <task-id> | @<accepter>
//! TASK: DONE   | <task-id> | <completion-summary-or-#wi-ref>
//! TASK: DROP   | <task-id> | <reason>
//! ```
//!
//! Rollout contract (mixed-version fleets): recognition is inert and never
//! strikes, emission is gated. `TASK` is always schema-valid on this build
//! (see `CoordinationHookConfig::effective_allowed_tags`), but a line is only
//! ledgered when `COORD_TASK_SHARE=true`, and the model is only taught the
//! format when `COORD_TASK_PUBLISH=true`. A pre-`TASK` daemon strikes unknown
//! tags, so enabling publish asserts the operator confirmed every daemon in
//! the room accepts the tag.
//!
//! Trust boundary: room occupancy is not authentication. `TASK: NEW` is only
//! ledgered from senders on `COORD_TASK_PUBLISHERS`; every other sender is a
//! schema violation. The ledger indexes inbound operations only. XMPP drops
//! self-authored groupchat messages, so a participant's index can be incomplete.
//! Queuing an outbound message does not confirm delivery to the room.
//!
//! The ledger is file-backed under `$LUNARWING_BASE_DIR` with atomic
//! temp+rename persistence, the same store family as
//! [`crate::gate::violation_store::ViolationStore`]. State transitions are
//! idempotent by state, so a replay after claim-TTL expiry or a restart still
//! yields one owner and one completion.
//!
//! Loading fails closed (WI#1341): a missing file is a genuinely new ledger,
//! but a file this build cannot read — oversize, unparseable, unreadable, or
//! holding more than [`MAX_LEDGER_TASKS`] records — is refused instead of
//! reset. The original bytes stay in place, ingestion pauses until an operator
//! recovers the file, and nothing is ever flushed over bytes that were not
//! read.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{SystemTime, UNIX_EPOCH};

use async_trait::async_trait;
use serde::{Deserialize, Serialize};

use crate::bootstrap::lunarwing_base_dir;
use crate::hooks::coordination::{
    CoordinationState, DEFAULT_MAX_MESSAGE_LENGTH, valid_coordination_agent_id,
};
use crate::hooks::coordination_knowledge::{
    sender_on_allowlist, truncate_char_boundary, usable_sender,
};
use crate::hooks::hook::{
    Hook, HookContext, HookError, HookEvent, HookFailureMode, HookOutcome, HookPoint,
};

/// Coordination tag carrying a task hand-off operation.
pub const TASK_TAG: &str = "TASK";

/// Base32 suffix length in a minted task id (`<agentslug>-<6-char-base32>`).
const TASK_ID_SUFFIX_LEN: usize = 6;
/// Upper bound on a task id in bytes.
pub const MAX_TASK_ID_BYTES: usize = 64;
/// Defensive cap on stored free text (goal, summary, drop reason).
const MAX_TASK_TEXT_BYTES: usize = 512;
/// Defensive cap on a stored reference URL.
const MAX_TASK_URL_BYTES: usize = 256;
/// Maximum tasks retained in one tenant ledger. New offers are refused at the
/// cap rather than evicting: terminal states are immutable and eviction would
/// break replay idempotency. A file that already holds more than the cap is
/// refused on load for the same reason, never trimmed.
pub const MAX_LEDGER_TASKS: usize = 1_024;
/// Maximum persisted ledger size accepted on load.
const MAX_PERSISTED_BYTES: u64 = 8 * 1024 * 1024;
/// Maximum configured publisher entries.
const MAX_PUBLISHERS: usize = 256;

/// Lifecycle state of a ledgered task.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TaskState {
    /// Offered to an owner, not yet accepted.
    Offered,
    /// Accepted by the owner (or reassigned by an admin).
    Accepted,
    /// Terminal success.
    Done,
    /// Terminal abandonment.
    Dropped,
}

impl TaskState {
    fn is_terminal(self) -> bool {
        matches!(self, Self::Done | Self::Dropped)
    }
}

/// One parsed `TASK:` operation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TaskOp {
    /// Offer a task to a specific agent.
    New {
        /// Sender-qualified task id.
        task_id: String,
        /// Agent the task is offered to.
        owner: String,
        /// Goal text or out-of-band pointer.
        goal: String,
    },
    /// Owner accepts (or an admin reassigns).
    Accept {
        /// Task id being accepted.
        task_id: String,
        /// Agent claiming the task.
        accepter: String,
    },
    /// Terminal success.
    Done {
        /// Task id being completed.
        task_id: String,
        /// Completion summary or work-item reference.
        summary: String,
    },
    /// Terminal abandonment.
    Drop {
        /// Task id being abandoned.
        task_id: String,
        /// Bounded free-text reason.
        reason: String,
    },
}

/// Labels for the four applied-operation counters, in index order.
const OP_LABELS: [&str; 4] = ["task_new", "task_accept", "task_done", "task_drop"];

/// Body-free label for the refused-load counter (WI#1341).
pub const LOAD_FAILURE_LABEL: &str = "ledger_load_failures";

impl TaskOp {
    fn index(&self) -> usize {
        match self {
            Self::New { .. } => 0,
            Self::Accept { .. } => 1,
            Self::Done { .. } => 2,
            Self::Drop { .. } => 3,
        }
    }

    /// Task id this operation addresses.
    pub fn task_id(&self) -> &str {
        match self {
            Self::New { task_id, .. }
            | Self::Accept { task_id, .. }
            | Self::Done { task_id, .. }
            | Self::Drop { task_id, .. } => task_id,
        }
    }

    /// Whether this operation offers a new task (allowlist-gated).
    pub fn is_new(&self) -> bool {
        matches!(self, Self::New { .. })
    }
}

/// Why a `TASK:` line did not become a ledger mutation. Bounded and body-free
/// so counters never expose room content or sender credentials.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[repr(usize)]
pub enum TaskDropReason {
    /// The channel actor is missing, invalid, or outside the named room.
    InvalidSender = 0,
    /// Sender is not on `COORD_TASK_PUBLISHERS`.
    NotAllowedPublisher = 1,
    /// Operation is not one of NEW/ACCEPT/DONE/DROP.
    UnknownOp = 2,
    /// Field count or field shape violates the grammar.
    MalformedFields = 3,
    /// Line exceeds the coordination message cap.
    TooLong = 4,
    /// Exact replay of an already-applied transition.
    Duplicate = 5,
    /// Ledger is at capacity; the offer was refused.
    LedgerFull = 6,
    /// Transition is not legal from the current state.
    StateConflict = 7,
    /// Sender does not own the task for this transition.
    NotOwner = 8,
    /// The ledger could not be loaded from disk, so ingestion is paused
    /// (WI#1341). The original file is untouched and nothing is flushed.
    LedgerUnavailable = 9,
}

/// Number of [`TaskDropReason`] variants.
const REASON_COUNT: usize = 10;

/// Every drop reason, in declaration order.
const ALL_REASONS: [TaskDropReason; REASON_COUNT] = [
    TaskDropReason::InvalidSender,
    TaskDropReason::NotAllowedPublisher,
    TaskDropReason::UnknownOp,
    TaskDropReason::MalformedFields,
    TaskDropReason::TooLong,
    TaskDropReason::Duplicate,
    TaskDropReason::LedgerFull,
    TaskDropReason::StateConflict,
    TaskDropReason::NotOwner,
    TaskDropReason::LedgerUnavailable,
];

impl TaskDropReason {
    fn index(self) -> usize {
        self as usize
    }

    /// Stable body-free label for counters and logs.
    pub fn label(self) -> &'static str {
        match self {
            Self::InvalidSender => "invalid_sender",
            Self::NotAllowedPublisher => "not_allowed_publisher",
            Self::UnknownOp => "unknown_op",
            Self::MalformedFields => "malformed_fields",
            Self::TooLong => "too_long",
            Self::Duplicate => "duplicate",
            Self::LedgerFull => "ledger_full",
            Self::StateConflict => "state_conflict",
            Self::NotOwner => "not_owner",
            Self::LedgerUnavailable => "ledger_unavailable",
        }
    }
}

/// Why a persisted ledger was refused on load (WI#1341). Body-free: every
/// label is a fixed string, so a counter or log line never carries task
/// content, only the failure class.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LedgerPauseReason {
    /// The file is larger than the accepted persisted size.
    Oversize,
    /// The file is not a ledger this build can parse.
    Corrupt,
    /// The file exists but could not be read.
    Unreadable,
    /// The file holds more records than the ledger cap.
    OverCap,
}

impl LedgerPauseReason {
    /// Stable body-free label for counters and logs.
    pub fn label(self) -> &'static str {
        match self {
            Self::Oversize => "ledger_oversize",
            Self::Corrupt => "ledger_corrupt",
            Self::Unreadable => "ledger_unreadable",
            Self::OverCap => "ledger_over_cap",
        }
    }

    /// One operator-facing sentence. Body-free and fixed per variant.
    pub fn describe(self) -> &'static str {
        match self {
            Self::Oversize => "file exceeds the accepted persisted ledger size",
            Self::Corrupt => "file is not parseable ledger JSON",
            Self::Unreadable => "file exists but could not be read",
            Self::OverCap => "file holds more records than the ledger cap",
        }
    }
}

/// Saturating applied/drop counters shared by the hook and the coordination
/// admin surface. Diagnostics only; they never gate ledgering.
#[derive(Debug, Default)]
pub struct TaskDiagnostics {
    applied: [AtomicU64; 4],
    drops: [AtomicU64; REASON_COUNT],
    load_failures: AtomicU64,
}

impl TaskDiagnostics {
    /// Record one applied operation.
    pub fn record_applied(&self, op: &TaskOp) {
        self.applied[op.index()].fetch_add(1, Ordering::Relaxed);
    }

    /// Record one non-mutating outcome.
    pub fn record_drop(&self, reason: TaskDropReason) {
        self.drops[reason.index()].fetch_add(1, Ordering::Relaxed);
    }

    /// Record one refused ledger load. A paused ledger records exactly one,
    /// so a lost ledger is visible on the admin surface without any content.
    pub fn record_load_failure(&self) {
        self.load_failures.fetch_add(1, Ordering::Relaxed);
    }

    /// Refused ledger loads since this handle was created.
    pub fn load_failures(&self) -> u64 {
        self.load_failures.load(Ordering::Relaxed)
    }

    /// Current `(label, count)` pairs: applied operations first, then drops,
    /// then the refused-load counter.
    pub fn counts(&self) -> Vec<(&'static str, u64)> {
        let mut counts: Vec<(&'static str, u64)> = OP_LABELS
            .iter()
            .enumerate()
            .map(|(index, label)| (*label, self.applied[index].load(Ordering::Relaxed)))
            .collect();
        counts.extend(ALL_REASONS.iter().map(|reason| {
            (
                reason.label(),
                self.drops[reason.index()].load(Ordering::Relaxed),
            )
        }));
        counts.push((LOAD_FAILURE_LABEL, self.load_failures()));
        counts
    }
}

/// Tunables for task ingestion, loaded from environment.
#[derive(Debug, Clone, Default)]
pub struct TaskShareLimits {
    /// Sender IDs allowed to offer tasks (`COORD_TASK_PUBLISHERS`, default
    /// empty = deny all). Entries match case-insensitively against the full
    /// inbound sender ID or the room bare JID, exactly like the knowledge
    /// publisher allowlist.
    pub publishers: Vec<String>,
}

impl TaskShareLimits {
    /// Load and validate the publisher allowlist from environment.
    pub fn from_env() -> Self {
        let mut limits = Self::default();
        let Ok(raw) = std::env::var("COORD_TASK_PUBLISHERS") else {
            return limits;
        };
        for entry in raw
            .split(',')
            .map(str::trim)
            .filter(|entry| !entry.is_empty())
        {
            if limits.publishers.len() >= MAX_PUBLISHERS {
                tracing::warn!(
                    max = MAX_PUBLISHERS,
                    "COORD_TASK_PUBLISHERS is longer than the supported cap; extra entries ignored"
                );
                break;
            }
            let Some(validated) = usable_sender(entry) else {
                tracing::warn!(
                    "COORD_TASK_PUBLISHERS entry is not a usable sender ID; skipping it"
                );
                continue;
            };
            if !limits
                .publishers
                .iter()
                .any(|existing| existing.eq_ignore_ascii_case(validated))
            {
                limits.publishers.push(validated.to_string());
            }
        }
        limits
    }
}

/// Only a channel actor can mutate the ledger. An XMPP room JID identifies
/// the destination; the resource identifies the occupant in that room.
fn task_sender<'a>(channel: &str, scope: &str, sender: Option<&'a str>) -> Option<&'a str> {
    let raw = sender?;
    let actor = usable_sender(raw).filter(|actor| *actor == raw)?;
    if channel.eq_ignore_ascii_case("xmpp") {
        let (room, nick) = actor.split_once('/')?;
        if !room.eq_ignore_ascii_case(scope) || nick.is_empty() {
            return None;
        }
    }
    Some(actor)
}

/// Whether `content` is a `TASK:` line, regardless of grammar validity.
pub fn is_task_record(content: &str) -> bool {
    let trimmed = content.trim_start();
    trimmed
        .get(..TASK_TAG.len())
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case(TASK_TAG))
        && trimmed.as_bytes().get(TASK_TAG.len()) == Some(&b':')
}

/// Senders and receivers count the entire wire record, including leading space.
fn check_task_line(content: &str, max_chars: usize) -> Result<(), TaskDropReason> {
    if content.chars().nth(max_chars).is_some() {
        return Err(TaskDropReason::TooLong);
    }
    if content.chars().any(char::is_control) {
        return Err(TaskDropReason::MalformedFields);
    }
    Ok(())
}

#[derive(Debug, thiserror::Error)]
pub(crate) enum TaskPublishError {
    #[error(
        "TASK publishing is disabled; set COORD_TASK_PUBLISH=true only after confirming fleet compatibility"
    )]
    Disabled,
    #[error(
        "TASK records must fit on one line of at most {0} characters, with no control characters"
    )]
    InvalidLine(usize),
}

/// Enforce the publication switch before validating a configured room's record.
/// Direct sends and broadcasts can skip the response transform entirely.
pub(crate) fn check_task_publish(
    content: &str,
    enabled: bool,
    max_chars: usize,
) -> Result<(), TaskPublishError> {
    if !is_task_record(content) {
        return Ok(());
    }
    if !enabled {
        return Err(TaskPublishError::Disabled);
    }
    check_task_line(content, max_chars).map_err(|_| TaskPublishError::InvalidLine(max_chars))
}

/// Whether an id is a well-formed `<agentslug>-<6-char-base32>` task id.
pub fn valid_task_id(id: &str) -> bool {
    if id.is_empty() || id.len() > MAX_TASK_ID_BYTES {
        return false;
    }
    let Some((slug, suffix)) = id.rsplit_once('-') else {
        return false;
    };
    !slug.is_empty()
        && slug
            .bytes()
            .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-')
        && suffix.len() == TASK_ID_SUFFIX_LEN
        && suffix
            .bytes()
            .all(|byte| matches!(byte, b'a'..=b'z' | b'2'..=b'7'))
}

fn required_task_id(field: &str) -> Result<String, TaskDropReason> {
    valid_task_id(field)
        .then(|| field.to_string())
        .ok_or(TaskDropReason::MalformedFields)
}

fn required_agent(field: &str) -> Result<String, TaskDropReason> {
    let candidate = field.strip_prefix('@').unwrap_or(field);
    valid_coordination_agent_id(candidate)
        .then(|| candidate.to_string())
        .ok_or(TaskDropReason::MalformedFields)
}

fn required_text(field: &str) -> Result<String, TaskDropReason> {
    let text = field.trim();
    if text.is_empty() {
        return Err(TaskDropReason::MalformedFields);
    }
    Ok(truncate_char_boundary(text, MAX_TASK_TEXT_BYTES).to_string())
}

/// Parse one `TASK:` line into an operation.
///
/// The grammar is closed: an unknown operation or a wrong field count is a
/// schema violation, never a best-effort guess.
pub fn parse_task_op(content: &str, max_chars: usize) -> Result<TaskOp, TaskDropReason> {
    check_task_line(content, max_chars)?;
    let trimmed = content.trim_start();
    let tag = trimmed
        .get(..TASK_TAG.len())
        .ok_or(TaskDropReason::MalformedFields)?;
    if !tag.eq_ignore_ascii_case(TASK_TAG) || trimmed.as_bytes().get(TASK_TAG.len()) != Some(&b':')
    {
        return Err(TaskDropReason::MalformedFields);
    }
    let body = trimmed
        .get(TASK_TAG.len() + 1..)
        .ok_or(TaskDropReason::MalformedFields)?;
    let fields: Vec<&str> = body.split('|').map(str::trim).collect();
    let op = fields
        .first()
        .copied()
        .unwrap_or_default()
        .to_ascii_uppercase();
    match (op.as_str(), fields.len()) {
        ("NEW", 4) => Ok(TaskOp::New {
            task_id: required_task_id(fields[1])?,
            owner: required_agent(fields[2])?,
            goal: required_text(fields[3])?,
        }),
        ("ACCEPT", 3) => Ok(TaskOp::Accept {
            task_id: required_task_id(fields[1])?,
            accepter: required_agent(fields[2])?,
        }),
        ("DONE", 3) => Ok(TaskOp::Done {
            task_id: required_task_id(fields[1])?,
            summary: required_text(fields[2])?,
        }),
        ("DROP", 3) => Ok(TaskOp::Drop {
            task_id: required_task_id(fields[1])?,
            reason: required_text(fields[2])?,
        }),
        ("NEW" | "ACCEPT" | "DONE" | "DROP", _) => Err(TaskDropReason::MalformedFields),
        _ => Err(TaskDropReason::UnknownOp),
    }
}

/// First absolute HTTP(S) URL in `text`, bounded for storage.
fn reference_url(text: &str) -> Option<String> {
    text.split_whitespace()
        .filter(|token| token.starts_with("http://") || token.starts_with("https://"))
        .find_map(|token| {
            url::Url::parse(token)
                .ok()
                .map(|_| truncate_char_boundary(token, MAX_TASK_URL_BYTES).to_string())
        })
}

fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_secs())
        .unwrap_or(0)
}

/// One ledgered task.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TaskRecord {
    /// Sender-qualified task id (primary key).
    pub task_id: String,
    /// Agent the task was offered to.
    pub owner: String,
    /// Agent that accepted the task, when accepted.
    pub accepter: Option<String>,
    /// Goal text or out-of-band pointer.
    pub goal: String,
    /// Sender that offered the task.
    pub created_by: String,
    /// Coordination channel the offer arrived on.
    pub channel: String,
    /// Current lifecycle state.
    pub state: TaskState,
    /// Unix timestamp (seconds) of the offer.
    pub created_at_secs: u64,
    /// Unix timestamp (seconds) of the last transition.
    pub updated_at_secs: u64,
    /// Work-item or document URL cited by the goal or completion summary.
    pub reference_url: Option<String>,
    /// Completion summary or drop reason, once terminal.
    pub outcome: Option<String>,
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct LedgerFile {
    #[serde(default)]
    tasks: BTreeMap<String, TaskRecord>,
}

#[derive(Debug, Default)]
struct LedgerState {
    tasks: BTreeMap<String, TaskRecord>,
    dirty: bool,
    /// Set when the persisted file was refused on load. While set, no
    /// operation mutates the ledger and no flush may overwrite the file.
    paused: Option<LedgerPauseReason>,
    /// Size of the refused file in bytes, when it could be read.
    paused_byte_len: Option<u64>,
}

/// Outcome of applying one operation to the ledger.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TaskApply {
    /// The ledger mutated.
    Applied,
    /// Exact replay of an already-applied transition; no mutation.
    Duplicate,
    /// The operation was not legal; no mutation.
    Ignored(TaskDropReason),
}

/// Context for one ledger application.
struct ApplyContext<'a> {
    channel: &'a str,
    sender: &'a str,
    is_admin: bool,
    now: u64,
}

/// File-backed per-tenant task ledger.
#[derive(Debug)]
pub struct CoordTaskLedger {
    path: PathBuf,
    inner: Mutex<LedgerState>,
    flush_lock: Mutex<()>,
}

impl CoordTaskLedger {
    /// Default on-disk location: `$LUNARWING_BASE_DIR/coordination-tasks.json`.
    pub fn default_path() -> PathBuf {
        lunarwing_base_dir().join("coordination-tasks.json")
    }

    /// Open (or create) the ledger at the default path.
    pub fn with_default_path() -> Self {
        Self::new(Self::default_path())
    }

    /// Open (or create) the ledger at an explicit path, loading existing state.
    ///
    /// A missing file initializes a new ledger. A file this build cannot read
    /// is refused: ingestion pauses, the original bytes stay in place, and
    /// nothing is flushed over them (WI#1341).
    pub fn new(path: PathBuf) -> Self {
        let loaded = load_from_disk(&path);
        let paused = loaded.pause_reason();
        if let Some(reason) = paused {
            tracing::error!(
                path = %path.display(),
                bytes = loaded.byte_len,
                reason = reason.label(),
                detail = reason.describe(),
                "Coordination task ledger refused on load; task ingestion paused and the \
                 file is left untouched until an operator recovers it"
            );
        }
        Self {
            path,
            flush_lock: Mutex::new(()),
            inner: Mutex::new(LedgerState {
                tasks: loaded.tasks,
                dirty: false,
                paused,
                paused_byte_len: loaded.byte_len,
            }),
        }
    }

    /// Why ingestion is paused, when the ledger file was refused on load.
    pub fn paused_reason(&self) -> Option<LedgerPauseReason> {
        self.lock().paused
    }

    /// Path of the persisted ledger file.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// The bytes of the refused file, when the size could be read.
    pub fn paused_byte_len(&self) -> Option<u64> {
        let guard = self.lock();
        guard.paused.and(guard.paused_byte_len)
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, LedgerState> {
        // Poisoning means another thread panicked mid-update; the in-memory map
        // is still the best available state, so recover it rather than crash.
        self.inner.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Apply one operation. Mutations are marked dirty; call [`Self::flush`]
    /// to persist them. A paused ledger refuses every operation.
    pub fn apply(&self, channel: &str, sender: &str, op: &TaskOp, is_admin: bool) -> TaskApply {
        let mut guard = self.lock();
        if guard.paused.is_some() {
            return TaskApply::Ignored(TaskDropReason::LedgerUnavailable);
        }
        if let Some(record) = guard.tasks.get(op.task_id())
            && !record.channel.eq_ignore_ascii_case(channel)
        {
            return TaskApply::Ignored(TaskDropReason::StateConflict);
        }
        let context = ApplyContext {
            channel,
            sender,
            is_admin,
            now: now_secs(),
        };
        let outcome = match op {
            TaskOp::New {
                task_id,
                owner,
                goal,
            } => Self::apply_new(&mut guard, &context, task_id, owner, goal),
            TaskOp::Accept { task_id, accepter } => {
                Self::apply_accept(&mut guard, &context, task_id, accepter)
            }
            TaskOp::Done { task_id, summary } => {
                Self::apply_done(&mut guard, &context, task_id, summary)
            }
            TaskOp::Drop { task_id, reason } => {
                Self::apply_drop(&mut guard, &context, task_id, reason)
            }
        };
        if matches!(outcome, TaskApply::Applied) {
            guard.dirty = true;
        }
        outcome
    }

    fn apply_new(
        state: &mut LedgerState,
        context: &ApplyContext<'_>,
        task_id: &str,
        owner: &str,
        goal: &str,
    ) -> TaskApply {
        if state.tasks.contains_key(task_id) {
            return TaskApply::Duplicate;
        }
        if state.tasks.len() >= MAX_LEDGER_TASKS {
            return TaskApply::Ignored(TaskDropReason::LedgerFull);
        }
        state.tasks.insert(
            task_id.to_string(),
            TaskRecord {
                task_id: task_id.to_string(),
                owner: owner.to_string(),
                accepter: None,
                goal: goal.to_string(),
                created_by: context.sender.to_string(),
                channel: context.channel.to_string(),
                state: TaskState::Offered,
                created_at_secs: context.now,
                updated_at_secs: context.now,
                reference_url: reference_url(goal),
                outcome: None,
            },
        );
        TaskApply::Applied
    }

    fn apply_accept(
        state: &mut LedgerState,
        context: &ApplyContext<'_>,
        task_id: &str,
        accepter: &str,
    ) -> TaskApply {
        let Some(record) = state.tasks.get_mut(task_id) else {
            return TaskApply::Ignored(TaskDropReason::StateConflict);
        };
        if record.state == TaskState::Accepted {
            return if record
                .accepter
                .as_deref()
                .is_some_and(|held| held.eq_ignore_ascii_case(accepter))
            {
                TaskApply::Duplicate
            } else {
                TaskApply::Ignored(TaskDropReason::StateConflict)
            };
        }
        if record.state != TaskState::Offered {
            return TaskApply::Ignored(TaskDropReason::StateConflict);
        }
        // Only the offered owner may claim the task; an admin may reassign.
        let claimed_by_owner = context.sender.eq_ignore_ascii_case(accepter)
            && accepter.eq_ignore_ascii_case(&record.owner);
        if !context.is_admin && !claimed_by_owner {
            return TaskApply::Ignored(TaskDropReason::NotOwner);
        }
        record.state = TaskState::Accepted;
        record.accepter = Some(accepter.to_string());
        record.updated_at_secs = context.now;
        TaskApply::Applied
    }

    fn apply_done(
        state: &mut LedgerState,
        context: &ApplyContext<'_>,
        task_id: &str,
        summary: &str,
    ) -> TaskApply {
        let Some(record) = state.tasks.get_mut(task_id) else {
            return TaskApply::Ignored(TaskDropReason::StateConflict);
        };
        if record.state == TaskState::Done {
            return TaskApply::Duplicate;
        }
        if record.state != TaskState::Accepted {
            return TaskApply::Ignored(TaskDropReason::StateConflict);
        }
        if !Self::may_act(record, context) {
            return TaskApply::Ignored(TaskDropReason::NotOwner);
        }
        record.state = TaskState::Done;
        record.outcome = Some(summary.to_string());
        record.reference_url = reference_url(summary).or_else(|| record.reference_url.clone());
        record.updated_at_secs = context.now;
        TaskApply::Applied
    }

    fn apply_drop(
        state: &mut LedgerState,
        context: &ApplyContext<'_>,
        task_id: &str,
        reason: &str,
    ) -> TaskApply {
        let Some(record) = state.tasks.get_mut(task_id) else {
            return TaskApply::Ignored(TaskDropReason::StateConflict);
        };
        if record.state == TaskState::Dropped {
            return TaskApply::Duplicate;
        }
        if record.state.is_terminal() {
            return TaskApply::Ignored(TaskDropReason::StateConflict);
        }
        if !Self::may_act(record, context) {
            return TaskApply::Ignored(TaskDropReason::NotOwner);
        }
        record.state = TaskState::Dropped;
        record.outcome = Some(reason.to_string());
        record.updated_at_secs = context.now;
        TaskApply::Applied
    }

    /// Terminal transitions are restricted to the accepting agent, the offered
    /// owner, the offering sender, or an admin.
    fn may_act(record: &TaskRecord, context: &ApplyContext<'_>) -> bool {
        context.is_admin
            || record
                .accepter
                .as_deref()
                .is_some_and(|held| held.eq_ignore_ascii_case(context.sender))
            || record.owner.eq_ignore_ascii_case(context.sender)
            || record.created_by.eq_ignore_ascii_case(context.sender)
    }

    /// One task by id.
    pub fn get(&self, task_id: &str) -> Option<TaskRecord> {
        self.lock().tasks.get(task_id).cloned()
    }

    /// Every ledgered task, ordered by task id.
    pub fn list(&self) -> Vec<TaskRecord> {
        self.lock().tasks.values().cloned().collect()
    }

    /// Persist pending mutations. Blocking; call from a blocking context.
    pub fn flush(&self) -> bool {
        self.flush_with(persist)
    }

    fn flush_with(&self, write: impl FnOnce(&Path, &LedgerFile) -> bool) -> bool {
        // Concurrent hooks share the temp path. Serialize snapshots through
        // rename, leaving the in-memory map available during disk I/O.
        let _writer = self
            .flush_lock
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let snapshot = {
            let mut guard = self.lock();
            // A paused ledger never wrote anything, and writing now would
            // replace the refused bytes with an empty map. Stay quiet instead.
            if !guard.dirty || guard.paused.is_some() {
                return true;
            }
            guard.dirty = false;
            LedgerFile {
                tasks: guard.tasks.clone(),
            }
        };
        if write(&self.path, &snapshot) {
            return true;
        }
        self.lock().dirty = true;
        false
    }
}

/// Outcome of reading one persisted ledger file.
struct LoadedLedger {
    /// Records that were read and accepted; empty whenever the file is refused.
    tasks: BTreeMap<String, TaskRecord>,
    /// Why the file was refused, when it was.
    refused: Option<LedgerPauseReason>,
    /// Size of the file in bytes, when the metadata could be read.
    byte_len: Option<u64>,
}

impl LoadedLedger {
    fn refused(reason: LedgerPauseReason, byte_len: Option<u64>) -> Self {
        Self {
            tasks: BTreeMap::new(),
            refused: Some(reason),
            byte_len,
        }
    }

    fn accepted(tasks: BTreeMap<String, TaskRecord>) -> Self {
        Self {
            tasks,
            refused: None,
            byte_len: None,
        }
    }

    /// Why the file was refused, when it was.
    fn pause_reason(&self) -> Option<LedgerPauseReason> {
        self.refused
    }
}

/// Read a persisted ledger, refusing anything this build cannot fully trust.
///
/// A missing file is a genuinely new ledger and loads empty. Every other
/// failure — oversize, unparseable, unreadable, or over the record cap —
/// returns no tasks and a refusal reason, so the caller can pause ingestion
/// instead of silently resetting the ledger (WI#1341).
fn load_from_disk(path: &Path) -> LoadedLedger {
    let byte_len = match std::fs::metadata(path) {
        Ok(metadata) => metadata.len(),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            return LoadedLedger::accepted(BTreeMap::new());
        }
        Err(err) => {
            tracing::error!(
                path = %path.display(),
                error = %err,
                "Coordination task ledger metadata could not be read"
            );
            return LoadedLedger::refused(LedgerPauseReason::Unreadable, None);
        }
    };
    if byte_len > MAX_PERSISTED_BYTES {
        return LoadedLedger::refused(LedgerPauseReason::Oversize, Some(byte_len));
    }
    let content = match std::fs::read_to_string(path) {
        Ok(content) => content,
        Err(err) => {
            tracing::error!(
                path = %path.display(),
                bytes = byte_len,
                error = %err,
                "Coordination task ledger could not be read"
            );
            return LoadedLedger::refused(LedgerPauseReason::Unreadable, Some(byte_len));
        }
    };
    let tasks = match serde_json::from_str::<LedgerFile>(&content) {
        Ok(file) => file.tasks,
        Err(err) => {
            tracing::error!(
                path = %path.display(),
                bytes = byte_len,
                error = %err,
                "Coordination task ledger is not parseable ledger JSON"
            );
            return LoadedLedger::refused(LedgerPauseReason::Corrupt, Some(byte_len));
        }
    };
    if tasks.len() > MAX_LEDGER_TASKS {
        // Trimming would evict immutable terminal rows and break replay
        // idempotency, so an over-cap file is refused rather than shortened.
        return LoadedLedger::refused(LedgerPauseReason::OverCap, Some(byte_len));
    }
    LoadedLedger::accepted(tasks)
}

/// Atomic write: serialize to a temp file in the same directory, then rename.
fn persist(path: &Path, file: &LedgerFile) -> bool {
    let json = match serde_json::to_vec_pretty(file) {
        Ok(json) => json,
        Err(err) => {
            tracing::warn!(error = %err, "Failed to serialize coordination task ledger");
            return false;
        }
    };
    if let Some(parent) = path.parent()
        && let Err(err) = std::fs::create_dir_all(parent)
    {
        tracing::warn!(error = %err, "Failed to create coordination task ledger directory");
        return false;
    }
    let temp = path.with_extension("json.tmp");
    if let Err(err) = std::fs::write(&temp, &json) {
        tracing::warn!(error = %err, "Failed to write coordination task ledger temp file");
        return false;
    }
    if let Err(err) = std::fs::rename(&temp, path) {
        tracing::warn!(error = %err, "Failed to rename coordination task ledger into place");
        return false;
    }
    true
}

/// Priority 13 — ingest `TASK:` hand-off operations into the daemon-local
/// ledger. Unlike knowledge ingestion this hook is striking: the grammar is
/// closed, so an unknown operation, malformed fields, or a non-allowlisted
/// offerer is a schema violation.
pub struct CoordTaskHook {
    state: CoordinationState,
    ledger: Arc<CoordTaskLedger>,
    limits: TaskShareLimits,
    max_message_chars: usize,
    /// Bounded, body-free counters surfaced by the coordination admin status
    /// endpoint.
    pub diagnostics: Arc<TaskDiagnostics>,
}

impl CoordTaskHook {
    /// Create a hook with the default coordination message length cap.
    pub fn new(
        state: CoordinationState,
        ledger: Arc<CoordTaskLedger>,
        limits: TaskShareLimits,
    ) -> Self {
        let hook = Self {
            state,
            ledger,
            limits,
            max_message_chars: DEFAULT_MAX_MESSAGE_LENGTH,
            diagnostics: Arc::new(TaskDiagnostics::default()),
        };
        hook.note_paused_ledger();
        hook
    }

    /// Count one refused ledger load on the current diagnostics handle, so a
    /// paused ledger is visible on the admin surface before any room traffic.
    fn note_paused_ledger(&self) {
        if self.ledger.paused_reason().is_some() {
            self.diagnostics.record_load_failure();
        }
    }

    /// Apply the room's configured single-message character cap.
    pub fn with_max_message_chars(mut self, max_message_chars: usize) -> Self {
        self.max_message_chars = max_message_chars.max(1);
        self
    }

    /// Replace the internal diagnostics with an externally owned handle so the
    /// hook and an operator surface observe the same counters.
    pub fn with_shared_diagnostics(mut self, shared: Arc<TaskDiagnostics>) -> Self {
        self.diagnostics = shared;
        self.note_paused_ledger();
        self
    }

    async fn strike(
        &self,
        sender: &str,
        reason: TaskDropReason,
        channel: &str,
    ) -> Result<HookOutcome, HookError> {
        self.diagnostics.record_drop(reason);
        self.state
            .record_violation(sender, reason.label(), self.name(), channel)
            .await;
        Ok(HookOutcome::reject(format!(
            "coord: task line rejected ({})",
            reason.label()
        )))
    }

    fn ledger_outcome(&self, op: &TaskOp, applied: TaskApply) -> HookOutcome {
        let reason = match applied {
            TaskApply::Applied => {
                self.diagnostics.record_applied(op);
                self.schedule_flush();
                return HookOutcome::ok();
            }
            TaskApply::Duplicate => TaskDropReason::Duplicate,
            TaskApply::Ignored(reason) => reason,
        };
        // Do not turn a replay or a refused transition into a fresh model
        // request via the @mention in the record. These drops carry no strike.
        self.diagnostics.record_drop(reason);
        HookOutcome::reject(format!("coord: task ignored ({})", reason.label()))
    }

    fn schedule_flush(&self) {
        let ledger = Arc::clone(&self.ledger);
        tokio::task::spawn_blocking(move || {
            if !ledger.flush() {
                tracing::warn!("coordination task ledger flush failed; will retry on next write");
            }
        });
    }
}

#[async_trait]
impl Hook for CoordTaskHook {
    fn name(&self) -> &str {
        "coordination.task_handoff"
    }

    fn hook_points(&self) -> &[HookPoint] {
        &[HookPoint::BeforeInbound]
    }

    fn failure_mode(&self) -> HookFailureMode {
        HookFailureMode::FailClosed
    }

    async fn execute(
        &self,
        event: &HookEvent,
        _ctx: &HookContext,
    ) -> Result<HookOutcome, HookError> {
        let HookEvent::Inbound {
            channel,
            sender_id,
            content,
            ..
        } = event
        else {
            return Ok(HookOutcome::ok());
        };
        let Some(scope) = event.policy_scope() else {
            return Ok(HookOutcome::ok());
        };
        if !self.state.is_coordination_channel(scope).await {
            return Ok(HookOutcome::ok());
        }
        if !is_task_record(content) {
            return Ok(HookOutcome::ok());
        }
        // A refused ledger file pauses ingestion before any attribution: the
        // file on disk is the only copy of the history, so no line may mutate
        // or overwrite it until an operator recovers it (WI#1341).
        if let Some(reason) = self.ledger.paused_reason() {
            self.diagnostics
                .record_drop(TaskDropReason::LedgerUnavailable);
            tracing::warn!(
                reason = reason.label(),
                detail = reason.describe(),
                "coordination task line ignored: ledger paused after a refused load"
            );
            return Ok(HookOutcome::reject(
                "coord: task ledger unavailable; ingestion paused",
            ));
        }
        // An unusable actor cannot be attributed or allowlisted, so the line is
        // dropped without a strike rather than blamed on an unknown sender.
        let Some(sender) = task_sender(channel, scope, sender_id.as_deref()) else {
            self.diagnostics.record_drop(TaskDropReason::InvalidSender);
            tracing::warn!("coordination task line ignored: invalid or missing sender_id");
            return Ok(HookOutcome::reject("coord: invalid task sender"));
        };
        let op = match parse_task_op(content, self.max_message_chars) {
            Ok(op) => op,
            Err(reason) => return self.strike(sender, reason, scope).await,
        };
        // A room-wide publisher entry authorizes offers only. All transitions
        // still use the actual sender, including the occupant resource.
        if op.is_new() && !sender_on_allowlist(&self.limits.publishers, sender) {
            return self
                .strike(sender, TaskDropReason::NotAllowedPublisher, scope)
                .await;
        }
        let applied = self
            .ledger
            .apply(scope, sender, &op, self.state.is_admin(sender));
        Ok(self.ledger_outcome(&op, applied))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const CHANNEL: &str = "coord@conference.example";
    const PUBLISHER: &str = "coord@conference.example/rarity";
    const OWNER: &str = "coord@conference.example/applejack";
    const OFFER: &str = "TASK: NEW | rarity-a2c3d4 | @coord@conference.example/applejack | goal";
    const ACCEPT: &str = "TASK: ACCEPT | rarity-a2c3d4 | @coord@conference.example/applejack";

    fn temp_ledger(tag: &str) -> (CoordTaskLedger, tempfile::TempDir) {
        let dir = tempfile::tempdir().unwrap();
        let ledger = CoordTaskLedger::new(dir.path().join(format!("{tag}.json")));
        (ledger, dir)
    }

    fn state() -> CoordinationState {
        CoordinationState::new(vec![CHANNEL.to_string()], vec!["sun".to_string()], None)
    }

    fn inbound(sender: &str, content: &str) -> HookEvent {
        HookEvent::Inbound {
            user_id: sender.to_string(),
            sender_id: Some(sender.to_string()),
            channel: "xmpp".to_string(),
            content: content.to_string(),
            thread_id: None,
            policy_scope: Some(CHANNEL.to_string()),
        }
    }

    fn hook(ledger: Arc<CoordTaskLedger>, publishers: &[&str]) -> CoordTaskHook {
        CoordTaskHook::new(
            state(),
            ledger,
            TaskShareLimits {
                publishers: publishers.iter().map(|p| p.to_string()).collect(),
            },
        )
    }

    #[test]
    fn parses_all_four_operations() {
        assert_eq!(
            parse_task_op("TASK: NEW | rarity-a2c3d4 | @applejack | ship WI#1081", 420),
            Ok(TaskOp::New {
                task_id: "rarity-a2c3d4".to_string(),
                owner: "applejack".to_string(),
                goal: "ship WI#1081".to_string(),
            })
        );
        assert_eq!(
            parse_task_op("task: accept | rarity-a2c3d4 | @Applejack", 420),
            Ok(TaskOp::Accept {
                task_id: "rarity-a2c3d4".to_string(),
                accepter: "Applejack".to_string(),
            })
        );
        assert_eq!(
            parse_task_op("TASK: DONE | rarity-a2c3d4 | merged !1234", 420),
            Ok(TaskOp::Done {
                task_id: "rarity-a2c3d4".to_string(),
                summary: "merged !1234".to_string(),
            })
        );
        assert_eq!(
            parse_task_op("TASK: DROP | rarity-a2c3d4 | owner offline", 420),
            Ok(TaskOp::Drop {
                task_id: "rarity-a2c3d4".to_string(),
                reason: "owner offline".to_string(),
            })
        );
    }

    #[test]
    fn closed_grammar_rejects_unknown_ops_and_bad_fields() {
        assert_eq!(
            parse_task_op("TASK: VERIFY | rarity-a2c3d4 | x", 420),
            Err(TaskDropReason::UnknownOp)
        );
        assert_eq!(
            parse_task_op("TASK: NEW | rarity-a2c3d4 | @applejack", 420),
            Err(TaskDropReason::MalformedFields)
        );
        assert_eq!(
            parse_task_op("TASK: NEW | bad id | @applejack | goal", 420),
            Err(TaskDropReason::MalformedFields)
        );
        assert_eq!(
            parse_task_op("TASK: NEW | rarity-a2c3d4 | bad owner | goal", 420),
            Err(TaskDropReason::MalformedFields)
        );
        assert_eq!(
            parse_task_op("TASK: DONE | rarity-a2c3d4 |", 420),
            Err(TaskDropReason::MalformedFields)
        );
        let long = format!("TASK: DONE | rarity-a2c3d4 | {}", "x".repeat(500));
        assert_eq!(parse_task_op(&long, 420), Err(TaskDropReason::TooLong));
    }

    #[test]
    fn task_ids_are_sender_qualified_base32() {
        assert!(valid_task_id("rarity-a2c3d4"));
        assert!(valid_task_id("agent-1-aaaaaa"));
        assert!(!valid_task_id("rarity-a2c3d"));
        assert!(!valid_task_id("rarity-a2c3d44"));
        assert!(!valid_task_id("rarity-a2c3d0"));
        assert!(!valid_task_id("Rarity-a2c3d4"));
        assert!(!valid_task_id("-a2c3d4"));
        assert!(!valid_task_id("a2c3d4"));
    }

    #[test]
    fn ledger_replay_yields_one_owner_and_one_completion() {
        let (ledger, _dir) = temp_ledger("replay");
        let new = parse_task_op("TASK: NEW | rarity-a2c3d4 | @applejack | goal", 420)
            .expect("test fixture parses");
        let accept = parse_task_op("TASK: ACCEPT | rarity-a2c3d4 | @applejack", 420)
            .expect("test fixture parses");
        let done =
            parse_task_op("TASK: DONE | rarity-a2c3d4 | done", 420).expect("test fixture parses");

        assert_eq!(
            ledger.apply(CHANNEL, "rarity", &new, false),
            TaskApply::Applied
        );
        // Exact replays never mutate twice.
        assert_eq!(
            ledger.apply(CHANNEL, "rarity", &new, false),
            TaskApply::Duplicate
        );
        assert_eq!(
            ledger.apply(CHANNEL, "applejack", &accept, false),
            TaskApply::Applied
        );
        assert_eq!(
            ledger.apply(CHANNEL, "applejack", &accept, false),
            TaskApply::Duplicate
        );
        assert_eq!(
            ledger.apply(CHANNEL, "applejack", &done, false),
            TaskApply::Applied
        );
        assert_eq!(
            ledger.apply(CHANNEL, "applejack", &done, false),
            TaskApply::Duplicate
        );

        let record = ledger.get("rarity-a2c3d4").expect("task is ledgered");
        assert_eq!(record.state, TaskState::Done);
        assert_eq!(record.accepter.as_deref(), Some("applejack"));
        assert_eq!(record.outcome.as_deref(), Some("done"));
    }

    #[test]
    fn ledger_survives_restart_with_one_owner() {
        let (ledger, _dir) = temp_ledger("restart");
        let new = parse_task_op("TASK: NEW | rarity-a2c3d4 | @applejack | goal", 420)
            .expect("test fixture parses");
        let accept = parse_task_op("TASK: ACCEPT | rarity-a2c3d4 | @applejack", 420)
            .expect("test fixture parses");
        assert_eq!(
            ledger.apply(CHANNEL, "rarity", &new, false),
            TaskApply::Applied
        );
        assert_eq!(
            ledger.apply(CHANNEL, "applejack", &accept, false),
            TaskApply::Applied
        );
        assert!(ledger.flush());

        let reopened = CoordTaskLedger::new(ledger.path.clone());
        assert_eq!(
            reopened.apply(CHANNEL, "applejack", &accept, false),
            TaskApply::Duplicate
        );
        assert_eq!(reopened.list().len(), 1);
    }

    #[test]
    fn overlapping_flushes_preserve_the_newer_acceptance_on_restart() {
        let (ledger, _dir) = temp_ledger("concurrent");
        let offer = parse_task_op(OFFER, 420).unwrap();
        let accept = parse_task_op(ACCEPT, 420).unwrap();
        assert_eq!(
            ledger.apply(CHANNEL, PUBLISHER, &offer, false),
            TaskApply::Applied
        );

        // Pause the first writer after its snapshot. The owner can update the
        // map now, but the second writer must wait until the first rename.
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::scope(|scope| {
            let ledger = &ledger;
            assert!(ledger.flush_with(|path, snapshot| {
                assert_eq!(snapshot.tasks[offer.task_id()].state, TaskState::Offered);
                scope.spawn(move || {
                    assert_eq!(
                        ledger.apply(CHANNEL, OWNER, &accept, false),
                        TaskApply::Applied
                    );
                    assert!(matches!(
                        ledger.flush_lock.try_lock(),
                        Err(std::sync::TryLockError::WouldBlock)
                    ));
                    tx.send(()).unwrap();
                    assert!(ledger.flush());
                });
                rx.recv_timeout(std::time::Duration::from_secs(5)).unwrap();
                persist(path, snapshot)
            }));
        });

        let reopened = CoordTaskLedger::new(ledger.path.clone());
        let task = reopened.get(offer.task_id()).unwrap();
        assert_eq!(task.state, TaskState::Accepted);
        assert_eq!(task.accepter.as_deref(), Some(OWNER));
    }

    #[test]
    fn terminal_transitions_reject_foreign_senders() {
        let (ledger, _dir) = temp_ledger("owners");
        let new = parse_task_op("TASK: NEW | rarity-a2c3d4 | @applejack | goal", 420)
            .expect("test fixture parses");
        let accept = parse_task_op("TASK: ACCEPT | rarity-a2c3d4 | @applejack", 420)
            .expect("test fixture parses");
        let done =
            parse_task_op("TASK: DONE | rarity-a2c3d4 | done", 420).expect("test fixture parses");

        ledger.apply(CHANNEL, "rarity", &new, false);
        // A stranger cannot claim a task offered to someone else.
        assert_eq!(
            ledger.apply(CHANNEL, "fluttershy", &accept, false),
            TaskApply::Ignored(TaskDropReason::NotOwner)
        );
        ledger.apply(CHANNEL, "applejack", &accept, false);
        assert_eq!(
            ledger.apply(CHANNEL, "fluttershy", &done, false),
            TaskApply::Ignored(TaskDropReason::NotOwner)
        );
        let record = ledger.get("rarity-a2c3d4").expect("task is ledgered");
        assert_eq!(record.state, TaskState::Accepted);
        assert_eq!(record.accepter.as_deref(), Some("applejack"));
        assert_eq!(record.outcome, None);
    }

    #[test]
    fn done_on_unknown_task_is_a_no_op() {
        let (ledger, _dir) = temp_ledger("unknown");
        let done =
            parse_task_op("TASK: DONE | rarity-a2c3d4 | done", 420).expect("test fixture parses");
        assert_eq!(
            ledger.apply(CHANNEL, "applejack", &done, false),
            TaskApply::Ignored(TaskDropReason::StateConflict)
        );
        assert!(ledger.list().is_empty());
    }

    #[tokio::test]
    async fn non_allowlisted_offerer_is_struck_without_a_ledger_row() {
        let (ledger, _dir) = temp_ledger("allowlist");
        let hook = hook(Arc::new(ledger), &[PUBLISHER]);
        let outcome = hook
            .execute(
                &inbound(
                    "coord@conference.example/fluttershy",
                    "TASK: NEW | rarity-a2c3d4 | @applejack | goal",
                ),
                &HookContext::default(),
            )
            .await;
        assert!(matches!(outcome, Ok(HookOutcome::Reject { .. })));
        assert!(hook.ledger.list().is_empty());
        assert!(
            hook.diagnostics
                .counts()
                .iter()
                .any(|(label, count)| *label == "not_allowed_publisher" && *count == 1)
        );
    }

    #[tokio::test]
    async fn room_publisher_entry_allows_offers_but_never_claims_for_another_owner() {
        let (ledger, _dir) = temp_ledger("room-entry");
        let hook = hook(Arc::new(ledger), &[CHANNEL]);
        let ctx = HookContext::default();
        assert!(matches!(
            hook.execute(&inbound(PUBLISHER, OFFER), &ctx).await,
            Ok(HookOutcome::Continue { .. })
        ));
        assert!(matches!(
            hook.execute(&inbound(PUBLISHER, ACCEPT), &ctx).await,
            Ok(HookOutcome::Reject { reason }) if reason.contains("not_owner")
        ));
        let task = hook.ledger.get("rarity-a2c3d4").unwrap();
        assert_eq!(task.created_by, PUBLISHER);
        assert_eq!(task.state, TaskState::Offered);
        assert!(hook.ledger.flush());
    }

    #[tokio::test]
    async fn task_ingest_never_substitutes_the_owner_or_another_room_for_the_actor() {
        let (ledger, _dir) = temp_ledger("actor");
        let other = "other@conference.example/rarity";
        let hook = hook(Arc::new(ledger), &[PUBLISHER, CHANNEL, other]);
        for actor in [
            None,
            Some(CHANNEL),
            Some(other),
            Some("coord@conference.example/"),
        ] {
            let mut event = inbound(PUBLISHER, OFFER);
            if let HookEvent::Inbound { sender_id, .. } = &mut event {
                *sender_id = actor.map(str::to_string);
            }
            assert!(matches!(
                hook.execute(&event, &HookContext::default()).await,
                Ok(HookOutcome::Reject { .. })
            ));
        }
        assert!(hook.ledger.list().is_empty());
    }

    #[tokio::test]
    async fn malformed_line_is_struck_and_allowlisted_new_is_ledgered() {
        let (ledger, _dir) = temp_ledger("ingest");
        let hook = hook(Arc::new(ledger), &[PUBLISHER]);
        let malformed = hook
            .execute(
                &inbound(PUBLISHER, "TASK: VERIFY | rarity-a2c3d4 | x"),
                &HookContext::default(),
            )
            .await;
        assert!(matches!(malformed, Ok(HookOutcome::Reject { .. })));

        let accepted = hook
            .execute(&inbound(PUBLISHER, OFFER), &HookContext::default())
            .await;
        assert!(matches!(accepted, Ok(HookOutcome::Continue { .. })));
        assert_eq!(hook.ledger.list().len(), 1);
        assert_eq!(hook.ledger.list()[0].created_by, PUBLISHER);
        assert!(matches!(
            hook.execute(&inbound(PUBLISHER, OFFER), &HookContext::default()).await,
            Ok(HookOutcome::Reject { reason }) if reason.contains("duplicate")
        ));
        assert!(hook.ledger.flush());
    }

    #[tokio::test]
    async fn xmpp_handoff_without_self_echoes_completes_on_the_observer() {
        let dir = tempfile::tempdir().unwrap();
        let transcript = [
            (PUBLISHER, OFFER),
            (OWNER, ACCEPT),
            (OWNER, "TASK: DONE | rarity-a2c3d4 | finished"),
        ];
        for (nick, expected) in [
            ("rarity", None),
            ("applejack", Some(TaskState::Offered)),
            ("observer", Some(TaskState::Done)),
        ] {
            let ledger = Arc::new(CoordTaskLedger::new(
                dir.path().join(format!("{nick}.json")),
            ));
            let hook = hook(Arc::clone(&ledger), &[PUBLISHER]);
            let local = format!("{CHANNEL}/{nick}");
            for (sender, line) in transcript {
                // XMPP filters self-echoes. A queued outbound event must never
                // stand in for a delivery confirmation on the sender's ledger.
                let event = if sender == local {
                    HookEvent::Outbound {
                        user_id: local.clone(),
                        channel: "xmpp".into(),
                        content: line.into(),
                        thread_id: None,
                        policy_scope: Some(CHANNEL.into()),
                    }
                } else {
                    inbound(sender, line)
                };
                hook.execute(&event, &HookContext::default()).await.unwrap();
            }
            assert_eq!(ledger.get("rarity-a2c3d4").map(|task| task.state), expected);
            assert!(ledger.flush());
        }
    }

    #[tokio::test]
    async fn xmpp_owner_and_accepter_use_the_full_occupant_jid_in_the_offering_room() {
        let (ledger, _dir) = temp_ledger("occupant");
        let hook = hook(Arc::new(ledger), &[PUBLISHER]);
        let ctx = HookContext::default();
        hook.execute(&inbound(PUBLISHER, OFFER), &ctx)
            .await
            .unwrap();
        let short = "TASK: ACCEPT | rarity-a2c3d4 | @applejack";
        assert!(matches!(
            hook.execute(&inbound(OWNER, short), &ctx).await,
            Ok(HookOutcome::Reject { reason }) if reason.contains("not_owner")
        ));
        for content in [ACCEPT, "TASK: DONE | rarity-a2c3d4 | finished"] {
            assert!(matches!(
                hook.execute(&inbound(OWNER, content), &ctx).await,
                Ok(HookOutcome::Continue { .. })
            ));
        }
        let task = hook.ledger.get("rarity-a2c3d4").unwrap();
        assert_eq!(task.owner, OWNER);
        assert_eq!(task.accepter.as_deref(), Some(OWNER));
        assert_eq!(task.state, TaskState::Done);
        assert!(hook.ledger.flush());
    }

    #[test]
    fn even_an_admin_cannot_transition_a_task_from_another_room() {
        let (ledger, _dir) = temp_ledger("channel");
        let offer = parse_task_op(OFFER, 420).unwrap();
        let accept = parse_task_op(ACCEPT, 420).unwrap();
        assert_eq!(
            ledger.apply(CHANNEL, PUBLISHER, &offer, false),
            TaskApply::Applied
        );
        assert_eq!(
            ledger.apply(
                "other@conference.example",
                "other@conference.example/sun",
                &accept,
                true
            ),
            TaskApply::Ignored(TaskDropReason::StateConflict)
        );
    }

    #[tokio::test]
    async fn only_an_exact_occupant_admin_can_reassign_in_a_room() {
        let (ledger, _dir) = temp_ledger("admin");
        let mut hook = hook(Arc::new(ledger), &[PUBLISHER]);
        let admin = "coord@conference.example/sun";
        let claim = "TASK: ACCEPT | rarity-a2c3d4 | @coord@conference.example/other";
        let ctx = HookContext::default();
        hook.execute(&inbound(PUBLISHER, OFFER), &ctx)
            .await
            .unwrap();
        for (entry, expected) in [
            ("sun@example.org", TaskState::Offered),
            (admin, TaskState::Accepted),
        ] {
            hook.state = CoordinationState::new(vec![CHANNEL.into()], vec![entry.into()], None);
            let outcome = hook.execute(&inbound(admin, claim), &ctx).await.unwrap();
            assert_eq!(
                matches!(outcome, HookOutcome::Continue { .. }),
                expected == TaskState::Accepted
            );
            assert_eq!(hook.ledger.get("rarity-a2c3d4").unwrap().state, expected);
        }
        assert!(hook.ledger.flush());
    }

    #[tokio::test]
    async fn non_coordination_channels_and_other_tags_are_inert() {
        let (ledger, _dir) = temp_ledger("inert");
        let hook = hook(Arc::new(ledger), &["rarity"]);
        let mut event = inbound("rarity", "TASK: NEW | rarity-a2c3d4 | @applejack | goal");
        if let HookEvent::Inbound { policy_scope, .. } = &mut event {
            *policy_scope = Some("casual@conference.example".to_string());
        }
        assert!(matches!(
            hook.execute(&event, &HookContext::default()).await,
            Ok(HookOutcome::Continue { .. })
        ));
        assert!(hook.ledger.list().is_empty());
        assert!(matches!(
            hook.execute(
                &inbound("rarity", "STATUS: all good"),
                &HookContext::default()
            )
            .await,
            Ok(HookOutcome::Continue { .. })
        ));
    }

    #[test]
    fn diagnostics_labels_are_stable_and_body_free() {
        let diagnostics = TaskDiagnostics::default();
        diagnostics.record_drop(TaskDropReason::UnknownOp);
        diagnostics.record_drop(TaskDropReason::UnknownOp);
        diagnostics.record_load_failure();
        let counts = diagnostics.counts();
        assert_eq!(counts.len(), OP_LABELS.len() + REASON_COUNT + 1);
        assert_eq!(
            counts
                .iter()
                .find(|(label, _)| *label == "unknown_op")
                .map(|(_, count)| *count),
            Some(2)
        );
        assert_eq!(
            counts
                .iter()
                .find(|(label, _)| *label == LOAD_FAILURE_LABEL)
                .map(|(_, count)| *count),
            Some(1)
        );
        assert_eq!(diagnostics.load_failures(), 1);
    }

    /// `LedgerFile` with `count` offered records, as the daemon would write it.
    fn ledger_file_with(count: usize) -> LedgerFile {
        let tasks = (0..count)
            .map(|index| {
                let task_id = fixture_task_id(index);
                let record = TaskRecord {
                    task_id: task_id.clone(),
                    owner: "applejack".to_string(),
                    accepter: None,
                    goal: "goal".to_string(),
                    created_by: "rarity".to_string(),
                    channel: CHANNEL.to_string(),
                    state: TaskState::Offered,
                    created_at_secs: 1,
                    updated_at_secs: 1,
                    reference_url: None,
                    outcome: None,
                };
                (task_id, record)
            })
            .collect();
        LedgerFile { tasks }
    }

    /// A valid `<slug>-<6-char-base32>` task id, unique per index.
    fn fixture_task_id(index: usize) -> String {
        format!("agent{index:06}-aaaaaa")
    }

    /// `count` valid task ids, ascending so they match [`ledger_file_with`].
    fn task_ids(count: usize) -> Vec<String> {
        (0..count).map(fixture_task_id).collect()
    }

    fn offer(task_id: &str) -> TaskOp {
        parse_task_op(&format!("TASK: NEW | {task_id} | @applejack | goal"), 420)
            .expect("test fixture parses")
    }

    /// Write `file` to `path` and reopen the ledger over those bytes.
    fn ledger_over(path: &std::path::Path, file: &LedgerFile) -> CoordTaskLedger {
        assert!(persist(path, file));
        CoordTaskLedger::new(path.to_path_buf())
    }

    fn count_label(diagnostics: &TaskDiagnostics, label: &str) -> u64 {
        diagnostics
            .counts()
            .into_iter()
            .find(|(name, _)| *name == label)
            .map(|(_, count)| count)
            .unwrap_or_default()
    }

    #[test]
    fn corrupt_ledger_file_pauses_ingestion_and_keeps_the_original_bytes() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("corrupt.json");
        let original = "{\"tasks\": {\"a\": ";
        std::fs::write(&path, original).unwrap();

        let ledger = CoordTaskLedger::new(path.clone());
        assert_eq!(ledger.paused_reason(), Some(LedgerPauseReason::Corrupt));
        assert_eq!(ledger.paused_byte_len(), Some(original.len() as u64));
        assert!(ledger.list().is_empty());

        // Every operation is refused, so no replay can be re-applied.
        let op = offer("rarity-a2c3d4");
        assert_eq!(
            ledger.apply(CHANNEL, "rarity", &op, false),
            TaskApply::Ignored(TaskDropReason::LedgerUnavailable)
        );
        // A flush reports success but must never write over the refused file.
        assert!(ledger.flush());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), original);

        // The pause survives a second restart with the file still in place.
        let reopened = CoordTaskLedger::new(path.clone());
        assert_eq!(reopened.paused_reason(), Some(LedgerPauseReason::Corrupt));
        assert_eq!(
            reopened.apply(CHANNEL, "rarity", &op, false),
            TaskApply::Ignored(TaskDropReason::LedgerUnavailable)
        );
        assert!(reopened.flush());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), original);
    }

    #[test]
    fn oversize_ledger_file_pauses_ingestion() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("oversize.json");
        // Valid ledger JSON padded past the accepted persisted size.
        let mut json = serde_json::to_vec(&ledger_file_with(1)).unwrap();
        json.resize(MAX_PERSISTED_BYTES as usize + 1, b' ');
        std::fs::write(&path, &json).unwrap();

        let ledger = CoordTaskLedger::new(path.clone());
        assert_eq!(ledger.paused_reason(), Some(LedgerPauseReason::Oversize));
        assert_eq!(ledger.paused_byte_len(), Some(json.len() as u64));
        assert_eq!(
            ledger.apply(CHANNEL, "rarity", &offer("rarity-a2c3d4"), false),
            TaskApply::Ignored(TaskDropReason::LedgerUnavailable)
        );
        assert!(ledger.flush());
        assert_eq!(std::fs::metadata(&path).unwrap().len(), json.len() as u64);
    }

    #[test]
    fn over_cap_ledger_file_pauses_ingestion_without_eviction() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("over-cap.json");
        let file = ledger_file_with(MAX_LEDGER_TASKS + 1);
        let ledger = ledger_over(&path, &file);

        assert_eq!(ledger.paused_reason(), Some(LedgerPauseReason::OverCap));
        // Not one record was silently evicted.
        assert!(ledger.list().is_empty());
        assert_eq!(
            ledger.apply(CHANNEL, "rarity", &offer("rarity-a2c3d4"), false),
            TaskApply::Ignored(TaskDropReason::LedgerUnavailable)
        );
        assert!(ledger.flush());
        let reread = CoordTaskLedger::new(path);
        assert_eq!(reread.paused_reason(), Some(LedgerPauseReason::OverCap));
        assert_eq!(
            reread.paused_byte_len(),
            Some(std::fs::metadata(reread.path.clone()).unwrap().len())
        );
    }

    #[test]
    fn ledger_at_exactly_the_cap_still_loads_and_refuses_new_offers() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("at-cap.json");
        let ids = task_ids(MAX_LEDGER_TASKS);
        let ledger = ledger_over(&path, &ledger_file_with(MAX_LEDGER_TASKS));

        assert_eq!(ledger.paused_reason(), None);
        assert_eq!(ledger.list().len(), MAX_LEDGER_TASKS);
        // Duplicate detection is preserved at the cap.
        assert_eq!(
            ledger.apply(CHANNEL, "rarity", &offer(&ids[0]), false),
            TaskApply::Duplicate
        );
        // A genuinely new offer is still refused with LedgerFull at the cap.
        assert_eq!(
            ledger.apply(CHANNEL, "rarity", &offer("rarity-a2c3d4"), false),
            TaskApply::Ignored(TaskDropReason::LedgerFull)
        );
    }

    #[test]
    fn missing_file_still_initializes_a_new_ledger() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("absent.json");
        let ledger = CoordTaskLedger::new(path.clone());

        assert_eq!(ledger.paused_reason(), None);
        assert_eq!(ledger.paused_byte_len(), None);
        assert_eq!(
            ledger.apply(CHANNEL, "rarity", &offer("rarity-a2c3d4"), false),
            TaskApply::Applied
        );
        assert!(ledger.flush());
        assert_eq!(CoordTaskLedger::new(path).list().len(), 1);
    }

    #[tokio::test]
    async fn paused_ledger_rejects_lines_and_reports_the_load_failure() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("paused-hook.json");
        let original = "{\"tasks\": {\"a\": ";
        std::fs::write(&path, original).unwrap();
        let ledger = Arc::new(CoordTaskLedger::new(path.clone()));
        let hook = hook(Arc::clone(&ledger), &["rarity"]);

        assert_eq!(count_label(&hook.diagnostics, LOAD_FAILURE_LABEL), 1);
        assert!(matches!(
            hook.execute(&inbound("rarity", OFFER), &HookContext::default())
                .await,
            Ok(HookOutcome::Reject { .. })
        ));
        assert_eq!(
            count_label(&hook.diagnostics, TaskDropReason::LedgerUnavailable.label()),
            1
        );
        assert!(hook.ledger.list().is_empty());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), original);
    }

    #[test]
    fn shared_diagnostics_record_the_load_failure_once() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("shared.json");
        std::fs::write(&path, "{\"tasks\": {\"a\": ").unwrap();
        let ledger = Arc::new(CoordTaskLedger::new(path));
        let shared = Arc::new(TaskDiagnostics::default());

        let paused_hook =
            hook(Arc::clone(&ledger), &["rarity"]).with_shared_diagnostics(Arc::clone(&shared));
        assert_eq!(shared.load_failures(), 1);
        assert_eq!(count_label(&shared, LOAD_FAILURE_LABEL), 1);
        // A healthy ledger never trips the counter.
        let (healthy, _dir) = temp_ledger("shared-healthy");
        let _healthy_hook =
            hook(Arc::new(healthy), &["rarity"]).with_shared_diagnostics(Arc::clone(&shared));
        assert_eq!(shared.load_failures(), 1);
        drop(paused_hook);
    }
}
