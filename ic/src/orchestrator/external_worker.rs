//! WebSocket client for external workers speaking the `lunarwing-agent-v1`
//! protocol.
//!
//! External workers are persistent containers (Pebble, OpenCode, Kimi Code, etc.) that the
//! orchestrator connects to on demand rather than creating per-job.

use std::borrow::Cow;
use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicU8, AtomicU64, AtomicUsize, Ordering};
use std::time::Duration;

use chrono::Utc;
use futures::{SinkExt, StreamExt};
pub use lunarwing_common::PromptContextMessage as ConversationMessage;
use secrecy::ExposeSecret;
use serde::{Deserialize, Serialize};
use sha2::Digest;
use tokio::sync::{Mutex, RwLock, broadcast, mpsc, watch};
use uuid::Uuid;

use crate::channels::web::types::SseEvent;
use crate::config::{ExternalWorkerConfig, LoadBalanceStrategy};
use crate::context::{ContextManager, JobContext, JobState};
use crate::db::Database;
use crate::error::OrchestratorError;
use crate::history::ActivityId;
use crate::hooks::{HookError, HookEvent, HookOutcome, HookRegistry};
use crate::orchestrator::harness::SecretValueRedactor;
use crate::safety::SafetyLayer;
use crate::tools::builtin::memory::resolve_memory_write_target;
use crate::tools::permissions::{
    PermissionState, gitlab_permission_alias_conflict, permission_setting_keys,
};
use crate::tools::rate_limiter::RateLimitResult;
use crate::tools::{
    ApprovalContext, Tool, ToolRegistry, is_autonomous_tool_denylisted, prepare_tool_params,
    redact_params,
};
use crate::workspace::{is_engine_internal_path, is_system_prompt_file, normalize_path};

// ── Protocol types ──────────────────────────────────────────────────

/// Primary WebSocket subprotocol spoken by external workers.
pub const SUBPROTOCOL: &str = "lunarwing-agent-v1";

#[derive(Debug, Serialize, Deserialize)]
struct Envelope {
    id: String,
    #[serde(rename = "type")]
    msg_type: String,
    timestamp: String,
    payload: serde_json::Value,
}

impl Envelope {
    fn new(msg_type: &str, payload: serde_json::Value) -> Self {
        Self {
            id: Uuid::new_v4().to_string(),
            msg_type: msg_type.to_string(),
            timestamp: Utc::now().to_rfc3339(),
            payload,
        }
    }
}

#[derive(Debug, Deserialize)]
struct ReadyPayload {
    worker_id: String,
    #[allow(dead_code)]
    version: String,
    #[allow(dead_code)]
    mode: String,
    /// Optional worker-advertised capabilities (WI#328). Workers that
    /// understand the runtime control channel advertise `"task_prompt"`;
    /// the field is absent on older workers, which therefore read as
    /// unsupported and get an explicit rejection instead of a silently
    /// dropped prompt.
    #[serde(default)]
    capabilities: Vec<String>,
}

#[derive(Debug, Deserialize)]
struct TaskProgressPayload {
    #[allow(dead_code)]
    task_id: String,
    delta: String,
    #[allow(dead_code)]
    done: bool,
}

/// A structured `cron.tick` event carried into a cron-mode worker job (WI#325).
///
/// The host-side cron supervisor attaches this to `TaskContext` on every tick
/// dispatch so the worker surfaces as a live mission: it learns the mission
/// id, the schedule it is firing on, the durable goal, and its position in
/// the tick/re-entry chain — no bespoke worker integration required. Older
/// workers simply ignore the unknown context field.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct CronTick {
    /// Always `"cron.tick"` — lets workers pattern-match the event.
    pub event: String,
    /// Stable mission identifier (config `mission_id` or `cron-worker-<name>`).
    pub mission_id: String,
    /// Cron expression the mission fires on.
    pub schedule: String,
    /// The mission's durable goal text.
    pub goal: String,
    /// Persisted, 1-based scheduled tick counter; 0 denotes a manual test fire.
    pub tick_index: u64,
    /// Which attempt of this tick this job is (0 = first dispatch,
    /// >0 = supervisor re-entry after wedge/failure).
    pub chain_index: u32,
    /// RFC3339 time the tick fired.
    pub fired_at: String,
}

/// Context passed to external workers with task requests.
///
/// All fields are optional with serde defaults for backward compatibility —
/// older workers that don't understand these fields will still work.
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct TaskContext {
    /// Workspace/project directory path.
    // Omit when None: TS bridges treat an explicit JSON `null` differently
    // from an absent field. Kimi's `lunarwing_runtime.ts` rejects
    // `project_dir: null` ("context.project_dir must be a string") while
    // accepting an absent key, so serializing None as null breaks every kimi
    // job dispatched without an explicit project dir. Pebble (Rust) and
    // OpenCode (TS) treat both shapes as None/undefined.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub project_dir: Option<String>,
    /// Recent conversation messages for context.
    pub conversation_history: Vec<ConversationMessage>,
    /// Environment variables to inject into the worker process.
    pub environment: HashMap<String, String>,
    /// User ID who initiated the task.
    pub user_id: String,
    /// Arbitrary metadata key-value pairs.
    pub metadata: HashMap<String, String>,
    /// Structured `cron.tick` event; present only on cron-mode dispatches
    /// (WI#325). Omitted entirely for ordinary task dispatches.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cron_tick: Option<CronTick>,
}

pub fn build_task_context(
    user_id: &str,
    project_dir: Option<&str>,
    environment: HashMap<String, String>,
    conversation_history: Vec<ConversationMessage>,
    metadata: HashMap<String, String>,
) -> TaskContext {
    TaskContext {
        user_id: user_id.to_string(),
        project_dir: project_dir.map(String::from),
        environment,
        conversation_history,
        metadata,
        cron_tick: None,
    }
}

/// Whether a worker endpoint URL is a cleartext `ws://` reach to a
/// non-loopback host — the condition that strips the tool allowlist (CQ-7).
///
/// Classification uses `http::Uri::host()` — the host the connection would
/// actually go to — and FAILS CLOSED (MR !1521 DD-9): a cleartext URL that
/// cannot be confidently classified (unparseable, missing authority, or
/// carrying userinfo) counts as non-loopback. Userinfo must never be
/// classified as loopback: `ws://localhost:9000@agent-hub.example/kimi`
/// connects to `agent-hub.example`, and a naive split-based host extraction
/// used to call that "localhost" and keep the allowlist.
fn is_cleartext_non_loopback(url: &str) -> bool {
    if !url.starts_with("ws://") {
        return false;
    }
    let Ok(uri) = url.parse::<http::Uri>() else {
        return true;
    };
    let Some(authority) = uri.authority() else {
        return true;
    };
    if authority.as_str().contains('@') {
        return true;
    }
    uri.host().is_none_or(|host| !is_loopback(host))
}

/// Host display for the cleartext-endpoint warning, taken from the parsed
/// URI (never from worker-config raw text semantics).
fn endpoint_host_display(url: &str) -> String {
    url.parse::<http::Uri>()
        .ok()
        .and_then(|uri| uri.host().map(str::to_string))
        .unwrap_or_else(|| "[unparseable]".to_string())
}

fn is_loopback(host: &str) -> bool {
    host == "localhost"
        || host == "127.0.0.1"
        || host == "::1"
        || host == "[::1]"
        || host == "0.0.0.0"
}

/// Normalized host:port listener identity of a worker endpoint URL for the
/// shared-endpoint strip (MR !1571 review FE-1): the strip must catch the
/// obvious re-spellings of the same listener, not just the exact URL
/// string. The host is lowercased, every loopback spelling folds into one
/// class, the scheme-default port (80 for ws/http, 443 for wss/https) is
/// applied when the URL omits it, and the path and query are ignored. One
/// host:port that path-routes several containers therefore collapses to a
/// single key and strips all of them — a false share fails closed, while a
/// missed alias would silently keep the grant. The key names a listener,
/// not the container itself (MR !1582 review FT-2): a container also
/// reachable on a second host port, or behind a proxy on another port, is
/// not caught, and a real host literally named `loopback` collides with
/// the loopback class (it can only over-strip, which fails closed) — both
/// remain the operator's responsibility. An unparseable URL keeps only its
/// exact raw string as the key (exact-match behavior).
fn endpoint_container_key(url: &str) -> String {
    let Ok(uri) = url.parse::<http::Uri>() else {
        return url.to_string();
    };
    let Some(host) = uri.host() else {
        return url.to_string();
    };
    // Lowercase BEFORE the loopback fold: do not rely on the http::Uri
    // parser's host normalization for mixed-case loopback spellings.
    let lowered = host.to_ascii_lowercase();
    let host = if is_loopback(&lowered) {
        "loopback".to_string()
    } else {
        lowered
    };
    let port = uri.port_u16().unwrap_or(match uri.scheme_str() {
        Some("wss" | "https") => 443,
        _ => 80,
    });
    format!("{host}:{port}")
}

/// Operator-facing explanation appended to a worker handshake rejection when
/// the failure signature matches a subprotocol mismatch (HTTP 400/426 with no
/// echoed `Sec-WebSocket-Protocol`), the visible symptom of the daemon
/// running ahead of a still-legacy-only worker during a rolling upgrade.
const LEGACY_SUBPROTOCOL_HINT: &str = "the worker rejected the WebSocket \
     subprotocol offer; since 2.1.1 the daemon offers only `lunarwing-agent-v1` \
     (the `ironclaw-agent-v1` alias was removed), so this is usually a worker \
     container from an older release — recreate/upgrade worker containers in \
     the same maintenance window as the daemon";

/// Render a worker connect error, enriching the subprotocol-mismatch failure
/// signature (HTTP 400/426 rejection without an echoed subprotocol header)
/// with the rolling-upgrade operator hint. Any other error keeps its plain
/// `Display` form so unrelated failures — e.g. an auth rejection (401) with no
/// echoed protocol — stay unambiguous.
fn describe_connect_failure(error: &tokio_tungstenite::tungstenite::Error) -> String {
    use tokio_tungstenite::tungstenite::Error;
    use tokio_tungstenite::tungstenite::http::StatusCode;

    if let Error::Http(response) = error
        && matches!(
            response.status(),
            StatusCode::BAD_REQUEST | StatusCode::UPGRADE_REQUIRED
        )
    {
        let echoed_subprotocol = response.headers().get("sec-websocket-protocol").is_some();
        if !echoed_subprotocol {
            return format!("{error} ({LEGACY_SUBPROTOCOL_HINT})");
        }
    }
    error.to_string()
}

#[derive(Debug, Deserialize)]
struct TaskResultPayload {
    #[allow(dead_code)]
    task_id: String,
    status: String,
    output: String,
    error: Option<String>,
    duration_ms: u64,
}

/// Probe of an inbound frame's `type` field (MR !1521 DD-5): lets the read
/// loop reject an oversized `tool_call` frame BEFORE its payload is parsed
/// into a heap `Value`. `Cow` rather than `&str` (MR !1533 DP-1): serde_json
/// cannot borrow a string containing a JSON escape from the raw text, so a
/// borrowed probe misclassifies a frame whose type is spelled with an escape
/// (`"tool_call"`) and lets it fall through to the full `Envelope` parse.
/// With `Cow` the escaped spelling still classifies.
#[derive(Deserialize)]
struct TypeProbe<'a> {
    #[serde(rename = "type", borrow)]
    msg_type: Cow<'a, str>,
}

/// Optional `tool_list` payload (MR !1521 DD-10): when the worker sends a
/// `task_id` it must match the connection's job, same binding rule as
/// `tool_call`. An empty object is accepted; a missing/null payload or a
/// malformed task_id is rejected. A mismatched id is an error.
#[derive(Debug, Deserialize)]
struct ToolListPayload {
    #[serde(default)]
    task_id: Option<String>,
}

// ── Proxied tool path (WI#324) ──────────────────────────────────────

/// Tenant tool surface exposed to external workers over the existing WS
/// control channel (WI#324 "capability proxy"). Holds the in-process tool
/// registry, safety layer, and hook registry so a worker's `tool_call` frame
/// is dispatched with the same autonomous-execution hard gates as the other
/// background paths (jobs/routines) — the worker never receives credentials,
/// only sanitized tool results.
#[derive(Clone)]
pub struct ToolProxy {
    tools: Arc<ToolRegistry>,
    safety: Arc<SafetyLayer>,
    hooks: Arc<HookRegistry>,
}

impl ToolProxy {
    pub fn new(
        tools: Arc<ToolRegistry>,
        safety: Arc<SafetyLayer>,
        hooks: Arc<HookRegistry>,
    ) -> Self {
        Self {
            tools,
            safety,
            hooks,
        }
    }
}

// ── Runtime control channel (WI#328) ────────────────────────────────

/// Maximum length of a single control-channel prompt (16 KiB). The channel
/// carries TEXT directives only — validation happens daemon-side before
/// enqueue so worker bridges never have to defend against unbounded frames.
pub const MAX_CONTROL_PROMPT_LEN: usize = 16 * 1024;

/// Capability string a worker advertises in its `ready` payload when it
/// understands `task_prompt` / `task_prompt_ack` (WI#328).
pub const CAPABILITY_TASK_PROMPT: &str = "task_prompt";

/// Bound on a job's in-memory control queue (MR !1508 review CT-4). A full
/// queue rejects new prompts with `ExternalWorkerControlQueueFull` instead of
/// growing without bound.
pub const CONTROL_QUEUE_BOUND: usize = 32;

/// Total number of control prompts a single job will ever accept (CT-4).
/// Bounds the job-event volume a prompt flood can produce; each accepted
/// prompt already costs a persisted `control_prompt` row.
pub const MAX_CONTROL_PROMPTS_PER_JOB: u64 = 64;

/// Whether the worker running a job advertised the `task_prompt` capability
/// in its `ready` handshake (WI#328, MR !1508 review CT-1). Until the
/// handshake completes the state is [`ControlCapability::Unknown`]; prompts
/// submitted in that window are rejected as "still connecting" rather than
/// silently queued for a worker that may drop them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ControlCapability {
    /// Connection/handshake has not completed yet (or the reservation was
    /// released before dispatch).
    Unknown,
    /// The worker advertised `task_prompt` support.
    Supported,
    /// The worker completed its handshake without advertising `task_prompt`.
    Unsupported,
}

impl ControlCapability {
    fn from_u8(value: u8) -> Self {
        match value {
            1 => Self::Supported,
            2 => Self::Unsupported,
            _ => Self::Unknown,
        }
    }

    fn to_u8(self) -> u8 {
        match self {
            Self::Unknown => 0,
            Self::Supported => 1,
            Self::Unsupported => 2,
        }
    }
}

/// Worker → daemon `tool_call` frame payload (WI#324).
#[derive(Debug, Deserialize)]
struct ToolCallPayload {
    /// Worker-assigned correlation id, echoed verbatim in the reply.
    call_id: String,
    /// Registered tool name, e.g. "memory_write".
    name: String,
    /// Tool arguments (validated by the safety layer before execution).
    #[serde(default)]
    arguments: serde_json::Value,
    /// Task the call belongs to. Required and must equal the connection's
    /// job id (MR !1506 review CQ-7): pooled sockets are reused across jobs,
    /// so every call must bind itself to the job it claims to serve.
    #[serde(default)]
    task_id: Option<String>,
}

/// Daemon → worker `tool_catalog` reply payload for `tool_list` requests:
/// the definitions of exactly the tools this worker's allowlist permits.
#[derive(Debug, Serialize)]
struct ToolCatalogEntry {
    name: String,
    description: String,
    parameters: serde_json::Value,
}

/// Per-task binding for the proxied tool path (WI#324): the shared proxy
/// (registry/safety/hooks) plus the worker's sanitized allowlist. Bundled so
/// `run_external_task` does not grow a parameter per new proxy concern.
#[derive(Clone)]
struct ToolProxyBinding {
    proxy: Option<ToolProxy>,
    allowlist: Arc<[String]>,
}

/// A queued runtime-control message for a RUNNING external worker task
/// (WI#328). Mirrors `job_prompt` semantics: `prompt` is the follow-up
/// instruction text, `done` signals "no more prompts coming, wrap up
/// cleanly", and `seq` gives monotonic per-job ordering so workers can
/// dedupe repeats.
#[derive(Debug, Clone)]
pub struct ControlPrompt {
    pub seq: u64,
    pub prompt: String,
    pub done: bool,
}

/// Worker's receipt for a delivered control prompt (`task_prompt_ack`).
#[derive(Debug, Deserialize)]
struct TaskPromptAckPayload {
    task_id: String,
    seq: u64,
    /// Whether the worker accepted the prompt (vs. dropping it, e.g. because
    /// the task was already wrapping up). Absent on pre-WI#328-ack workers;
    /// the ack frame itself is the delivery receipt, so a missing flag is
    /// recorded as accepted=true. The value is persisted on the `control_ack`
    /// row so a refused prompt does not masquerade as delivered in the audit
    /// trail (MR !1525 DI-8).
    accepted: Option<bool>,
}

// ── External job handle ─────────────────────────────────────────────

/// Why an external worker task is being cancelled (WI#325).
///
/// The cancel watch channel carries the reason so the persisted job record
/// and `job_events` distinguish a supervisor cancelling a wedged cron tick
/// from an owner cancelling a job.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CancelReason {
    /// Owner-initiated cancel (`cancel_job` tool, web route, `cancel_task`).
    User,
    /// Daemon shutdown drain.
    Shutdown,
    /// Cron mission supervisor cancelled a wedged tick job (WI#325).
    CronSupervisor,
}

impl CancelReason {
    pub fn message(self) -> &'static str {
        match self {
            Self::User => "Cancelled by user",
            Self::Shutdown => "Cancelled by daemon shutdown",
            Self::CronSupervisor => "Cancelled by cron supervisor (heartbeat lapse)",
        }
    }
}

/// Commands accepted by a running cron mission supervisor (WI#325).
///
/// Sent over the per-mission mpsc channel so manual fires and pause/resume
/// stay serialized with the scheduled loop — a manual tick can never overlap
/// a scheduled tick on the same worker workspace.
pub enum CronCommand {
    /// Fire one tick immediately (test-only surface; tick_index 0).
    FireNow,
    /// Pause the mission: scheduled fires are skipped until resumed. The
    /// pause is persisted and survives daemon restarts.
    Pause(CronCommandOrigin),
    /// Resume a paused mission and reset the circuit breaker.
    Resume(CronCommandOrigin),
    /// Query mission status (reply carries the persisted + live state).
    Status(tokio::sync::oneshot::Sender<CronMissionStatus>),
}

/// Where an owner cron command entered the system (MR !1531 DQ-5). The
/// `cron_paused`/`cron_resumed` audit rows carry it so the trail can tell
/// the LLM tool apart from the HTTP recovery route.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CronCommandOrigin {
    /// The `cron_mission` builtin tool inside an LLM turn.
    OwnerTool,
    /// The `POST /api/workers/{worker}/cron` web-gateway route.
    OwnerApi,
}

impl CronCommandOrigin {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::OwnerTool => "owner_tool",
            Self::OwnerApi => "owner_api",
        }
    }
}

/// Live + persisted state of one cron mission (WI#325).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct CronMissionStatus {
    pub mission_id: String,
    pub worker_name: String,
    pub paused: bool,
    pub tick_index: u64,
    pub consecutive_abandoned: u32,
    /// Sticky durability fault (WI#371): set when the mission's control-state
    /// read failed at startup (the mission started paused, fail-closed) or
    /// the last bounded-retry control-state write was exhausted — in both
    /// cases the reported state is NOT durable across a restart. Cleared by
    /// the next successful write. Control callers must surface this instead
    /// of treating an applied pause/resume as persisted.
    #[serde(default)]
    pub durability_error: Option<String>,
}

/// Owner-scoped control channel registration for one cron mission (WI#325).
pub(crate) struct CronMissionControl {
    pub owner_id: String,
    pub tx: tokio::sync::mpsc::Sender<CronCommand>,
}

/// Handle to a running external worker task.
pub struct ExternalJobHandle {
    pub job_id: Uuid,
    pub worker_name: String,
    /// User who owns the job (captured at reservation). `send_prompt`
    /// re-checks the caller against this as defense in depth — the tool and
    /// web routes already verify ownership, but the manager must not trust a
    /// bare `job_id`/`user_id` pair (MR !1508 review CT-5).
    owner_user_id: String,
    cancel_tx: watch::Sender<Option<CancelReason>>,
    /// Daemon → running-task control queue (WI#328). Bounded
    /// (`CONTROL_QUEUE_BOUND`); a full queue rejects new prompts. The
    /// receiver is taken by `execute_task` and drained inside the task's
    /// WebSocket read loop, which closes it when the loop exits so late
    /// senders get `ExternalWorkerTaskNotActive` instead of a false
    /// "queued" (MR !1508 review CT-2).
    prompt_tx: mpsc::Sender<ControlPrompt>,
    prompt_rx: Option<mpsc::Receiver<ControlPrompt>>,
    /// Next control-message sequence number (1-based, monotonic per job).
    next_seq: AtomicU64,
    /// Seq of the accepted `done=true` wrap-up prompt, 0 while none has been
    /// accepted (WI#328, MR !1537 review DW-4). Once set, `send_prompt`
    /// rejects every later prompt — `done` means the channel is closed to
    /// further input, and a queued-then-dropped prompt must never be acked
    /// as accepted.
    done_seq: AtomicU64,
    /// Capability learned from the worker's `ready` handshake (or the pooled
    /// connection's recorded handshake). Shared with the task loop, which
    /// sets it once the handshake completes.
    control_capability: Arc<AtomicU8>,
    started: bool,
}

impl ExternalJobHandle {
    fn new(job_id: Uuid, worker_name: String, owner_user_id: String) -> Self {
        let (cancel_tx, _cancel_rx) = watch::channel(None);
        let (prompt_tx, prompt_rx) = mpsc::channel(CONTROL_QUEUE_BOUND);
        Self {
            job_id,
            worker_name,
            owner_user_id,
            cancel_tx,
            prompt_tx,
            prompt_rx: Some(prompt_rx),
            next_seq: AtomicU64::new(0),
            done_seq: AtomicU64::new(0),
            control_capability: Arc::new(AtomicU8::new(ControlCapability::Unknown.to_u8())),
            started: false,
        }
    }

    pub fn cancel(&self) {
        self.cancel_with(CancelReason::User);
    }

    pub fn cancel_with(&self, reason: CancelReason) {
        self.cancel_tx.send_replace(Some(reason));
    }

    fn capability(&self) -> ControlCapability {
        ControlCapability::from_u8(self.control_capability.load(Ordering::Relaxed))
    }
}

// ── Manager ─────────────────────────────────────────────────────────

/// Manages connections to external worker endpoints.
pub struct ExternalWorkerManager {
    workers: HashMap<String, ExternalWorkerConfig>,
    load_balancers: HashMap<String, LoadBalancer>,
    pool: Arc<WorkerConnectionPool>,
    job_event_tx: Option<broadcast::Sender<(Uuid, String, SseEvent)>>,
    context_manager: Option<Arc<ContextManager>>,
    store: Option<Arc<dyn Database>>,
    /// Proxied tool path (WI#324). `None` = feature not wired; `tool_call`
    /// frames get an explicit error reply rather than being dropped.
    tool_proxy: Option<ToolProxy>,
    active_handles: Arc<RwLock<HashMap<Uuid, ExternalJobHandle>>>,
    /// Owner-scoped control channels of running cron mission supervisors
    /// (WI#325), keyed by worker name. Registered synchronously by
    /// `spawn_cron_supervisors` (std lock: only brief, await-free sections
    /// touch it) so a command issued right after spawn never races
    /// registration.
    pub(crate) cron_controls: Arc<std::sync::RwLock<HashMap<String, CronMissionControl>>>,
    /// The daemon owner id cron missions belong to (WI#325), recorded by
    /// `spawn_cron_supervisors`. Lets the command gate reject non-owners
    /// with one uniform error before any worker-mode lookup, so the error
    /// surface cannot be used to probe which workers are cron-mode (MR
    /// !1522 DE-9).
    pub(crate) cron_owner_id: std::sync::RwLock<Option<String>>,
    /// WI#464: last-known liveness state per worker name, recorded by the
    /// boot-time probe and the periodic re-probe.  In-process consumers read
    /// it through [`ExternalWorkerManager::worker_probe_states`]; `lunarwing
    /// doctor` is a separate process, so it dials live instead (see
    /// [`probe_configured_workers`]).
    probe_state: Arc<std::sync::RwLock<HashMap<String, WorkerProbeState>>>,
}

/// WI#464: liveness snapshot for a single configured worker, recorded by
/// the boot-time and periodic probes.  Observability only — never gates
/// boot, dispatch, or the worker itself.
#[derive(Debug, Clone, Serialize)]
pub struct WorkerProbeState {
    /// Worker name from config.
    pub worker: String,
    /// `true` if the last probe reached the endpoint (WS handshake ok).
    pub reachable: bool,
    /// Human-readable reason when unreachable (connection refused, timeout,
    /// protocol error).  Never contains the auth token.
    pub reason: Option<String>,
    /// Host:port display string (no token, no path) for log lines.
    pub endpoint_display: String,
    /// RFC3339 timestamp of the last probe.
    pub last_probe: chrono::DateTime<chrono::Utc>,
}

/// Cron entries grouped by normalized endpoint-listener key
/// (`endpoint_container_key`), keeping only keys shared by two or more
/// distinct entries (WI#396). An entry whose own endpoints alias each other
/// folds to one name per key and is not a share.
fn shared_cron_listener_groups(
    workers: &HashMap<String, ExternalWorkerConfig>,
) -> Vec<(String, Vec<String>)> {
    let mut names_by_key: HashMap<String, Vec<String>> = HashMap::new();
    for config in workers.values() {
        if !config.is_cron() {
            continue;
        }
        for endpoint in config.endpoints() {
            let names = names_by_key
                .entry(endpoint_container_key(&endpoint.url))
                .or_default();
            if !names.contains(&config.name) {
                names.push(config.name.clone());
            }
        }
    }
    names_by_key
        .into_iter()
        .filter(|(_, names)| names.len() > 1)
        .map(|(key, mut names)| {
            names.sort();
            (key, names)
        })
        .collect()
}

/// The effective cron-tick grant set of an entry, sorted and deduplicated —
/// the authority the WI#396 shared-listener comparison keys on.
fn canonical_cron_grants(config: &ExternalWorkerConfig) -> Vec<String> {
    let mut list = config
        .cron
        .as_ref()
        .map(|cron| cron.tool_allowlist.clone())
        .unwrap_or_default();
    list.sort();
    list.dedup();
    list
}

/// WI#396: two cron entries can point at the same worker container while
/// carrying *different* `cron.tool_allowlist` grants — the shared-endpoint
/// strip in `ExternalWorkerManager::new` skips cron entries (it strips only
/// non-cron entries sharing a cron entry's listener) and settings
/// resolution deduplicates only mission ids, so nothing else flags the
/// pairing. One container is one authority domain (MR !1549 EF-1): mission
/// B's tick can borrow mission A's grants through A's relay socket —
/// concurrent with A's tick, or later (a leftover process can wait for the
/// next task's socket). Fail closed: when a listener key's cron entries
/// carry differing grants, strip every cron grant on that key (the `error!`
/// names the entries). Identical grants on a shared key are the same
/// authority on both sides and stay, with a `warn!`.
fn strip_conflicting_shared_cron_grants(workers: &mut HashMap<String, ExternalWorkerConfig>) {
    let mut strip = Vec::new();
    for (key, names) in shared_cron_listener_groups(workers) {
        let quoted = names
            .iter()
            .map(|name| format!("'{name}'"))
            .collect::<Vec<_>>()
            .join(", ");
        let reference = workers
            .get(&names[0])
            .map(canonical_cron_grants)
            .unwrap_or_default();
        let identical = names[1..].iter().all(|name| {
            workers
                .get(name)
                .map(canonical_cron_grants)
                .unwrap_or_default()
                == reference
        });
        if identical {
            tracing::warn!(
                "External cron workers {quoted} share the endpoint listener '{key}' with \
                 identical cron.tool_allowlist grants (compared by host and port; path and \
                 query are ignored); keeping them — the authority is the same on both sides — \
                 but one container still mixes the missions' concurrency and job-event \
                 accounting. Give each cron mission its own container (WI#396)"
            );
        } else {
            tracing::error!(
                "External cron workers {quoted} share the endpoint listener '{key}' (compared \
                 by host and port; path and query are ignored) but carry differing \
                 cron.tool_allowlist grants; stripping every cron grant on the shared listener \
                 — one container is one authority domain, so a tick of one mission could \
                 otherwise borrow another mission's grants through that mission's relay \
                 socket, concurrent or later (a leftover process can wait for it). Give each \
                 cron mission its own container (WI#396)"
            );
            strip.extend(names);
        }
    }
    for name in strip {
        if let Some(cron) = workers
            .get_mut(&name)
            .and_then(|config| config.cron.as_mut())
        {
            cron.tool_allowlist = Vec::new();
        }
    }
}

impl ExternalWorkerManager {
    pub fn new(configs: Vec<ExternalWorkerConfig>) -> Self {
        let mut load_balancers = HashMap::new();
        let mut workers = HashMap::new();
        for mut config in configs {
            let cleartext_remote = config
                .endpoints()
                .iter()
                .any(|endpoint| is_cleartext_non_loopback(&endpoint.url));
            if cleartext_remote {
                for endpoint in config.endpoints() {
                    if is_cleartext_non_loopback(&endpoint.url) {
                        tracing::warn!(
                            "External worker '{}' endpoint uses cleartext ws:// for non-loopback host '{}'. \
                             Credentials and task data will be sent unencrypted. Use wss:// for remote workers.",
                            config.name,
                            endpoint_host_display(&endpoint.url)
                        );
                    }
                }
            }
            config.tool_allowlist =
                sanitize_tool_allowlist(&config.name, &config.tool_allowlist, cleartext_remote);
            // MR !1506 CQ-10: cron tick jobs draw authority from the separate
            // `cron.tool_allowlist`; sanitize it with the same rules.
            if let Some(cron) = config.cron.as_mut() {
                let cron_list_name = format!("{} (cron tick)", config.name);
                cron.tool_allowlist = sanitize_tool_allowlist(
                    &cron_list_name,
                    &cron.tool_allowlist,
                    cleartext_remote,
                );
            }
            // MR !1549 EF-1: a worker container is one authority domain
            // shared by every concurrent and successive job running in it —
            // any same-uid process can connect to another task's tool-proxy
            // relay socket and borrow that job's grant. A worker-level list
            // on a cron-mode worker would therefore be standing authority
            // available to every tick, defeating the CQ-10 split. Strip it:
            // a cron worker container never holds more than
            // `cron.tool_allowlist`.
            if config.is_cron() && !config.tool_allowlist.is_empty() {
                tracing::error!(
                    "External worker '{}' is mode=cron but sets a worker-level tool_allowlist; \
                     stripping it — a cron worker container holds only cron.tool_allowlist \
                     authority (ordinary dispatches to it get no proxied tools). The strip is \
                     applied per worker entry, but the authority domain is the container: never \
                     point an entry that has a tool_allowlist at the same endpoint as a \
                     mode=cron entry; give a cron mission its own container",
                    config.name
                );
                config.tool_allowlist = Vec::new();
            }
            let endpoints = config.endpoints();
            load_balancers.insert(
                config.name.clone(),
                LoadBalancer::new(endpoints, config.load_balance.clone()),
            );
            workers.insert(config.name.clone(), config);
        }

        // MR !1561 EV-1: the authority domain is the container, not the
        // config entry. A task-mode entry whose endpoint URL matches a cron
        // entry's endpoint points at the same container, so its worker-level
        // list would be borrowable by that container's ticks through a
        // concurrent task's relay socket — re-opening the cross-task
        // grant-borrow path the per-entry strip above closed. Strip such a
        // shared-endpoint entry's worker-level list too. Endpoints are
        // compared by normalized key (MR !1571 review FE-1), so the obvious
        // re-spellings (localhost vs 127.0.0.1, host case, the
        // scheme-default port, path/query differences) are caught; a
        // host:port that path-routes several containers collapses to one
        // key and strips all of them (fails closed). The key names a
        // host:port listener, not the container itself (MR !1582 review
        // FT-2): a container also published on a second host port, or
        // reached behind a proxy on another port, is not caught; those,
        // exotic aliases (/etc/hosts names), and a real host literally
        // named `loopback` (it folds into the loopback class and can only
        // over-strip, which fails closed) remain the operator's
        // responsibility — see WORKER-CONTAINERS.md.
        let cron_endpoint_keys: std::collections::HashSet<String> = workers
            .values()
            .filter(|config| config.is_cron())
            .flat_map(|config| {
                config
                    .endpoints()
                    .into_iter()
                    .map(|endpoint| endpoint_container_key(&endpoint.url))
            })
            .collect();
        if !cron_endpoint_keys.is_empty() {
            for config in workers.values_mut() {
                if config.is_cron() || config.tool_allowlist.is_empty() {
                    continue;
                }
                if config.endpoints().iter().any(|endpoint| {
                    cron_endpoint_keys.contains(&endpoint_container_key(&endpoint.url))
                }) {
                    tracing::error!(
                        "External worker '{}' shares an endpoint with a mode=cron worker \
                         (compared by host and port; path and query are ignored); \
                         stripping its worker-level tool_allowlist — one container is one \
                         authority domain, so a cron tick in that container could otherwise \
                         borrow this entry's grants through a concurrent task's relay socket. \
                         Give the cron mission its own container",
                        config.name
                    );
                    config.tool_allowlist = Vec::new();
                }
            }
        }

        // WI#396: cron entries sharing one container with differing cron
        // grants — detect and fail closed (the EV-1 strip above skips cron
        // entries, and settings resolution dedups only mission ids).
        strip_conflicting_shared_cron_grants(&mut workers);

        if !workers.is_empty() {
            tracing::info!(
                "External workers configured: {}",
                workers.keys().cloned().collect::<Vec<_>>().join(", ")
            );
        } else {
            // WI#882: an empty worker set makes the boot probe return early, so
            // a tenant whose lanes are enabled in mt-admin's registry but whose
            // config.toml carries no `[[sandbox.external_workers]]` block used
            // to log no worker-liveness lines at all — the operator saw a
            // "Connection refused" on dispatch and nothing in the log to
            // explain it. Say the absence out loud, once, at boot.
            tracing::info!(
                "No external workers configured (no [[sandbox.external_workers]] entries); \
                 no worker liveness probe will run"
            );
        }

        Self {
            workers,
            load_balancers,
            pool: Arc::new(WorkerConnectionPool::new(2, Duration::from_secs(300))),
            job_event_tx: None,
            context_manager: None,
            store: None,
            tool_proxy: None,
            active_handles: Arc::new(RwLock::new(HashMap::new())),
            cron_controls: Arc::new(std::sync::RwLock::new(HashMap::new())),
            cron_owner_id: std::sync::RwLock::new(None),
            probe_state: Arc::new(std::sync::RwLock::new(HashMap::new())),
        }
    }

    pub fn with_event_deps(
        mut self,
        event_tx: broadcast::Sender<(Uuid, String, SseEvent)>,
        context_manager: Arc<ContextManager>,
    ) -> Self {
        self.job_event_tx = Some(event_tx);
        self.context_manager = Some(context_manager);
        self
    }

    pub fn with_store(mut self, store: Arc<dyn Database>) -> Self {
        self.store = Some(store);
        self
    }

    /// Wire the proxied tool path (WI#324): workers may then invoke
    /// allowlisted in-process tools via `tool_call` frames on the task WS.
    pub fn with_tool_proxy(mut self, proxy: ToolProxy) -> Self {
        self.tool_proxy = Some(proxy);
        self
    }

    pub fn get_worker(&self, name: &str) -> Option<&ExternalWorkerConfig> {
        self.workers.get(name)
    }

    pub fn worker_names(&self) -> Vec<&str> {
        self.workers.keys().map(|s| s.as_str()).collect()
    }

    pub fn max_timeout_ms(&self) -> Option<u64> {
        self.workers.values().map(|worker| worker.timeout_ms).max()
    }

    pub fn is_empty(&self) -> bool {
        self.workers.is_empty()
    }

    /// Configs of workers running in cron (mission) mode (WI#325).
    pub(crate) fn cron_worker_configs(&self) -> Vec<ExternalWorkerConfig> {
        self.workers
            .values()
            .filter(|worker| worker.is_cron())
            .cloned()
            .collect()
    }

    pub(crate) fn context_manager_handle(&self) -> Option<&Arc<ContextManager>> {
        self.context_manager.as_ref()
    }

    pub(crate) fn store_handle(&self) -> Option<&Arc<dyn Database>> {
        self.store.as_ref()
    }

    pub(crate) fn event_tx_handle(&self) -> Option<&broadcast::Sender<(Uuid, String, SseEvent)>> {
        self.job_event_tx.as_ref()
    }

    /// Reserve a job ID before exposing its context or DB record to cancellation callers.
    pub async fn reserve_task(
        &self,
        job_id: Uuid,
        worker_name: &str,
        owner_user_id: &str,
    ) -> Result<(), OrchestratorError> {
        if !self.workers.contains_key(worker_name) {
            return Err(OrchestratorError::ExternalWorkerNotFound {
                worker_name: worker_name.to_string(),
            });
        }

        let mut handles = self.active_handles.write().await;
        if handles.contains_key(&job_id) {
            return Err(OrchestratorError::ExternalWorkerTaskAlreadyActive {
                worker_name: worker_name.to_string(),
                job_id,
            });
        }
        handles.insert(
            job_id,
            ExternalJobHandle::new(job_id, worker_name.to_string(), owner_user_id.to_string()),
        );
        Ok(())
    }

    /// Release a reservation when setup fails before task execution starts.
    pub async fn release_task_reservation(&self, job_id: Uuid) {
        let mut handles = self.active_handles.write().await;
        if handles.get(&job_id).is_some_and(|handle| !handle.started) {
            handles.remove(&job_id);
        }
    }

    /// Whether a job currently has a live external-task handle (reserved or
    /// running). Used by the `job_prompt` tool to route on actual manager
    /// state instead of a fallible store lookup (MR !1508 review CT-7).
    pub async fn is_task_active(&self, job_id: Uuid) -> bool {
        self.active_handles.read().await.contains_key(&job_id)
    }

    /// The job's control-channel capability, learned from the worker's
    /// `ready` handshake. `None` when no task with this id exists.
    pub async fn control_capability(&self, job_id: Uuid) -> Option<ControlCapability> {
        self.active_handles
            .read()
            .await
            .get(&job_id)
            .map(ExternalJobHandle::capability)
    }

    /// Test-only: force a job's control-channel capability without running a
    /// handshake, so tests can exercise the capability-gated paths.
    #[cfg(test)]
    pub(crate) async fn force_control_capability(
        &self,
        job_id: Uuid,
        capability: ControlCapability,
    ) {
        if let Some(handle) = self.active_handles.write().await.get_mut(&job_id) {
            handle
                .control_capability
                .store(capability.to_u8(), Ordering::Relaxed);
        }
    }

    /// Queue a runtime control prompt for a RUNNING external job (WI#328).
    ///
    /// The prompt is validated here (daemon side — text directives only, no
    /// shell/exec passthrough), assigned a monotonic per-job `seq`, and held
    /// in the job's bounded control queue until the task's WebSocket read
    /// loop delivers it as a `task_prompt` envelope. Delivery is
    /// **at-most-once**: a prompt whose send fails, or that is still queued
    /// when the task ends, is dropped and recorded as such in the job event
    /// log (`control_prompt` rows carry a SHA-256 digest and length so the
    /// audit trail shows exactly what a credentialed worker was told without
    /// logging prompt text). Workers that understand the channel ack with
    /// `task_prompt_ack` (persisted as `control_ack` with the worker's
    /// `accepted` flag, absent counting as accepted); acks for seqs the
    /// daemon never delivered are ignored.
    ///
    /// Rejections are explicit: unknown owner (same "no active task" shape
    /// as an unknown job, so job existence is not leaked), capability not
    /// advertised by the worker (`ExternalWorkerControlUnsupported`), full
    /// queue or per-job prompt cap (`ExternalWorkerControlQueueFull`), and
    /// invalid content (`ExternalWorkerInvalidControlPrompt`). Once a
    /// `done=true` wrap-up prompt is accepted, every later prompt is rejected
    /// (`ExternalWorkerTaskNotActive`, 409 on the web route): the worker
    /// closes its side of the channel when the wrap-up lands, so accepting
    /// more prompts would ack-and-drop them (MR !1537 review DW-4).
    ///
    /// Follow-up prompts do NOT extend the job's timeout/fuel budget — the
    /// task's existing deadline still applies (budget extension must be an
    /// explicit future directive, not implicit in prompting).
    ///
    /// Returns the assigned sequence number.
    pub async fn send_prompt(
        &self,
        job_id: Uuid,
        user_id: &str,
        content: &str,
        done: bool,
    ) -> Result<u64, OrchestratorError> {
        let not_active = |reason: &str| OrchestratorError::ExternalWorkerTaskNotActive {
            job_id,
            reason: reason.to_string(),
        };
        let invalid = |reason: &str| OrchestratorError::ExternalWorkerInvalidControlPrompt {
            job_id,
            reason: reason.to_string(),
        };

        let trimmed = content.trim();
        if trimmed.is_empty() {
            return Err(invalid("prompt content is empty"));
        }
        if trimmed.len() > MAX_CONTROL_PROMPT_LEN {
            return Err(invalid("prompt exceeds 16 KiB control-channel limit"));
        }
        if trimmed.contains('\0') {
            return Err(invalid("prompt contains NUL bytes; text directives only"));
        }

        // The seq assignment and the queue send share one write-lock critical
        // section, so concurrent senders (web UI + agent tool) cannot interleave
        // seq N+1 into the FIFO ahead of seq N (MR !1508 review CT-10). The
        // event-log writes happen AFTER the lock is dropped (MR !1525 DI-5):
        // holding the global handle lock across DB writes would stall
        // cancel/reserve/dispatch for every job on a slow pool. Correlate
        // control_prompt rows by seq rather than insertion order — a fast
        // read loop can record "delivered seq=N" before this sender persists
        // "enqueued seq=N".
        let digest = sha2::Sha256::digest(trimmed.as_bytes());
        let mut handles = self.active_handles.write().await;
        let handle = handles
            .get_mut(&job_id)
            .ok_or_else(|| not_active("no active external task with this job id"))?;

        if handle.owner_user_id != user_id {
            return Err(not_active("no active external task with this job id"));
        }

        match handle.capability() {
            ControlCapability::Supported => {}
            ControlCapability::Unknown => {
                return Err(not_active(
                    "task is still connecting; the worker capability handshake has not completed",
                ));
            }
            ControlCapability::Unsupported => {
                return Err(OrchestratorError::ExternalWorkerControlUnsupported {
                    job_id,
                    worker_name: handle.worker_name.clone(),
                });
            }
        }

        let queue_full = |reason: &str| OrchestratorError::ExternalWorkerControlQueueFull {
            job_id,
            reason: reason.to_string(),
        };
        // A closed channel also reports zero capacity; check closed first so
        // a finished task is not misreported as "queue full" (429).
        if handle.prompt_tx.is_closed() {
            return Err(not_active("task already finished; control queue closed"));
        }
        // DW-4: once a wrap-up (done=true) prompt is accepted the channel is
        // closed to further input. Without this gate a post-done prompt was
        // queued and acked as accepted even though the worker refuses every
        // post-done frame with accepted=false (its queue closed at accept
        // time), which the audit trail then misreported as accepted.
        let done_at = handle.done_seq.load(Ordering::Relaxed);
        if done_at != 0 {
            return Err(not_active(&format!(
                "wrap-up already requested (done seq={done_at}); the control channel is closed to further prompts"
            )));
        }
        if handle.next_seq.load(Ordering::Relaxed) >= MAX_CONTROL_PROMPTS_PER_JOB {
            return Err(queue_full("per-job control prompt limit reached"));
        }
        if handle.prompt_tx.capacity() == 0 {
            return Err(queue_full("control queue is full; the worker is behind"));
        }

        let seq = handle.next_seq.fetch_add(1, Ordering::Relaxed) + 1;
        if done {
            handle.done_seq.store(seq, Ordering::Relaxed);
        }
        let prompt = ControlPrompt {
            seq,
            prompt: trimmed.to_string(),
            done,
        };
        let send_outcome = handle.prompt_tx.try_send(prompt);
        drop(handles);

        if let Err(error) = send_outcome {
            let reason = match error {
                mpsc::error::TrySendError::Full(_) => {
                    queue_full("control queue filled between check and send")
                }
                mpsc::error::TrySendError::Closed(_) => {
                    not_active("task already finished; control queue closed")
                }
            };
            persist_event(
                self.store.as_ref(),
                job_id,
                "control_prompt",
                &format!("enqueue_failed seq={seq}: {reason}"),
            )
            .await;
            return Err(reason);
        }

        let event_id = persist_event(
            self.store.as_ref(),
            job_id,
            "control_prompt",
            &format!(
                "enqueued seq={seq} done={done} len={} sha256={digest:x}",
                trimmed.len()
            ),
        )
        .await;

        emit_event(
            self.job_event_tx.as_ref(),
            job_id,
            user_id,
            SseEvent::JobStatus {
                event_id: Some(event_id),
                job_id: job_id.to_string(),
                message: format!("Control prompt seq={seq} queued for external worker"),
            },
        );

        Ok(seq)
    }

    /// Execute a task on a named external worker.
    ///
    /// Connects via WebSocket, sends the task, streams progress as job events,
    /// and returns the final result. If `wait` is true, blocks until completion.
    /// If false, spawns a background task and returns immediately.
    pub async fn execute_task(
        &self,
        job_id: Uuid,
        worker_name: &str,
        task: &str,
        timeout_ms: Option<u64>,
        wait: bool,
        context: TaskContext,
    ) -> Result<Option<ExternalTaskResult>, OrchestratorError> {
        self.pool.evict_stale().await;

        let config = self.workers.get(worker_name).ok_or_else(|| {
            OrchestratorError::ExternalWorkerNotFound {
                worker_name: worker_name.to_string(),
            }
        })?;

        let timeout = timeout_ms.unwrap_or(config.timeout_ms);

        // WI#702: external lanes get granted values inline in the task
        // environment. Build the redactor once per dispatch and share it
        // across the read loop and the terminal bookkeeping paths.
        let granted_redactor = granted_value_redactor(&context.environment);

        // Use load balancer to select an endpoint and acquire an active-connection
        // lease. The lease is held for the task's lifetime (moved into the spawned
        // task on the fire-and-forget path) so LeastConnections reflects real load.
        // With no LB configured (single legacy endpoint) there is nothing to
        // balance and no active count to track.
        let lease = self.load_balancers.get(worker_name).map(|lb| lb.acquire());
        let url = lease
            .as_ref()
            .map(|l| l.url.clone())
            .unwrap_or_else(|| config.url.clone());
        let auth_token = lease
            .as_ref()
            .map(|l| l.auth_token.clone())
            .unwrap_or_else(|| config.auth_token.clone());
        let pool_key = format!("{worker_name}:{url}");
        let worker_name_owned = worker_name.to_string();
        let task_owned = task.to_string();
        let event_tx = self.job_event_tx.clone();
        let context_manager = self.context_manager.clone();
        let store = self.store.clone();
        let tool_binding = ToolProxyBinding {
            proxy: self.tool_proxy.clone(),
            // MR !1506 CQ-10: a cron tick job is standing, unattended tool
            // authority — it draws from the mission's own `cron.tool_allowlist`
            // (default empty), never the interactive worker-level list.
            allowlist: if context.cron_tick.is_some() {
                Arc::from(
                    config
                        .cron
                        .as_ref()
                        .map(|cron| cron.tool_allowlist.as_slice())
                        .unwrap_or(&[]),
                )
            } else {
                Arc::from(config.tool_allowlist.as_slice())
            },
        };
        let active_handles = Arc::clone(&self.active_handles);
        let pool = Arc::clone(&self.pool);

        let (cancel_rx, prompt_rx, control_capability) = {
            let mut handles = active_handles.write().await;
            if let Some(handle) = handles.get_mut(&job_id) {
                if handle.started {
                    return Err(OrchestratorError::ExternalWorkerTaskAlreadyActive {
                        worker_name: worker_name_owned,
                        job_id,
                    });
                }
                handle.started = true;
                // Take the control-queue receiver for the read loop. A handle
                // that lost its receiver without being started is a bug; fail
                // the dispatch instead of panicking or rebuilding the channel
                // (which would orphan prompts queued on the old one).
                let prompt_rx = handle.prompt_rx.take().ok_or_else(|| {
                    OrchestratorError::ExternalWorkerProtocolError {
                        worker_name: worker_name_owned.clone(),
                        reason: "control queue receiver already consumed".to_string(),
                    }
                })?;
                (
                    handle.cancel_tx.subscribe(),
                    prompt_rx,
                    Arc::clone(&handle.control_capability),
                )
            } else {
                let mut handle = ExternalJobHandle::new(
                    job_id,
                    worker_name_owned.clone(),
                    context.user_id.clone(),
                );
                handle.started = true;
                let cancel_rx = handle.cancel_tx.subscribe();
                let prompt_rx = handle.prompt_rx.take().ok_or_else(|| {
                    OrchestratorError::ExternalWorkerProtocolError {
                        worker_name: worker_name_owned.clone(),
                        reason: "control queue receiver missing on fresh handle".to_string(),
                    }
                })?;
                let control_capability = Arc::clone(&handle.control_capability);
                handles.insert(job_id, handle);
                (cancel_rx, prompt_rx, control_capability)
            }
        };

        let pre_cancel_reason = *cancel_rx.borrow();
        if let Some(reason) = pre_cancel_reason {
            let result = ExternalTaskResult {
                status: ExternalTaskStatus::Cancelled,
                output: String::new(),
                error: Some(format!(
                    "{} before external worker dispatch",
                    reason.message()
                )),
                duration_ms: 0,
            };
            record_external_task_cancelled(
                job_id,
                &context.user_id,
                event_tx.as_ref(),
                context_manager.as_ref(),
                store.as_ref(),
                result.error.as_deref().unwrap_or(reason.message()),
                granted_redactor.as_ref(),
            )
            .await;
            active_handles.write().await.remove(&job_id);
            return Ok(wait.then_some(result));
        }

        if wait {
            let lb = self.load_balancers.get(worker_name);
            let max_attempts = if lb.is_some_and(|l| l.endpoint_count() > 1) {
                lb.unwrap().endpoint_count()
            } else {
                1
            };

            let mut failed_urls: Vec<String> = Vec::new();
            let mut prompt_rx = prompt_rx;

            for attempt in 0..max_attempts {
                let attempt_lease = lb.map(|lb| {
                    if failed_urls.is_empty() {
                        lb.acquire()
                    } else {
                        lb.acquire_excluding(&failed_urls)
                    }
                });
                let attempt_url = attempt_lease
                    .as_ref()
                    .map(|l| l.url.clone())
                    .unwrap_or_else(|| config.url.clone());
                let attempt_auth_token = attempt_lease
                    .as_ref()
                    .map(|l| l.auth_token.clone())
                    .unwrap_or_else(|| config.auth_token.clone());
                let attempt_pool_key = format!("{worker_name_owned}:{attempt_url}");

                let result = run_external_task(
                    job_id,
                    &attempt_url,
                    attempt_auth_token.as_ref().map(|s| s.expose_secret()),
                    &task_owned,
                    timeout,
                    &worker_name_owned,
                    event_tx.as_ref(),
                    context_manager.as_ref(),
                    store.as_ref(),
                    cancel_rx.clone(),
                    context.clone(),
                    granted_redactor.as_ref(),
                    tool_binding.clone(),
                    &pool,
                    &attempt_pool_key,
                    &mut prompt_rx,
                    &control_capability,
                )
                .await;

                let is_connection_failure = matches!(
                    &result,
                    Err(OrchestratorError::ExternalWorkerConnectionFailed { .. })
                );

                if is_connection_failure && attempt + 1 < max_attempts {
                    failed_urls.push(attempt_url.clone());
                    if let Err(ref e) = result {
                        tracing::warn!(
                            "External worker '{}' endpoint {} unreachable ({e}), retrying {}/{}",
                            worker_name_owned,
                            attempt_url,
                            attempt + 2,
                            max_attempts
                        );
                    }
                    continue;
                }

                if let Err(error) = &result {
                    record_external_task_error(
                        job_id,
                        &worker_name_owned,
                        error,
                        event_tx.as_ref(),
                        context_manager.as_ref(),
                        store.as_ref(),
                        granted_redactor.as_ref(),
                    )
                    .await;
                }

                close_control_queue(job_id, &mut prompt_rx, store.as_ref()).await;
                active_handles.write().await.remove(&job_id);
                return result
                    .map(Some)
                    .map_err(|error| scrub_external_task_error(error, granted_redactor.as_ref()));
            }

            active_handles.write().await.remove(&job_id);
            unreachable!("loop always returns when max_attempts > 0");
        } else {
            tokio::spawn(async move {
                // Hold the endpoint lease for the task's lifetime so the active
                // count (LeastConnections accounting) stays accurate until the
                // task finishes; it decrements when _lease drops at block end.
                let _lease = lease;
                let mut prompt_rx = prompt_rx;
                let result = run_external_task(
                    job_id,
                    &url,
                    auth_token.as_ref().map(|s| s.expose_secret()),
                    &task_owned,
                    timeout,
                    &worker_name_owned,
                    event_tx.as_ref(),
                    context_manager.as_ref(),
                    store.as_ref(),
                    cancel_rx,
                    context,
                    granted_redactor.as_ref(),
                    tool_binding,
                    &pool,
                    &pool_key,
                    &mut prompt_rx,
                    &control_capability,
                )
                .await;

                close_control_queue(job_id, &mut prompt_rx, store.as_ref()).await;
                active_handles.write().await.remove(&job_id);

                if let Err(error) = &result {
                    record_external_task_error(
                        job_id,
                        &worker_name_owned,
                        error,
                        event_tx.as_ref(),
                        context_manager.as_ref(),
                        store.as_ref(),
                        granted_redactor.as_ref(),
                    )
                    .await;
                }

                if let Ok(r) = &result {
                    tracing::info!(
                        "External worker '{}' job {} completed: status={}",
                        worker_name_owned,
                        job_id,
                        r.status
                    );
                }
            });

            Ok(None)
        }
    }

    /// Cancel an active external worker task.
    pub async fn cancel_task(&self, job_id: Uuid) -> bool {
        self.cancel_task_with_reason(job_id, CancelReason::User)
            .await
    }

    /// Test hook: the cancel reason signalled on an active handle, if any.
    #[cfg(test)]
    pub(crate) async fn cancel_reason_for_test(&self, job_id: Uuid) -> Option<CancelReason> {
        let handles = self.active_handles.read().await;
        handles
            .get(&job_id)
            .and_then(|handle| *handle.cancel_tx.borrow())
    }

    /// Cancel with an explicit reason (WI#325): the persisted record and
    /// `job_events` distinguish supervisor cancels from owner cancels.
    pub async fn cancel_task_with_reason(&self, job_id: Uuid, reason: CancelReason) -> bool {
        if let Some(handle) = self.active_handles.read().await.get(&job_id) {
            handle.cancel_with(reason);
            return true;
        }
        false
    }

    /// Spawn a background task that periodically evicts stale idle connections.
    /// Cancelled when the shutdown receiver fires.
    pub fn spawn_eviction_task(&self, mut shutdown_rx: broadcast::Receiver<()>) {
        let pool = Arc::clone(&self.pool);
        tokio::spawn(async move {
            let mut interval = tokio::time::interval(Duration::from_secs(60));
            interval.tick().await; // skip immediate first tick
            loop {
                tokio::select! {
                    _ = interval.tick() => {
                        pool.evict_stale().await;
                    }
                    _ = shutdown_rx.recv() => {
                        tracing::debug!("pool eviction task shutting down");
                        break;
                    }
                }
            }
        });
    }

    /// WI#464: snapshot the configured workers as `(name, endpoints)` pairs
    /// for a detached probe pass (the spawned tasks cannot borrow `self`).
    fn probe_configs(&self) -> Vec<(String, Vec<WorkerEndpoint>)> {
        self.workers
            .iter()
            .map(|(name, config)| (name.clone(), config.endpoints()))
            .collect()
    }

    /// WI#464: probe every configured external worker concurrently and log
    /// the result.  Never fails boot, never disables a worker, never changes
    /// dispatch — observability only.
    ///
    /// Each endpoint gets its own [`WORKER_LIVENESS_PROBE_TIMEOUT`] deadline
    /// and a real WebSocket handshake (bearer + subprotocol + `ready`), so a
    /// worker that rejects non-WS clients reads as unreachable.  The auth
    /// token is never logged.  Results are written to the shared probe-state
    /// map so the in-process status surface can read them without a fresh
    /// dial.
    ///
    /// [`ProbeMode::Startup`] reports an unreachable worker at `warn!` (the
    /// containers may still be starting); [`ProbeMode::Steady`] reports it at
    /// `error!`.  One line is emitted per unreachable endpoint, so a worker
    /// with one dead and one live endpoint is visible rather than silent.
    pub async fn probe_all_workers(&self, mode: ProbeMode) {
        let configs = self.probe_configs();
        if configs.is_empty() {
            return;
        }
        run_probe_pass(&configs, &self.probe_state, mode).await;
    }

    /// WI#464 (MR !2118 review TM-1): the boot-time sequence.  Spawned as a
    /// background task so it can never delay boot: wait out
    /// [`WORKER_LIVENESS_BOOT_GRACE`] (mt-admin starts worker containers after
    /// the daemon), take a startup pass that reports a dead socket as `warn!`,
    /// then confirm no earlier than [`WORKER_LIVENESS_STARTUP_BUDGET`] after
    /// boot (WI#994: a lane is allowed its full 120s start window) and promote
    /// a still-dead worker to `error!`.  Cancelled by the shutdown broadcast.
    pub fn spawn_boot_liveness_probe(&self, mut shutdown_rx: broadcast::Receiver<()>) {
        let configs = self.probe_configs();
        if configs.is_empty() {
            return;
        }
        // WI#882: name the endpoints this probe will dial, at boot, so a log
        // that reports a worker unreachable also shows the address the daemon
        // resolved — the Kageho report could not tell which port the daemon
        // believed it should reach. Host:port only, never a token or path.
        for (worker, endpoints) in &configs {
            let displays: Vec<String> = endpoints
                .iter()
                .map(|endpoint| probe_endpoint_display(&endpoint.url))
                .collect();
            tracing::info!(
                "External worker liveness probe scheduled for '{}' at {} (first pass in {}s)",
                worker,
                if displays.is_empty() {
                    "no endpoint".to_string()
                } else {
                    displays.join(", ")
                },
                WORKER_LIVENESS_BOOT_GRACE.as_secs()
            );
        }
        let probe_state = Arc::clone(&self.probe_state);

        tokio::spawn(async move {
            if !sleep_unless_shutdown(WORKER_LIVENESS_BOOT_GRACE, &mut shutdown_rx).await {
                return;
            }
            run_probe_pass(&configs, &probe_state, ProbeMode::Startup).await;
            if !sleep_unless_shutdown(boot_confirm_delay(), &mut shutdown_rx).await {
                return;
            }
            run_probe_pass(&configs, &probe_state, ProbeMode::Steady).await;
            tracing::debug!("boot liveness probe finished");
        });
    }

    /// WI#464 (ask #2): spawn a background task that re-probes on an
    /// interval, logging only on a state change (reachable→unreachable and
    /// back).  Cancelled when the shutdown receiver fires.  The interval is
    /// 5 minutes by default.
    pub fn spawn_periodic_reprobe(
        self: &Arc<Self>,
        mut shutdown_rx: broadcast::Receiver<()>,
        interval: Duration,
    ) {
        let this = Arc::clone(self);

        tokio::spawn(async move {
            let mut timer = tokio::time::interval(interval);
            timer.tick().await; // skip immediate first tick
            loop {
                tokio::select! {
                    _ = timer.tick() => {
                        this.periodic_reprobe().await;
                    }
                    _ = shutdown_rx.recv() => {
                        tracing::debug!("worker re-probe task shutting down");
                        break;
                    }
                }
            }
        });
    }

    /// WI#464 (ask #2): one periodic re-probe pass.  Uses the same
    /// state-change logging as the boot passes, so a poisoned lock is
    /// recovered here too rather than silently disabling re-probe recording.
    ///
    /// WI#1288: a worker that is still unreachable pass after pass produced no
    /// line at all, so a log could not distinguish "the re-probe never ran"
    /// from "the re-probe ran and the lane is still refusing" — the sunburst
    /// report read as silence after the boot ERROR.  Each pass now emits one
    /// summary line naming the workers still unreachable, so continued refusal
    /// is visible without waiting for a transition that never comes.
    async fn periodic_reprobe(&self) {
        let configs = self.probe_configs();
        let mut still_unreachable: Vec<String> = Vec::new();
        for (worker_name, endpoints) in &configs {
            let outcome = probe_worker_config(worker_name, endpoints).await;
            if !outcome.state.reachable {
                still_unreachable.push(worker_name.clone());
            }
            self.record_probe_state(outcome.state);
        }
        if still_unreachable.is_empty() {
            tracing::debug!(
                "periodic external worker re-probe: all {} worker(s) reachable",
                configs.len()
            );
        } else {
            tracing::warn!(
                "periodic external worker re-probe: still unreachable: {}",
                still_unreachable.join(", ")
            );
        }
    }

    /// WI#464: return a snapshot of the last-known liveness state from the
    /// boot and periodic probes.  In-process surfaces (the daemon's own status
    /// reporting) read this; `lunarwing doctor` cannot, because it runs in a
    /// separate process, so it dials live via [`probe_configured_workers`].
    /// Safe to call from any thread; the read lock is held only for the clone.
    pub fn worker_probe_states(&self) -> Vec<WorkerProbeState> {
        let mut states: Vec<WorkerProbeState> = match self.probe_state.read() {
            Ok(guard) => guard.values().cloned().collect(),
            Err(poisoned) => poisoned.into_inner().values().cloned().collect(),
        };
        states.sort_by(|a, b| a.worker.cmp(&b.worker));
        states
    }

    /// Record a single worker's probe result into the shared state map and
    /// log a state-change line.  Delegates to [`record_probe_state_raw`] so
    /// the detached boot/periodic passes and this method share one
    /// poison-recovering writer.
    fn record_probe_state(&self, state: WorkerProbeState) {
        record_probe_state_raw(&self.probe_state, state);
    }

    /// Gracefully drain the pool (send WS Close frames, bounded per-connection).
    ///
    /// WI#149: in-flight tasks get a bounded cancel handoff first. Every active
    /// handle is signalled, then we wait (bounded) for the task runners to
    /// finish — each runner now returns only after the worker's terminal frame,
    /// socket close, or the ack deadline — before idle pool connections are
    /// closed. Without this, daemon shutdown could tear sockets down while a
    /// mid-task cancel was still racing the worker's ack.
    pub async fn drain_pool(&self) {
        self.cancel_active_tasks_for_shutdown().await;
        self.pool.drain().await;
    }

    /// Signal cancel on every active handle and wait bounded for the task
    /// runners to complete their cancel handoff. Runners remove their handle
    /// after `run_external_task` returns, so an empty map means every in-flight
    /// task finished its handoff (ack observed, socket closed, or deadline).
    async fn cancel_active_tasks_for_shutdown(&self) {
        {
            let handles = self.active_handles.read().await;
            if handles.is_empty() {
                return;
            }
            tracing::info!(
                count = handles.len(),
                "Shutdown: signalling cancel to in-flight external worker tasks"
            );
            for handle in handles.values() {
                handle.cancel_with(CancelReason::Shutdown);
            }
        }

        // One full handoff window (bounded cancel send + ack wait) plus slack
        // for runner bookkeeping.
        let handoff = CANCEL_SEND_TIMEOUT + CANCEL_ACK_TIMEOUT + Duration::from_secs(1);
        let drained = tokio::time::timeout(handoff, async {
            while !self.active_handles.read().await.is_empty() {
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        })
        .await
        .is_ok();

        if drained {
            tracing::debug!("Shutdown: external worker cancel handoff complete");
        } else {
            tracing::warn!(
                remaining = self.active_handles.read().await.len(),
                "Shutdown: external worker cancel handoff window expired with task(s) still in flight; proceeding"
            );
        }
    }
}

/// Status of an external worker task.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "lowercase")]
pub enum ExternalTaskStatus {
    Success,
    Failed,
    Cancelled,
    #[serde(rename = "timed_out")]
    TimedOut,
}

impl ExternalTaskStatus {
    /// Map a worker-reported `task_result` status onto the daemon's outcome
    /// vocabulary.
    ///
    /// The wire values are `"success"`, `"error"`, `"cancelled"` and
    /// `"timed_out"`: every worker lane sends `"error"` for an honest failure,
    /// and each lane's `agent_comm_protocol.json` lists those four. `"error"`
    /// is also the failure term the daemon's own `tool_result` replies use
    /// (see `tool_result_envelope`).
    ///
    /// `"failed"` is accepted as well. It is the word the daemon stores and
    /// reports a failed result under — `Display for ExternalTaskStatus` writes
    /// `"failed"` and serde serialises the enum in lower case — so it is the
    /// daemon's own outcome vocabulary, not an older worker's word. Both
    /// values map to `Failed`.
    ///
    /// Any other value is logged and treated as `Failed` (WI#543).
    fn from_worker_status(status: &str, job_id: Uuid, worker_name: &str) -> Self {
        match status {
            "success" => Self::Success,
            // WI#751: `"error"` is a first-class failure term in the daemon's
            // own tool-result protocol and what worker lanes report for
            // honest failures; `"failed"` is the word the daemon itself
            // stores and reports. Both are recognized.
            "failed" | "error" => Self::Failed,
            "cancelled" => Self::Cancelled,
            "timed_out" => Self::TimedOut,
            _ => {
                tracing::warn!(
                    %job_id,
                    worker = worker_name,
                    raw_status = %log_safe(status, 128),
                    "Unrecognized external worker task status; treating result as failed"
                );
                Self::Failed
            }
        }
    }
}

impl std::fmt::Display for ExternalTaskStatus {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Success => write!(f, "success"),
            Self::Failed => write!(f, "failed"),
            Self::Cancelled => write!(f, "cancelled"),
            Self::TimedOut => write!(f, "timed_out"),
        }
    }
}

/// Result of an external worker task.
#[derive(Debug, Clone)]
pub struct ExternalTaskResult {
    pub status: ExternalTaskStatus,
    pub output: String,
    pub error: Option<String>,
    pub duration_ms: u64,
}

// ── Load balancer ──────────────────────────────────────────────────

use crate::config::WorkerEndpoint;

pub struct LoadBalancer {
    inner: Arc<LbInner>,
    strategy: LoadBalanceStrategy,
    current_index: AtomicUsize,
}

struct LbInner {
    endpoints: Vec<WorkerEndpoint>,
    // In-flight task count per endpoint, parallel to `endpoints`. Bumped by
    // `acquire()` and decremented when the returned `EndpointLease` drops, so
    // LeastConnections can prefer the least-loaded endpoint.
    active: Vec<AtomicUsize>,
}

/// A selected endpoint plus its active-connection accounting. Derefs to the
/// chosen [`WorkerEndpoint`]; dropping the lease decrements that endpoint's
/// in-flight count, so callers must hold it for the task's lifetime.
pub struct EndpointLease {
    index: usize,
    inner: Arc<LbInner>,
}

impl std::ops::Deref for EndpointLease {
    type Target = WorkerEndpoint;
    fn deref(&self) -> &WorkerEndpoint {
        &self.inner.endpoints[self.index]
    }
}

impl Drop for EndpointLease {
    fn drop(&mut self) {
        self.inner.active[self.index].fetch_sub(1, Ordering::Relaxed);
    }
}

impl LoadBalancer {
    pub fn new(endpoints: Vec<WorkerEndpoint>, strategy: LoadBalanceStrategy) -> Self {
        assert!(
            !endpoints.is_empty(),
            "LoadBalancer requires at least one endpoint"
        );
        let active = (0..endpoints.len())
            .map(|_| AtomicUsize::new(0))
            .collect::<Vec<_>>();
        Self {
            inner: Arc::new(LbInner { endpoints, active }),
            strategy,
            current_index: AtomicUsize::new(0),
        }
    }

    /// Select the next endpoint and acquire an active-connection lease.
    ///
    /// - `RoundRobin`: cycles endpoints lock-free.
    /// - `LeastConnections`: picks the endpoint with the fewest in-flight tasks
    ///   (ties resolve to the lowest index).
    ///
    /// The returned lease must be held for the task's lifetime so the count
    /// reflects actual load; it decrements on drop. For failover retries that
    /// should skip a just-failed endpoint, use [`acquire_excluding`](Self::acquire_excluding).
    pub fn acquire(&self) -> EndpointLease {
        let len = self.inner.endpoints.len();
        let idx = match self.strategy {
            LoadBalanceStrategy::RoundRobin => {
                self.current_index.fetch_add(1, Ordering::Relaxed) % len
            }
            LoadBalanceStrategy::LeastConnections => {
                let mut best = 0usize;
                let mut best_count = usize::MAX;
                for (i, a) in self.inner.active.iter().enumerate() {
                    let c = a.load(Ordering::Relaxed);
                    if c < best_count {
                        best_count = c;
                        best = i;
                    }
                }
                best
            }
        };
        self.inner.active[idx].fetch_add(1, Ordering::Relaxed);
        EndpointLease {
            index: idx,
            inner: Arc::clone(&self.inner),
        }
    }

    /// Select an endpoint, skipping any whose URL is in `excluded_urls`. Used by
    /// the failover retry loop to avoid re-trying an endpoint that just failed
    /// (M9 circuit-breaker). If all endpoints are excluded, falls back to the
    /// normal selection so we never deadlock.
    pub fn acquire_excluding(&self, excluded_urls: &[String]) -> EndpointLease {
        let len = self.inner.endpoints.len();
        let idx = match self.strategy {
            LoadBalanceStrategy::RoundRobin => {
                self.current_index.fetch_add(1, Ordering::Relaxed) % len
            }
            LoadBalanceStrategy::LeastConnections => {
                let mut best = 0usize;
                let mut best_count = usize::MAX;
                let mut found = false;
                for (i, a) in self.inner.active.iter().enumerate() {
                    if excluded_urls
                        .iter()
                        .any(|u| u == &self.inner.endpoints[i].url)
                    {
                        continue;
                    }
                    let c = a.load(Ordering::Relaxed);
                    if c < best_count {
                        best_count = c;
                        best = i;
                        found = true;
                    }
                }
                if found {
                    best
                } else {
                    self.current_index.fetch_add(1, Ordering::Relaxed) % len
                }
            }
        };
        self.inner.active[idx].fetch_add(1, Ordering::Relaxed);
        EndpointLease {
            index: idx,
            inner: Arc::clone(&self.inner),
        }
    }

    /// In-flight task count for the endpoint currently at `index` (debug/observe).
    pub fn active_for(&self, index: usize) -> usize {
        self.inner
            .active
            .get(index)
            .map(|a| a.load(Ordering::Relaxed))
            .unwrap_or(0)
    }

    pub fn endpoint_count(&self) -> usize {
        self.inner.endpoints.len()
    }

    pub fn strategy(&self) -> LoadBalanceStrategy {
        self.strategy.clone()
    }
}

// ── Connection pool ────────────────────────────────────────────────

use std::time::Instant;
use tokio::net::TcpStream;
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream};

type WsStream = WebSocketStream<MaybeTlsStream<TcpStream>>;
type WsWrite = futures::stream::SplitSink<WsStream, tokio_tungstenite::tungstenite::Message>;
type WsRead = futures::stream::SplitStream<WsStream>;

const CANCEL_SEND_TIMEOUT: Duration = Duration::from_secs(2);

/// Bound both inbound messages and individual frames before JSON parsing.
/// 16 MiB matches Kimi's configurable WS_MAX_PAYLOAD_BYTES ceiling and leaves
/// room for large progress/results from other workers (MR !1540 DX-1/DX-3).
/// The independent 256 KiB tool_call limit still applies before dispatch.
/// Exceeding either transport bound fails the job without silent truncation.
const MAX_WS_MESSAGE_BYTES: usize = 16 * 1024 * 1024;

/// Bound on a single `task_prompt` control-channel write (WI#328). Same
/// rationale as `CANCEL_SEND_TIMEOUT`: a wedged socket must not stall the
/// task read loop.
const CONTROL_SEND_TIMEOUT: Duration = Duration::from_secs(2);

/// How long the daemon waits for a worker's terminal frame (`task_result` for
/// the cancelled job) or socket close after sending a `cancel` envelope before
/// tearing the connection down (WI#149). Workers that received the WI#101
/// read-loop fix ack promptly; pre-fix workers just hit this deadline.
const CANCEL_ACK_TIMEOUT: Duration = Duration::from_secs(3);

/// Scheduling margin subtracted when capping the user-cancel ack wait to the
/// remaining task budget, so the inner deadline reliably fires before the
/// outer task timeout drops the future (a cancel racing the last seconds of
/// the task window must still resolve as `Cancelled`, not `TimedOut`).
const CANCEL_ACK_TASK_MARGIN: Duration = Duration::from_millis(50);

pub struct PooledConnection {
    pub stream: WsStream,
    pub worker_id: String,
    /// Capabilities advertised in the `ready` handshake that established this
    /// connection (WI#328). Carried through pooling so a reused connection
    /// doesn't have to re-handshake to know whether `task_prompt` is safe.
    capabilities: Vec<String>,
    last_used: Instant,
}

pub struct WorkerConnectionPool {
    connections: Mutex<HashMap<String, Vec<PooledConnection>>>,
    max_idle_per_endpoint: usize,
    idle_timeout: Duration,
}

const POOLED_CONNECTION_PROBE_TIMEOUT: Duration = Duration::from_secs(2);

/// WI#464: boot/periodic probe uses a short deadline distinct from the
/// worker's dispatch `timeout_ms` (which defaults to one hour).  A dead
/// socket fails fast; a slow worker is given this much and then reported
/// unreachable without ever delaying boot.
const WORKER_LIVENESS_PROBE_TIMEOUT: Duration = Duration::from_secs(5);

/// WI#464 (MR !2118 review TM-1): mt-admin starts `lunarwing-<tenant>.service`
/// first and only then walks the worker containers, and the worker quadlets
/// carry no `After=lunarwing-<tenant>.service`.  Probing at t=0 would
/// therefore log a routine ERROR on every cold `start-tenant`, `restart-tenant`
/// that recreates workers, and host reboot.  The first pass waits out that
/// race; a worker still dead afterwards is a real finding.
const WORKER_LIVENESS_BOOT_GRACE: Duration = Duration::from_secs(30);

/// A worker that is unreachable at the end of the grace period gets one
/// confirmation dial at least this much later before the observation is
/// promoted from `warn!` ("not yet reachable") to `error!`.  Counted from the
/// second dial, so the acceptance "an ERROR line within the probe timeout"
/// still holds.
const WORKER_LIVENESS_CONFIRM_DELAY: Duration = Duration::from_secs(30);

/// WI#994: how long a worker lane may legitimately spend before its published
/// port answers.  The worker bridge Quadlets carry `TimeoutStartSec=120`, and
/// the split launchers wait up to 120s for the task runner socket before the
/// bridge is even exec'd, so the service manager still considers the lane
/// "starting" for two minutes.  The boot confirmation pass must not promote a
/// lane to `error!` inside that budget: derpy's pebble reports were exactly
/// the WARN→ERROR pair at +30s/+60s, which cannot distinguish a lane that
/// binds late from one that never binds.
const WORKER_LIVENESS_STARTUP_BUDGET: Duration = Duration::from_secs(120);

/// WI#994: delay between the startup pass and the confirming pass, measured so
/// the confirmation lands no earlier than [`WORKER_LIVENESS_STARTUP_BUDGET`]
/// after boot (the startup pass runs at [`WORKER_LIVENESS_BOOT_GRACE`]).  The
/// plain confirmation delay is the floor, so a budget smaller than the grace
/// still keeps the original two-dial spacing.
fn boot_confirm_delay() -> Duration {
    WORKER_LIVENESS_STARTUP_BUDGET
        .saturating_sub(WORKER_LIVENESS_BOOT_GRACE)
        .max(WORKER_LIVENESS_CONFIRM_DELAY)
}

/// WI#464: how an unreachable result should be reported.  The startup pass
/// runs while the workers may still be starting (see
/// [`WORKER_LIVENESS_BOOT_GRACE`]), so it must not claim a fault; the
/// confirmation and periodic passes are authoritative.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProbeMode {
    /// First pass after boot: unreachable is `warn!` "not yet reachable".
    Startup,
    /// Confirmation pass or later probe: unreachable is `error!`.
    Steady,
}

impl WorkerConnectionPool {
    pub fn new(max_idle_per_endpoint: usize, idle_timeout: Duration) -> Self {
        Self {
            connections: Mutex::new(HashMap::new()),
            max_idle_per_endpoint,
            idle_timeout,
        }
    }

    pub async fn try_acquire(&self, key: &str) -> Option<PooledConnection> {
        let mut conns = self.connections.lock().await;
        let pool = conns.get_mut(key)?;
        pool.pop()
    }

    pub async fn release(&self, key: String, mut conn: PooledConnection) {
        conn.last_used = Instant::now();
        let mut conns = self.connections.lock().await;
        let pool = conns.entry(key).or_default();
        if pool.len() < self.max_idle_per_endpoint {
            pool.push(conn);
        }
    }

    pub async fn evict_stale(&self) {
        let mut conns = self.connections.lock().await;
        let cutoff = self.idle_timeout;
        conns.retain(|_, pool| {
            pool.retain(|c| c.last_used.elapsed() < cutoff);
            !pool.is_empty()
        });
    }

    pub async fn drain(&self) {
        let mut conns = self.connections.lock().await;
        for pool in conns.values_mut() {
            for conn in pool.drain(..) {
                let _ = tokio::time::timeout(Duration::from_secs(2), async {
                    let (mut sink, _read) = conn.stream.split();
                    let _ = sink
                        .send(tokio_tungstenite::tungstenite::Message::Close(None))
                        .await;
                })
                .await;
            }
        }
        conns.clear();
    }

    pub async fn pool_size(&self) -> usize {
        let conns = self.connections.lock().await;
        conns.values().map(|v| v.len()).sum()
    }
}

// ── WebSocket task runner ───────────────────────────────────────────

async fn probe_pooled_connection(
    mut conn: PooledConnection,
    worker_name: &str,
) -> Option<PooledConnection> {
    use tokio_tungstenite::tungstenite;

    let ping = Envelope::new("ping", serde_json::json!({}));
    let payload = match serde_json::to_string(&ping) {
        Ok(payload) => payload,
        Err(error) => {
            tracing::warn!("Failed to serialize pool probe for '{worker_name}': {error}");
            return None;
        }
    };

    if let Err(error) = conn
        .stream
        .send(tungstenite::Message::Text(payload.into()))
        .await
    {
        tracing::debug!("Discarding closed pooled connection for '{worker_name}': {error}");
        return None;
    }

    let healthy = tokio::time::timeout(POOLED_CONNECTION_PROBE_TIMEOUT, async {
        loop {
            let message = match conn.stream.next().await {
                Some(Ok(message)) => message,
                Some(Err(error)) => {
                    tracing::debug!(
                        "Discarding broken pooled connection for '{worker_name}': {error}"
                    );
                    return false;
                }
                None => return false,
            };

            if message.is_close() {
                return false;
            }
            if message.is_ping() || message.is_pong() {
                continue;
            }

            let Ok(text) = message.to_text() else {
                return false;
            };
            let Ok(envelope) = serde_json::from_str::<Envelope>(text) else {
                return false;
            };
            return envelope.msg_type == "pong";
        }
    })
    .await
    .unwrap_or(false);

    if healthy {
        Some(conn)
    } else {
        tracing::debug!("Pooled connection probe failed for '{worker_name}'; reconnecting");
        None
    }
}

async fn connect_and_handshake(
    url: &str,
    auth_token: Option<&str>,
    worker_name: &str,
) -> Result<(WsStream, String, Vec<String>), OrchestratorError> {
    use tokio_tungstenite::tungstenite;

    let uri = url.parse::<http::Uri>().map_err(|e| {
        OrchestratorError::ExternalWorkerConnectionFailed {
            worker_name: worker_name.to_string(),
            reason: format!("invalid URL: {e}"),
        }
    })?;

    let mut req_builder = http::Request::builder()
        .uri(&uri)
        .header("Sec-WebSocket-Protocol", SUBPROTOCOL);

    if let Some(token) = auth_token {
        req_builder = req_builder.header("Authorization", format!("Bearer {token}"));
    }

    let host = uri.host().unwrap_or("localhost");
    let port_suffix = uri.port_u16().map(|p| format!(":{p}")).unwrap_or_default();
    req_builder = req_builder
        .header("Host", format!("{host}{port_suffix}"))
        .header("Connection", "Upgrade")
        .header("Upgrade", "websocket")
        .header(
            "Sec-WebSocket-Key",
            tungstenite::handshake::client::generate_key(),
        )
        .header("Sec-WebSocket-Version", "13");

    let ws_request =
        req_builder
            .body(())
            .map_err(|e| OrchestratorError::ExternalWorkerConnectionFailed {
                worker_name: worker_name.to_string(),
                reason: format!("failed to build request: {e}"),
            })?;

    let connect_timeout = Duration::from_secs(15);
    let ws_config = tokio_tungstenite::tungstenite::protocol::WebSocketConfig::default()
        .max_message_size(Some(MAX_WS_MESSAGE_BYTES))
        .max_frame_size(Some(MAX_WS_MESSAGE_BYTES));
    let (ws_stream, _response) = tokio::time::timeout(
        connect_timeout,
        tokio_tungstenite::connect_async_with_config(ws_request, Some(ws_config), false),
    )
    .await
    .map_err(|_| OrchestratorError::ExternalWorkerConnectionFailed {
        worker_name: worker_name.to_string(),
        reason: "connection timed out (15s)".to_string(),
    })?
    .map_err(|e| OrchestratorError::ExternalWorkerConnectionFailed {
        worker_name: worker_name.to_string(),
        reason: describe_connect_failure(&e),
    })?;

    let (write_half, mut read) = ws_stream.split();

    let ready_timeout = Duration::from_secs(10);
    let ready_msg = tokio::time::timeout(ready_timeout, read.next())
        .await
        .map_err(|_| OrchestratorError::ExternalWorkerProtocolError {
            worker_name: worker_name.to_string(),
            reason: "no ready message within 10s".to_string(),
        })?
        .ok_or_else(|| OrchestratorError::ExternalWorkerProtocolError {
            worker_name: worker_name.to_string(),
            reason: "connection closed before ready".to_string(),
        })?
        .map_err(|e| OrchestratorError::ExternalWorkerProtocolError {
            worker_name: worker_name.to_string(),
            reason: format!("WebSocket error: {e}"),
        })?;

    let ready_text =
        ready_msg
            .to_text()
            .map_err(|e| OrchestratorError::ExternalWorkerProtocolError {
                worker_name: worker_name.to_string(),
                reason: format!("ready message not text: {e}"),
            })?;

    let ready_env: Envelope = serde_json::from_str(ready_text).map_err(|e| {
        OrchestratorError::ExternalWorkerProtocolError {
            worker_name: worker_name.to_string(),
            reason: format!("invalid ready envelope: {e}"),
        }
    })?;

    if ready_env.msg_type != "ready" {
        return Err(OrchestratorError::ExternalWorkerProtocolError {
            worker_name: worker_name.to_string(),
            reason: format!("expected 'ready', got '{}'", ready_env.msg_type),
        });
    }

    let ready: ReadyPayload = serde_json::from_value(ready_env.payload).map_err(|e| {
        OrchestratorError::ExternalWorkerProtocolError {
            worker_name: worker_name.to_string(),
            reason: format!("invalid ready payload: {e}"),
        }
    })?;

    let stream =
        write_half
            .reunite(read)
            .map_err(|_| OrchestratorError::ExternalWorkerProtocolError {
                worker_name: worker_name.to_string(),
                reason: "failed to reunite WebSocket stream halves".to_string(),
            })?;

    Ok((stream, ready.worker_id, ready.capabilities))
}

/// WI#464 (MR !2118 review TM-1): wait for a boot-probe phase boundary,
/// returning `false` if the daemon is shutting down instead.
async fn sleep_unless_shutdown(
    duration: Duration,
    shutdown_rx: &mut broadcast::Receiver<()>,
) -> bool {
    tokio::select! {
        _ = tokio::time::sleep(duration) => true,
        _ = shutdown_rx.recv() => {
            tracing::debug!("boot liveness probe cancelled before its next pass");
            false
        }
    }
}

/// WI#464 (MR !2118 review TM-1): one boot/periodic probe pass over a config
/// snapshot, using the shared state map directly so it can run from a
/// detached task.  Mirrors [`ExternalWorkerManager::probe_all_workers`].
async fn run_probe_pass(
    configs: &[(String, Vec<WorkerEndpoint>)],
    probe_state: &std::sync::RwLock<HashMap<String, WorkerProbeState>>,
    mode: ProbeMode,
) {
    let mut handles = Vec::with_capacity(configs.len());
    for (worker_name, endpoints) in configs {
        let worker_name = worker_name.clone();
        let endpoints = endpoints.clone();
        handles.push(tokio::spawn(async move {
            probe_worker_config(&worker_name, &endpoints).await
        }));
    }

    let mut reachable_count = 0usize;
    let mut unreachable_count = 0usize;
    for handle in handles {
        let outcome = handle
            .await
            .unwrap_or_else(|join_error| WorkerProbeOutcome {
                state: WorkerProbeState {
                    worker: "?".to_string(),
                    reachable: false,
                    reason: Some(format!("probe task panicked: {join_error}")),
                    endpoint_display: "unknown".to_string(),
                    last_probe: Utc::now(),
                },
                failures: Vec::new(),
            });
        if outcome.state.reachable {
            reachable_count += 1;
        } else {
            unreachable_count += 1;
        }
        log_probe_outcome(mode, &outcome);
        record_probe_state_raw(probe_state, outcome.state);
    }

    if unreachable_count == 0 {
        tracing::info!(
            "External worker liveness probe: all {} worker(s) reachable",
            reachable_count
        );
    } else {
        tracing::warn!(
            "External worker liveness probe: {} reachable, {} unreachable",
            reachable_count,
            unreachable_count
        );
    }
}

/// WI#464 (MR !2118 review TM-4): log one line per unreachable endpoint, at
/// the level the pass's [`ProbeMode`] warrants.  Naming each dead endpoint
/// means a worker with one dead and one live endpoint is visible, instead of
/// only reporting a worker that lost every endpoint.
fn log_probe_outcome(mode: ProbeMode, outcome: &WorkerProbeOutcome) {
    let worker = &outcome.state.worker;
    if outcome.failures.is_empty() {
        // Reachable with nothing to report, or an unreachable worker that has
        // no per-endpoint list (panicked task, or no endpoint configured).
        if !outcome.state.reachable {
            report_unreachable(
                mode,
                worker,
                &outcome.state.endpoint_display,
                outcome.state.reason.as_deref(),
            );
        }
        return;
    }

    let still_reachable = outcome.state.reachable;
    for (endpoint, reason) in &outcome.failures {
        if still_reachable {
            // Partially degraded: the worker is usable, so never ERROR.
            tracing::warn!(
                "External worker '{}' endpoint {} is unreachable (worker reachable via another endpoint): {}",
                worker,
                endpoint,
                reason
            );
        } else {
            report_unreachable(mode, worker, endpoint, Some(reason));
        }
    }
}

/// WI#464: report an unreachable endpoint as `warn!` during the startup
/// grace pass and `error!` once the state is authoritative.
fn report_unreachable(mode: ProbeMode, worker: &str, endpoint: &str, reason: Option<&str>) {
    let reason = reason.unwrap_or("unknown error");
    match mode {
        ProbeMode::Startup => tracing::warn!(
            "External worker '{}' not yet reachable at {} (still starting?): {}",
            worker,
            endpoint,
            reason
        ),
        ProbeMode::Steady => tracing::error!(
            "External worker '{}' unreachable at {}: {}",
            worker,
            endpoint,
            reason
        ),
    }
}

/// WI#464: record one worker's probe result in the shared map, logging a
/// state-change line.  A poisoned lock is recovered rather than panicked on —
/// this is an observability path, not a correctness one.
fn record_probe_state_raw(
    probe_state: &std::sync::RwLock<HashMap<String, WorkerProbeState>>,
    state: WorkerProbeState,
) {
    let worker_name = state.worker.clone();
    let now_reachable = state.reachable;
    let reason = state.reason.clone();
    let endpoint_display = state.endpoint_display.clone();

    let previous = match probe_state.write() {
        Ok(mut guard) => guard.insert(worker_name.clone(), state),
        Err(poisoned) => poisoned.into_inner().insert(worker_name.clone(), state),
    };
    let was_reachable = previous.map(|s| s.reachable);

    // The boot pass logs its own per-endpoint lines; only a genuine state
    // change from a known prior value is logged here (the confirmation pass
    // recovering a worker that started late, and the periodic re-probe).
    if was_reachable.is_some() && was_reachable != Some(now_reachable) {
        if now_reachable {
            tracing::info!(
                "External worker '{}' is reachable again at {}",
                worker_name,
                endpoint_display
            );
        } else {
            tracing::error!(
                "External worker '{}' became unreachable at {}: {}",
                worker_name,
                endpoint_display,
                reason.as_deref().unwrap_or("unknown error")
            );
        }
    }
}

/// WI#464: dial one worker endpoint and complete the real WebSocket
/// handshake (bearer + `lunarwing-agent-v1` subprotocol + `ready` frame),
/// then drop the socket.  This is deliberately a full handshake rather than
/// a plain TCP connect: a worker that rejects non-WS clients or the
/// subprotocol would otherwise read as reachable when it is not.
///
/// Observability only — the result is logged and recorded in the manager's
/// probe state; it never fails boot, disables a worker, or changes dispatch.
/// The auth token is never included in any returned string.
///
/// Bounded by [`WORKER_LIVENESS_PROBE_TIMEOUT`], separate from the worker's
/// dispatch `timeout_ms`.  Sends no job content.  The real worker name is
/// passed to the handshake (MR !2118 review TM-2) so an operator log names
/// the worker, and only the inner failure reason is returned so the outer
/// line is not double-prefixed.
async fn probe_worker_endpoint(
    worker_name: &str,
    url: &str,
    auth_token: Option<&str>,
) -> Result<(), String> {
    let probe = async {
        // Reuse the exact handshake used for dispatch so a reachable result
        // means "a job could connect now".  The returned stream is dropped
        // at the end of this block, which closes the socket.
        let (stream, _worker_id, _capabilities) =
            connect_and_handshake(url, auth_token, worker_name)
                .await
                .map_err(|error| match error {
                    OrchestratorError::ExternalWorkerConnectionFailed { reason, .. }
                    | OrchestratorError::ExternalWorkerProtocolError { reason, .. } => reason,
                    other => other.to_string(),
                })?;
        drop(stream);
        Ok::<(), String>(())
    };

    match tokio::time::timeout(WORKER_LIVENESS_PROBE_TIMEOUT, probe).await {
        Ok(result) => result,
        Err(_) => Err(format!(
            "probe timed out after {}s",
            WORKER_LIVENESS_PROBE_TIMEOUT.as_secs()
        )),
    }
}

/// WI#464: rendered `host:port` (scheme-default port applied) for probe log
/// lines and state.  Never includes the path, query, userinfo or token.
fn probe_endpoint_display(url: &str) -> String {
    endpoint_container_key(url)
}

/// WI#464: the result of probing one worker's endpoint list.
struct WorkerProbeOutcome {
    /// Last-known liveness for the worker as a whole.
    state: WorkerProbeState,
    /// Every endpoint that failed, as `(host:port display, reason)`, in
    /// configuration order.  Logged one line per entry by
    /// [`log_probe_outcome`] so a partially degraded worker is visible.
    failures: Vec<(String, String)>,
}

/// WI#464: probe one worker's endpoint list.  Every endpoint is dialed (not
/// just until the first success) so a dead endpoint beside a live one is
/// visible; the worker is reachable if *any* endpoint completes the handshake,
/// matching the dispatch LB-fallback shape.  All endpoints are dialed
/// concurrently and each is bounded by [`WORKER_LIVENESS_PROBE_TIMEOUT`], so
/// the pass costs one probe timeout per worker, not per endpoint.
async fn probe_worker_config(
    worker_name: &str,
    endpoints: &[WorkerEndpoint],
) -> WorkerProbeOutcome {
    let probes = endpoints.iter().map(|endpoint| {
        let display = probe_endpoint_display(&endpoint.url);
        let token = endpoint.auth_token.as_ref().map(|s| s.expose_secret());
        async move {
            let result = probe_worker_endpoint(worker_name, &endpoint.url, token).await;
            (display, result)
        }
    });
    let results = futures::future::join_all(probes).await;

    let mut failures: Vec<(String, String)> = Vec::new();
    let mut reachable_display: Option<String> = None;
    for (display, result) in results {
        match result {
            Ok(()) => {
                if reachable_display.is_none() {
                    reachable_display = Some(display);
                }
            }
            Err(reason) => failures.push((display, reason)),
        }
    }

    // Reachable if at least one endpoint answered (an empty endpoint list is
    // unreachable).  Prefer an endpoint that answered; otherwise report the
    // first failure so the log still names a concrete host.
    let reachable = endpoints.len() > failures.len();
    let endpoint_display = match reachable_display {
        Some(display) => display,
        None => failures
            .first()
            .map(|(display, _)| display.clone())
            .unwrap_or_else(|| "no endpoint".to_string()),
    };

    WorkerProbeOutcome {
        state: WorkerProbeState {
            worker: worker_name.to_string(),
            reachable,
            reason: failures.first().map(|(_, reason)| reason.clone()),
            endpoint_display,
            last_probe: Utc::now(),
        },
        failures,
    }
}

/// WI#464 (ask #3): probe the configured external workers live and return
/// their state, for `lunarwing doctor` (a separate process, so it cannot
/// read the running daemon's in-memory probe state).  Probes all workers
/// concurrently; each gets its own [`WORKER_LIVENESS_PROBE_TIMEOUT`] deadline.
/// Never returns an error: an unreachable worker is reported in its state.
pub async fn probe_configured_workers(configs: &[ExternalWorkerConfig]) -> Vec<WorkerProbeState> {
    let mut handles = Vec::with_capacity(configs.len());
    for config in configs {
        let worker_name = config.name.clone();
        let endpoints = config.endpoints();
        handles.push(tokio::spawn(async move {
            probe_worker_config(&worker_name, &endpoints).await
        }));
    }

    let mut states = Vec::with_capacity(handles.len());
    for handle in handles {
        match handle.await {
            Ok(outcome) => states.push(outcome.state),
            Err(join_error) => states.push(WorkerProbeState {
                worker: "?".to_string(),
                reachable: false,
                reason: Some(format!("probe task panicked: {join_error}")),
                endpoint_display: "unknown".to_string(),
                last_probe: Utc::now(),
            }),
        }
    }
    states.sort_by(|a, b| a.worker.cmp(&b.worker));
    states
}

#[allow(clippy::too_many_arguments)]
async fn run_external_task(
    job_id: Uuid,
    url: &str,
    auth_token: Option<&str>,
    task: &str,
    timeout_ms: u64,
    worker_name: &str,
    event_tx: Option<&broadcast::Sender<(Uuid, String, SseEvent)>>,
    context_manager: Option<&Arc<ContextManager>>,
    store: Option<&Arc<dyn Database>>,
    cancel_rx: watch::Receiver<Option<CancelReason>>,
    context: TaskContext,
    granted_redactor: Option<&SecretValueRedactor>,
    tool_binding: ToolProxyBinding,
    pool: &WorkerConnectionPool,
    pool_key: &str,
    prompt_rx: &mut mpsc::Receiver<ControlPrompt>,
    control_capability: &AtomicU8,
) -> Result<ExternalTaskResult, OrchestratorError> {
    use tokio_tungstenite::tungstenite;

    let event_user_id = context.user_id.clone();

    // Probe pooled connections before dispatch so a worker restart cannot leave
    // the next task attempting to use a dead WebSocket.
    let pooled = match pool.try_acquire(pool_key).await {
        Some(conn) => probe_pooled_connection(conn, worker_name).await,
        None => None,
    };

    let (mut write, mut read, worker_id, capabilities, from_pool) = if let Some(pooled) = pooled {
        tracing::debug!("Reusing pooled connection for '{worker_name}'");
        let PooledConnection {
            stream,
            worker_id,
            capabilities,
            ..
        } = pooled;
        let (w, r) = stream.split();
        (w, r, worker_id, capabilities, true)
    } else {
        let (stream, wid, capabilities) =
            connect_and_handshake(url, auth_token, worker_name).await?;
        let (w, r) = stream.split();
        (w, r, wid, capabilities, false)
    };

    // Publish the worker's control-channel capability (WI#328): only now can
    // `send_prompt` tell a supporting worker from one that would silently
    // drop the frame. Capabilities are stable for a worker binary, so the
    // value a pooled connection carries from its original handshake stays
    // authoritative for the reuse.
    control_capability.store(
        if capabilities.iter().any(|c| c == CAPABILITY_TASK_PROMPT) {
            ControlCapability::Supported
        } else {
            ControlCapability::Unsupported
        }
        .to_u8(),
        Ordering::Relaxed,
    );

    let source = if from_pool { "pooled" } else { "new" };
    tracing::info!(
        "External worker '{}' ready (worker_id={}, connection={})",
        worker_name,
        worker_id,
        source
    );

    // Emit job_started event
    emit_event(
        event_tx,
        job_id,
        &event_user_id,
        SseEvent::JobStatus {
            event_id: Some(ActivityId::next()),
            job_id: job_id.to_string(),
            message: format!("Connected to external worker '{worker_name}'"),
        },
    );

    // Send task_request. `timeout_ms` here is the already-resolved config
    // default (a concrete u64, never Option) — it serializes as an integer.
    // `TaskContext` omits None fields (project_dir) because the TS worker
    // bridges reject explicit JSON nulls.
    let task_request = Envelope::new(
        "task_request",
        serde_json::json!({
            "task_id": job_id.to_string(),
            "prompt": task,
            "context": context,
            "timeout_ms": timeout_ms,
        }),
    );

    let msg = tungstenite::Message::Text(
        serde_json::to_string(&task_request)
            .map_err(|e| OrchestratorError::ExternalWorkerProtocolError {
                worker_name: worker_name.to_string(),
                reason: format!("failed to serialize task_request: {e}"),
            })?
            .into(),
    );

    write
        .send(msg)
        .await
        .map_err(|e| OrchestratorError::ExternalWorkerProtocolError {
            worker_name: worker_name.to_string(),
            reason: format!("failed to send task_request: {e}"),
        })?;

    // Read messages until task_result or timeout
    let task_timeout = Duration::from_millis(timeout_ms);
    let mut accumulated_output = String::new();
    let mut cancel_rx = cancel_rx;
    let task_start = tokio::time::Instant::now();
    // MR !1506 review (CQ-3), tightened per !1521 DD-5/DD-10: bound the
    // number of proxied control frames (tool_call AND tool_list) a single
    // job may issue, independent of the per-tool rate limiter. Every
    // tool_call-typed frame counts — accepted, rejected, or malformed — so
    // a rejected-frame flood is capped too.
    let mut tool_calls_used: u32 = 0;
    // WI#328: seqs this loop actually put on the wire. A `task_prompt_ack` is
    // only recorded when it references one of these — a worker cannot forge
    // ack rows for prompts it never saw (MR !1508 review CT-8). Bounded by
    // MAX_CONTROL_PROMPTS_PER_JOB.
    let mut delivered_seqs = std::collections::HashSet::new();

    let result = tokio::time::timeout(task_timeout, async {
        loop {
            tokio::select! {
                msg = read.next() => {
                    let Some(msg_result) = msg else {
                        return Err(OrchestratorError::ExternalWorkerProtocolError {
                            worker_name: worker_name.to_string(),
                            reason: "connection closed unexpectedly".to_string(),
                        });
                    };

                    let ws_msg = msg_result.map_err(|e| {
                        OrchestratorError::ExternalWorkerProtocolError {
                            worker_name: worker_name.to_string(),
                            reason: format!("WebSocket error: {e}"),
                        }
                    })?;

                    if ws_msg.is_close() {
                        return Err(OrchestratorError::ExternalWorkerProtocolError {
                            worker_name: worker_name.to_string(),
                            reason: "connection closed by worker".to_string(),
                        });
                    }

                    if ws_msg.is_ping() || ws_msg.is_pong() {
                        continue;
                    }

                    let text = match ws_msg.to_text() {
                        Ok(t) => t,
                        Err(_) => continue,
                    };

                    // MR !1521 DD-5: an oversized `tool_call` frame is
                    // rejected BEFORE its payload is parsed into a heap
                    // `Value` when the probe can read the frame's `type`
                    // (`Cow` so an escaped `"type"` string still
                    // classifies, MR !1533 DP-1), and every
                    // tool_call-typed frame —
                    // accepted or rejected — counts toward the per-job cap
                    // so rejected-frame floods are bounded too. Rejection
                    // rows stop at the cap so a flood cannot spam
                    // job_events. Other message types may exceed 256 KiB,
                    // within the transport's 16 MiB message AND frame limits.
                    // The in-arm check below independently prevents oversized
                    // tool calls from dispatching if the probe misses them.
                    if text.len() > MAX_TOOL_CALL_FRAME_BYTES
                        && matches!(
                            serde_json::from_str::<TypeProbe<'_>>(text),
                            Ok(probe) if probe.msg_type == "tool_call"
                        )
                    {
                        tool_calls_used += 1;
                        if tool_calls_used <= MAX_TOOL_CALLS_PER_JOB {
                            record_tool_result(
                                store,
                                job_id,
                                "unknown",
                                false,
                                "tool_call frame rejected: too large",
                                granted_redactor,
                            )
                            .await;
                        }
                        let reply = tool_result_envelope(
                            "",
                            "error",
                            String::new(),
                            Some(format!(
                                "tool_call frame exceeds {MAX_TOOL_CALL_FRAME_BYTES} bytes"
                            )),
                        );
                        send_reply_envelope(&mut write, &reply, worker_name).await;
                        continue;
                    }

                    let env: Envelope = match serde_json::from_str(text) {
                        Ok(e) => e,
                        Err(e) => {
                            tracing::warn!("Ignoring unparseable message from '{}': {}", worker_name, e);
                            continue;
                        }
                    };

                    match env.msg_type.as_str() {
                        "task_progress" => {
                            if let Ok(progress) = serde_json::from_value::<TaskProgressPayload>(env.payload) {
                                // WI#702: the granted credential values are
                                // in this task's child env, so any streamed
                                // text may echo one. Scrub once here — the
                                // accumulated buffer, the SSE frame and the
                                // persisted row all take the scrubbed text.
                                let delta = scrub_granted(granted_redactor, &progress.delta);
                                // WI#263: a streamed delta is proof the worker
                                // is alive — unless it is a synthetic worker
                                // heartbeat (the kimi executor's "[worker]
                                // Still waiting…" keep-alive). A wedged CLI
                                // emits nothing at all while its heartbeat
                                // claims the task is active, so heartbeats
                                // must not refresh the genuine-evidence
                                // baseline used by stuck detection.
                                //
                                // WI#475: an external job's heartbeat is
                                // still evidence that the *executor* is
                                // alive and waiting on its CLI; it feeds the
                                // separate `last_worker_heartbeat_at` stamp
                                // and the larger external-worker idle
                                // threshold keeps a slow-LLM task out of
                                // self-repair while a totally silent worker
                                // still trips it.
                                if let Some(cm) = context_manager {
                                    let _ = cm
                                        .update_context(job_id, |ctx| {
                                            record_external_progress_at(
                                                ctx,
                                                delta.as_ref(),
                                                Utc::now(),
                                            );
                                        })
                                        .await;
                                }

                                // WI#267: heartbeats are not evidence. They
                                // must stay out of the recovery buffer or a
                                // heartbeat-only timeout (a wedged CLI with a
                                // healthy executor) is later presented as a
                                // preserved "partial investigation" that never
                                // existed. Only the keep-alive *sentence
                                // shape* is excluded (!1237 finding 1): the
                                // idle gate above intentionally stays on the
                                // broad prefix, but genuine `[worker] `
                                // diagnostics such as the opencode executors'
                                // "Transient provider failure; retrying…"
                                // retry notices are real evidence of what the
                                // worker was doing and must survive here.
                                if !is_heartbeat_only_frame(delta.as_ref()) {
                                    accumulated_output.push_str(delta.as_ref());
                                }

                                let mut data = serde_json::json!({ "content": delta.as_ref() });
                                let event_id = ActivityId::stamp(&mut data);
                                emit_event(
                                    event_tx,
                                    job_id,
                                    &event_user_id,
                                    SseEvent::JobMessage {
                                        event_id: Some(event_id),
                                        job_id: job_id.to_string(),
                                        content: delta.to_string(),
                                        role: "assistant".to_string(),
                                    },
                                );

                                // Persist as job event
                                save_stamped_event(store, job_id, "message", &data).await;
                            }
                        }
                        "task_result" => {
                            let result: TaskResultPayload =
                                serde_json::from_value(env.payload).map_err(|e| {
                                    OrchestratorError::ExternalWorkerProtocolError {
                                        worker_name: worker_name.to_string(),
                                        reason: format!("invalid task_result: {e}"),
                                    }
                                })?;

                            let status = ExternalTaskStatus::from_worker_status(
                                &result.status,
                                job_id,
                                worker_name,
                            );

                            // WI#267: a worker-reported *timeout* can carry
                            // synthetic heartbeats (an executor older than the
                            // daemon, or one that folds its keep-alives into
                            // the final output). Strip them before the buffer
                            // is used as timeout evidence so a heartbeat-only
                            // run is never presented as a partial
                            // investigation. Any other status keeps the
                            // worker-supplied output verbatim — a successful
                            // result is not "evidence" and must not have its
                            // whitespace or genuine `[worker] …` content
                            // rewritten (!1235 finding 2).
                            //
                            // !1237 finding 2: when a timed-out worker result
                            // strips down to nothing (or was empty all along),
                            // the fallback to the daemon's own genuine-progress
                            // buffer must happen HERE — before the result is
                            // constructed — so `res.output` and the persisted
                            // `timed_out_result_message` keep the real streamed
                            // work instead of collapsing to an error-only
                            // string.
                            let final_output = match status {
                                ExternalTaskStatus::TimedOut => {
                                    let sanitized = strip_worker_heartbeats(&result.output);
                                    if sanitized.is_empty() {
                                        accumulated_output.clone()
                                    } else {
                                        sanitized
                                    }
                                }
                                _ if result.output.is_empty() => accumulated_output.clone(),
                                _ => result.output.clone(),
                            };

                            // WI#702: scrub the terminal text before the
                            // result is built, so the parent tool result, the
                            // `result` event, the DB row and the timeout
                            // evidence all inherit value-redacted text.
                            return Ok(scrub_task_result(
                                ExternalTaskResult {
                                    status,
                                    output: final_output,
                                    error: result.error,
                                    duration_ms: result.duration_ms,
                                },
                                granted_redactor,
                            ));
                        }
                        // WI#324: proxied tool path. The worker invokes an
                        // allowlisted in-process tool; the reply rides the
                        // same WS control channel. Handled inline: the call
                        // carries its own per-tool timeout plus a cancel
                        // race, and the outer task deadline still bounds the
                        // whole loop.
                        "tool_call" => {
                            // MR !1521 DD-5: every tool_call-typed frame
                            // counts toward the per-job cap, accepted or not;
                            // rejection rows stop once the cap is crossed (one
                            // marker row is kept).
                            tool_calls_used += 1;
                            // MR !1533 DP-1: belt-and-braces size re-check.
                            // The pre-parse probe above rejects oversized
                            // frames it can classify, and the socket cap
                            // bounds what arrives at all — but once the
                            // `Envelope` parse ran, a >256 KiB frame must
                            // still never proceed to audit/persist/dispatch.
                            let reply = if text.len() > MAX_TOOL_CALL_FRAME_BYTES {
                                if tool_calls_used <= MAX_TOOL_CALLS_PER_JOB {
                                    record_tool_result(
                                        store,
                                        job_id,
                                        "unknown",
                                        false,
                                        "tool_call frame rejected: too large",
                                granted_redactor,
                                    )
                                    .await;
                                }
                                tool_result_envelope(
                                    "",
                                    "error",
                                    String::new(),
                                    Some(format!(
                                        "tool_call frame exceeds {MAX_TOOL_CALL_FRAME_BYTES} bytes"
                                    )),
                                )
                            } else {
                            match serde_json::from_value::<ToolCallPayload>(env.payload)
                            {
                                Ok(call) if tool_calls_used > MAX_TOOL_CALLS_PER_JOB => {
                                    // MR !1533 DP-3: this path never reaches
                                    // frame_binding_rejection, so the
                                    // worker-controlled fields are
                                    // unvalidated — validate before they are
                                    // persisted or echoed (control characters
                                    // would forge log lines / poison
                                    // job_events rows).
                                    let cap_name = if is_valid_frame_ident(&call.name, MAX_TOOL_NAME_BYTES) {
                                        call.name.as_str()
                                    } else {
                                        "unknown"
                                    };
                                    let cap_call_id = if is_valid_frame_ident(&call.call_id, MAX_CALL_ID_BYTES) {
                                        call.call_id.as_str()
                                    } else {
                                        ""
                                    };
                                    if tool_calls_used == MAX_TOOL_CALLS_PER_JOB + 1 {
                                        record_tool_result(
                                            store,
                                            job_id,
                                            cap_name,
                                            false,
                                            "tool_call denied: per-job call cap reached",
                                            granted_redactor,
                                        )
                                        .await;
                                    }
                                    tool_result_envelope(
                                        cap_call_id,
                                        "denied",
                                        String::new(),
                                        Some(format!(
                                            "per-job proxied tool call cap ({MAX_TOOL_CALLS_PER_JOB}) reached"
                                        )),
                                    )
                                }
                                Ok(call) => {
                                    let call_ctx = ToolCallCtx {
                                        proxy: tool_binding.proxy.as_ref(),
                                        allowlist: &tool_binding.allowlist,
                                        context_manager,
                                        store,
                                        job_id,
                                        worker_name,
                                        user_id: &event_user_id,
                                        granted_redactor,
                                    };
                                    handle_tool_call(&call_ctx, call, &cancel_rx).await
                                }
                                Err(_) if tool_calls_used > MAX_TOOL_CALLS_PER_JOB => {
                                    tool_result_envelope(
                                        "",
                                        "denied",
                                        String::new(),
                                        Some(format!(
                                            "per-job proxied tool call cap ({MAX_TOOL_CALLS_PER_JOB}) reached"
                                        )),
                                    )
                                }
                                Err(e) => {
                                    tracing::warn!(
                                        "Malformed tool_call from '{}': {}",
                                        worker_name,
                                        log_safe(&e.to_string(), 200)
                                    );
                                    record_tool_result(
                                        store,
                                        job_id,
                                        "unknown",
                                        false,
                                        "malformed tool_call frame",
                                        granted_redactor,
                                    )
                                    .await;
                                    tool_result_envelope(
                                        "",
                                        "error",
                                        String::new(),
                                        Some(format!("malformed tool_call frame: {e}")),
                                    )
                                }
                            }
                            };
                            send_reply_envelope(&mut write, &reply, worker_name).await;
                        }
                        // MR !1521 DD-10: `tool_list` is a control frame from
                        // the same untrusted peer — it counts toward the
                        // per-job frame budget, and a payload `task_id`, when
                        // present, must match this connection's job.
                        "tool_list" => {
                            tool_calls_used += 1;
                            let reply = if tool_calls_used > MAX_TOOL_CALLS_PER_JOB {
                                tool_catalog_error(&format!(
                                    "per-job proxied tool call cap ({MAX_TOOL_CALLS_PER_JOB}) reached"
                                ))
                            } else {
                                // MR !1533 DP-6b: a malformed payload (e.g. a
                                // numeric task_id) fails CLOSED — the binding
                                // rule cannot be evaluated, so the catalog is
                                // not served.
                                let task_id_ok =
                                    match serde_json::from_value::<ToolListPayload>(env.payload) {
                                        Ok(p) => p
                                            .task_id
                                            .is_none_or(|tid| tid == job_id.to_string()),
                                        Err(_) => false,
                                    };
                                if task_id_ok {
                                    build_tool_catalog(
                                        tool_binding.proxy.as_ref(),
                                        &tool_binding.allowlist,
                                        &event_user_id,
                                    )
                                    .await
                                } else {
                                    tool_catalog_error(&format!(
                                        "task_id must equal this connection's job id ({job_id})"
                                    ))
                                }
                            };
                            send_reply_envelope(&mut write, &reply, worker_name).await;
                        }
                        "pong" => {}
                        "task_prompt_ack" => {
                            // WI#328: worker receipt for a delivered control
                            // prompt. Only seqs this loop actually delivered
                            // are recorded; anything else (forged, duplicated,
                            // or for another task) is ignored — older workers
                            // never send acks at all. The row carries the
                            // worker's `accepted` flag (absent = true) so a
                            // refused prompt is auditable as such (MR !1525
                            // DI-8).
                            if let Ok(ack) =
                                serde_json::from_value::<TaskPromptAckPayload>(env.payload)
                                && ack.task_id == job_id.to_string()
                            {
                                if delivered_seqs.remove(&ack.seq) {
                                    persist_event(
                                        store,
                                        job_id,
                                        "control_ack",
                                        &format!(
                                            "seq={} accepted={}",
                                            ack.seq,
                                            ack.accepted.unwrap_or(true)
                                        ),
                                    )
                                    .await;
                                } else {
                                    tracing::debug!(
                                        %job_id,
                                        seq = ack.seq,
                                        "Ignoring task_prompt_ack for an undelivered or already-acked seq"
                                    );
                                }
                            }
                        }
                        other => {
                            tracing::debug!("Unknown message type '{}' from '{}'", other, worker_name);
                        }
                    }
                }
                Some(control) = prompt_rx.recv() => {
                    // WI#328 runtime control channel: push the next queued
                    // follow-up prompt/directive as a `task_prompt` envelope.
                    // The frame goes out as soon as this loop selects the arm;
                    // holding it until the worker's current turn ends (no
                    // mid-LLM-call injection) is the worker's obligation —
                    // capability-advertising workers implement that.
                    dispatch_control_prompt(
                        &mut write,
                        job_id,
                        worker_name,
                        &control,
                        store,
                        &mut delivered_seqs,
                    )
                    .await;
                }
                reason = wait_for_cancellation(&mut cancel_rx) => {
                    // MR !1525 DI-7: close the control queue FIRST. The
                    // bounded handoff below never drains the queue, so
                    // prompts submitted during it must get an explicit
                    // rejection (and anything still queued is recorded as
                    // dropped) instead of a false "queued".
                    close_control_queue(job_id, prompt_rx, store).await;
                    send_cancel_envelope(&mut write, job_id).await;
                    // Bounded handoff (WI#149): wait for the worker's terminal
                    // frame (a `task_result` for this job) or socket close
                    // before returning, so the cancel actually reaches a live
                    // read loop instead of racing connection teardown. The
                    // worker's ack, when observed, is authoritative for the
                    // cancel bookkeeping; the timeout expiry is the fallback
                    // for pre-WI#101 workers that never ack.
                    //
                    // The wait is capped to the task's remaining budget so a
                    // cancel racing the last seconds of the task window still
                    // resolves as Cancelled — the outer deadline must not drop
                    // this future mid-handoff and misreport TimedOut.
                    let elapsed = tokio::time::Instant::now()
                        .saturating_duration_since(task_start)
                        + CANCEL_ACK_TASK_MARGIN;
                    let ack_budget = task_timeout
                        .saturating_sub(elapsed)
                        .min(CANCEL_ACK_TIMEOUT);
                    if let Some(result) =
                        wait_for_cancel_ack(
                            &mut read,
                            &mut write,
                            job_id,
                            worker_name,
                            ack_budget,
                            store,
                            granted_redactor,
                        )
                        .await
                    {
                        // WI#702: the acked terminal frame is worker text too.
                        return Ok(scrub_task_result(result, granted_redactor));
                    }
                    return Ok(scrub_task_result(
                        ExternalTaskResult {
                            status: ExternalTaskStatus::Cancelled,
                            output: accumulated_output.clone(),
                            error: Some(reason.message().to_string()),
                            duration_ms: 0,
                        },
                        granted_redactor,
                    ));
                }
            }
        }
    })
    .await;

    // MR !1525 DI-7: close the control queue the moment the read loop exits
    // (any reason — result, protocol error, cancel, or timeout), before the
    // post-loop transition/DB writes below. Prompts sent in that window get
    // an explicit rejection instead of a false "queued", and anything still
    // buffered is recorded as dropped.
    close_control_queue(job_id, prompt_rx, store).await;

    // MR !1537 review DW-6: a prompt the daemon put on the wire but the
    // worker never acked (e.g. the final-drain refusal whose ack is emitted
    // after `task_result`, or a worker that went silent) must not look
    // "delivered, then vanished" in the audit trail. Record each leftover
    // delivered seq as unacked so the gap is explicit.
    if !delivered_seqs.is_empty() {
        let mut unacked: Vec<u64> = delivered_seqs.iter().copied().collect();
        unacked.sort_unstable();
        for seq in unacked {
            persist_event(
                store,
                job_id,
                "control_prompt",
                &format!("unacked seq={seq}: task ended before the worker acked"),
            )
            .await;
        }
    }

    let task_result = match result {
        Ok(r) => r?,
        Err(_) => {
            // Tell the worker to abort its underlying provider/session work before
            // dropping the socket. Its own deadline is defense in depth, not the
            // daemon's only cancellation mechanism.
            send_cancel_envelope(&mut write, job_id).await;
            // Bounded handoff on the timeout path too (WI#149): give the worker
            // the same window to acknowledge before the connection is torn
            // down, so its cancel processing isn't racing socket cleanup.
            let _ = wait_for_cancel_ack(
                &mut read,
                &mut write,
                job_id,
                worker_name,
                CANCEL_ACK_TIMEOUT,
                store,
                granted_redactor,
            )
            .await;
            // WI#263: the streamed investigation is real work. Persist a
            // bounded evidence snapshot and a fallback-deliverable marker so
            // the partial result survives the timeout instead of vanishing
            // with the connection.
            preserve_timeout_evidence(
                job_id,
                worker_name,
                &accumulated_output,
                context_manager,
                store,
            )
            .await;
            return Err(OrchestratorError::ExternalWorkerTimeout {
                worker_name: worker_name.to_string(),
                job_id,
            });
        }
    };

    let (success, final_state, status_str, final_msg) = match &task_result.status {
        ExternalTaskStatus::Success => (
            true,
            JobState::Completed,
            "completed",
            format!("Completed: {}", task_result.output),
        ),
        ExternalTaskStatus::Cancelled => (
            false,
            JobState::Cancelled,
            "cancelled",
            task_result
                .error
                .clone()
                .unwrap_or_else(|| CancelReason::User.message().to_string()),
        ),
        ExternalTaskStatus::TimedOut => {
            // WI#263: a worker-reported timeout (e.g. the kimi silence
            // watchdog resolving a wedged CLI) carries the streamed
            // investigation in `output`. The deliverable evidence must reach
            // the persisted result — an error string alone loses the work.
            (
                false,
                JobState::Failed,
                "timed_out",
                timed_out_result_message(task_result.error.as_deref(), &task_result.output),
            )
        }
        ExternalTaskStatus::Failed => (
            false,
            JobState::Failed,
            "failed",
            format!(
                "Failed: {}",
                task_result.error.as_deref().unwrap_or("unknown error")
            ),
        ),
    };

    // WI#263: preserve a bounded evidence snapshot whenever the task resolves
    // as timed out — whether the daemon's own deadline fired (handled at the
    // timeout return above) or the *worker* reported TimedOut (e.g. the kimi
    // silence watchdog). Covers both wait=true and wait=false callers: the
    // snapshot lives in job metadata + a job event, not the caller's return
    // value.
    if task_result.status == ExternalTaskStatus::TimedOut {
        // WI#267: by this point `task_result.output` is already the sanitized
        // worker output with the genuine-progress fallback applied (see the
        // task_result frame handler), and `accumulated_output` excludes
        // keep-alive frames (the read loop gates on the heartbeat shape). A
        // heartbeat-only timeout therefore resolves with empty evidence and
        // preserves nothing — which is the correct outcome: nothing genuine
        // streamed. `preserve_timeout_evidence` itself is idempotent w.r.t.
        // heartbeats (it drops whitespace-only buffers), so this is defense
        // in depth rather than a second stripping site.
        let evidence = if task_result.output.is_empty() {
            accumulated_output.clone()
        } else {
            task_result.output.clone()
        };
        preserve_timeout_evidence(job_id, worker_name, &evidence, context_manager, store).await;
    }

    if let Some(cm) = context_manager {
        let transition = cm
            .update_context(job_id, |ctx| {
                if ctx.state == final_state {
                    return Ok(());
                }
                ctx.transition_to(final_state, task_result.error.clone())
            })
            .await;
        match transition {
            Ok(Ok(())) => {}
            Ok(Err(reason)) => {
                // A rejected transition (e.g. terminal state already reached)
                // must not be silently discarded (WI#263): log it so the lost
                // state update is observable, including the recovered output
                // size so operators can see evidence was received.
                tracing::warn!(
                    job_id = %job_id,
                    worker = worker_name,
                    from_state_result = %status_str,
                    output_bytes = final_msg.len(),
                    "Could not apply external worker final state: {reason}"
                );
            }
            Err(error) => {
                tracing::warn!(
                    job_id = %job_id,
                    "Failed to load job context for final state: {error}"
                );
            }
        }
    }

    // Persist final event
    let event_id = persist_result_event(store, job_id, status_str, success, &final_msg).await;

    // Emit final SSE event
    emit_event(
        event_tx,
        job_id,
        &event_user_id,
        SseEvent::JobResult {
            event_id: Some(event_id),
            job_id: job_id.to_string(),
            status: status_str.to_string(),
            // WI#1214: the outcome is derived above from the worker's own
            // `ExternalTaskStatus`; state it explicitly for the live stream.
            success: Some(success),
            session_id: None,
            fallback_deliverable: None,
        },
    );

    // Update DB job record
    if let Some(db) = store {
        let _ = db
            .update_sandbox_job_status(
                job_id,
                status_str,
                Some(success),
                task_result.error.as_deref(),
                None,
                Some(Utc::now()),
            )
            .await;
    }

    // Return the connection to the pool for reuse on successful tasks.
    // On failure/cancel/timeout paths the connection may be in an
    // indeterminate state, so we drop it instead of risking corruption.
    if success {
        match write.reunite(read) {
            Ok(stream) => {
                tracing::debug!(
                    "Returning connection to pool for '{worker_name}' (key={pool_key})"
                );
                pool.release(
                    pool_key.to_string(),
                    PooledConnection {
                        stream,
                        worker_id,
                        capabilities,
                        last_used: std::time::Instant::now(),
                    },
                )
                .await;
            }
            Err(e) => {
                tracing::warn!("Failed to reunite WebSocket halves for '{worker_name}': {e}");
            }
        }
    }

    Ok(task_result)
}

// ── Helpers ─────────────────────────────────────────────────────────

/// Close a task's control queue and record anything still queued as dropped
/// (WI#328). Closing the receiver makes every subsequent `try_send` fail, so
/// prompts submitted afterwards get an explicit `ExternalWorkerTaskNotActive`
/// instead of a false "queued" — and prompts that raced the exit are visible
/// in the job event log instead of vanishing (MR !1508 review CT-2; delivery
/// is at-most-once).
///
/// Called at the top of the cancel arm and immediately after the read loop
/// exits (MR !1525 DI-7), and again by `execute_task` for the pre-loop
/// failure paths (connect/handshake) that never enter the loop. Idempotent:
/// `close` on a closed receiver is a no-op and the drain finds nothing.
async fn close_control_queue(
    job_id: Uuid,
    prompt_rx: &mut mpsc::Receiver<ControlPrompt>,
    store: Option<&Arc<dyn Database>>,
) {
    prompt_rx.close();
    while let Ok(prompt) = prompt_rx.try_recv() {
        persist_event(
            store,
            job_id,
            "control_prompt",
            &format!(
                "dropped seq={} done={}: task ended before delivery",
                prompt.seq, prompt.done
            ),
        )
        .await;
    }
}

async fn wait_for_cancellation(
    cancel_rx: &mut watch::Receiver<Option<CancelReason>>,
) -> CancelReason {
    loop {
        let reason = *cancel_rx.borrow();
        if let Some(reason) = reason {
            return reason;
        }
        if cancel_rx.changed().await.is_err() {
            std::future::pending::<()>().await;
        }
    }
}

async fn send_cancel_envelope(write: &mut WsWrite, job_id: Uuid) {
    let cancel_env = Envelope::new(
        "cancel",
        serde_json::json!({ "task_id": job_id.to_string() }),
    );
    let Ok(json) = serde_json::to_string(&cancel_env) else {
        return;
    };
    if tokio::time::timeout(
        CANCEL_SEND_TIMEOUT,
        write.send(tokio_tungstenite::tungstenite::Message::Text(json.into())),
    )
    .await
    .is_err()
    {
        tracing::warn!(%job_id, "Timed out sending external worker cancellation");
    }
}

/// Deliver one queued control prompt and record the outcome in the job event
/// log (WI#328). Delivery is at-most-once: a failed send loses the prompt but
/// never aborts the task — a genuinely dead socket fails the read side on its
/// own (MR !1508 review CT-2). Successful deliveries are tracked in
/// `delivered_seqs` so only their `task_prompt_ack`s are accepted.
async fn dispatch_control_prompt(
    write: &mut WsWrite,
    job_id: Uuid,
    worker_name: &str,
    control: &ControlPrompt,
    store: Option<&Arc<dyn Database>>,
    delivered_seqs: &mut std::collections::HashSet<u64>,
) {
    match deliver_control_prompt(write, job_id, worker_name, control).await {
        Ok(()) => {
            delivered_seqs.insert(control.seq);
            persist_event(
                store,
                job_id,
                "control_prompt",
                &format!("delivered seq={} done={}", control.seq, control.done),
            )
            .await;
        }
        Err(error) => {
            tracing::warn!(
                %job_id,
                seq = control.seq,
                "task_prompt delivery failed (prompt dropped): {error}"
            );
            persist_event(
                store,
                job_id,
                "control_prompt",
                &format!("delivery_failed seq={}: {error}", control.seq),
            )
            .await;
        }
    }
}

/// Deliver one queued control prompt to the worker as a `task_prompt`
/// envelope (WI#328). The channel carries TEXT directives only; content was
/// validated at enqueue. Callers decide what a send failure means —
/// [`dispatch_control_prompt`] treats it as a lost prompt, not a dead task.
/// Generic over the stream so tests can exercise the real wire format over
/// an in-memory duplex pair (MR !1552 review EJ-4).
async fn deliver_control_prompt<S>(
    write: &mut futures::stream::SplitSink<
        WebSocketStream<S>,
        tokio_tungstenite::tungstenite::Message,
    >,
    job_id: Uuid,
    worker_name: &str,
    control: &ControlPrompt,
) -> Result<(), OrchestratorError>
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
{
    let env = Envelope::new(
        "task_prompt",
        serde_json::json!({
            "task_id": job_id.to_string(),
            "seq": control.seq,
            "prompt": control.prompt,
            "done": control.done,
        }),
    );
    let json = serde_json::to_string(&env).map_err(|e| {
        OrchestratorError::ExternalWorkerProtocolError {
            worker_name: worker_name.to_string(),
            reason: format!("failed to serialize task_prompt: {e}"),
        }
    })?;
    tokio::time::timeout(
        CONTROL_SEND_TIMEOUT,
        write.send(tokio_tungstenite::tungstenite::Message::Text(json.into())),
    )
    .await
    .map_err(|_| OrchestratorError::ExternalWorkerProtocolError {
        worker_name: worker_name.to_string(),
        reason: "timed out sending task_prompt".to_string(),
    })?
    .map_err(|e| OrchestratorError::ExternalWorkerProtocolError {
        worker_name: worker_name.to_string(),
        reason: format!("failed to send task_prompt: {e}"),
    })
}

/// Wait bounded for the worker's terminal frame after a cancel envelope
/// (WI#149). Consumes frames until a `task_result` envelope for `job_id`
/// arrives (returned to the caller so the worker's own cancel status/output
/// wins), the socket closes (worker done; handoff complete), or the deadline
/// expires (pre-WI#101 worker that never acks — proceed with teardown).
///
/// Frame parsing is best-effort by design: progress/pong frames are skipped,
/// and malformed frames don't abort the wait, since all we need is either the
/// terminal frame or the socket's end. `tool_call` frames arriving during the
/// handoff are answered with an `error` reply (MR !1506 review CQ-8): the
/// daemon always answers, and a cancelled job must not start new tool work.
/// Each answered call is also persisted as a canonical `tool_result` row
/// (MR !1521 CQ-4 follow-up), bounded by [`MAX_HANDOFF_TOOL_RESULT_ROWS`] so
/// a cancel-window flood cannot spam job_events.
async fn wait_for_cancel_ack(
    read: &mut WsRead,
    write: &mut WsWrite,
    job_id: Uuid,
    worker_name: &str,
    budget: Duration,
    store: Option<&Arc<dyn Database>>,
    granted_redactor: Option<&SecretValueRedactor>,
) -> Option<ExternalTaskResult> {
    let mut handoff_tool_calls: u32 = 0;
    let deadline = tokio::time::timeout(budget, async {
        loop {
            let msg = read.next().await?;
            let ws_msg = match msg {
                Ok(m) => m,
                Err(_) => return None,
            };
            if ws_msg.is_close() || ws_msg.is_ping() || ws_msg.is_pong() {
                continue;
            }
            let Ok(text) = ws_msg.to_text() else {
                continue;
            };
            let Ok(env) = serde_json::from_str::<Envelope>(text) else {
                continue;
            };
            if env.msg_type == "tool_call" {
                let call_id = env
                    .payload
                    .get("call_id")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string();
                if handoff_tool_calls < MAX_HANDOFF_TOOL_RESULT_ROWS {
                    handoff_tool_calls += 1;
                    record_tool_result(
                        store,
                        job_id,
                        "unknown",
                        false,
                        "tool_call rejected during cancel handoff",
                        granted_redactor,
                    )
                    .await;
                }
                let reply = tool_result_envelope(
                    &call_id,
                    "error",
                    String::new(),
                    Some("job is being cancelled; tool call rejected".to_string()),
                );
                send_reply_envelope(write, &reply, worker_name).await;
                continue;
            }
            if env.msg_type != "task_result" {
                continue;
            }
            let payload: TaskResultPayload = match serde_json::from_value(env.payload) {
                Ok(p) => p,
                Err(_) => continue,
            };
            if payload.task_id != job_id.to_string() {
                continue;
            }
            let status =
                ExternalTaskStatus::from_worker_status(&payload.status, job_id, worker_name);
            return Some(ExternalTaskResult {
                status,
                output: payload.output,
                error: payload.error,
                duration_ms: payload.duration_ms,
            });
        }
    })
    .await;

    match deadline {
        // Inner loop returned: either the terminal frame (Some) or socket
        // close/error (None). Both complete the handoff.
        Ok(inner) => inner,
        // Deadline expired without a terminal frame: handoff window exhausted,
        // fall back to daemon-side cancel bookkeeping.
        Err(_) => {
            tracing::debug!(
                %job_id,
                worker = worker_name,
                budget_ms = budget.as_millis() as u64,
                "External worker did not ack cancel within the handoff window; proceeding"
            );
            None
        }
    }
}

fn emit_event(
    tx: Option<&broadcast::Sender<(Uuid, String, SseEvent)>>,
    job_id: Uuid,
    user_id: &str,
    event: SseEvent,
) {
    if let Some(tx) = tx {
        let _ = tx.send((job_id, user_id.to_string(), event));
    }
}

async fn persist_event(
    store: Option<&Arc<dyn Database>>,
    job_id: Uuid,
    event_type: &str,
    data: &str,
) -> ActivityId {
    persist_event_value(
        store,
        job_id,
        event_type,
        serde_json::json!({ "content": data }),
    )
    .await
}

/// Keep the structured outcome alongside the text when history supplies the
/// first delivery of a result (WI#1214). The live copy carries the same ID.
async fn persist_result_event(
    store: Option<&Arc<dyn Database>>,
    job_id: Uuid,
    status: &str,
    success: bool,
    message: &str,
) -> ActivityId {
    persist_event_value(
        store,
        job_id,
        "result",
        serde_json::json!({ "content": message, "status": status, "success": success }),
    )
    .await
}

// ── Proxied tool path helpers (WI#324) ──────────────────────────────

// Bounds for the proxied tool path (MR !1506 review CQ-3): the worker is an
// untrusted container, so every worker-controlled field is validated and
// capped before it is parsed, persisted, or logged.
/// Maximum serialized size of one `tool_call` WS frame.
const MAX_TOOL_CALL_FRAME_BYTES: usize = 256 * 1024;
/// Maximum proxied tool calls a single job may issue.
const MAX_TOOL_CALLS_PER_JOB: u32 = 100;
/// Tool names are validated as bounded identifiers before use.
const MAX_TOOL_NAME_BYTES: usize = 128;
/// Worker-chosen correlation ids get the same treatment.
const MAX_CALL_ID_BYTES: usize = 128;
/// Maximum `tool_result` rows persisted for `tool_call` frames answered
/// during a cancel handoff (MR !1521 CQ-4 follow-up: auditable, but bounded).
const MAX_HANDOFF_TOOL_RESULT_ROWS: u32 = 5;

/// Proxy-level positive capability set (MR !1533 DP-2): the WI#324 phase-1
/// tools — memory read+write, knowledge search/submit/get-topic and gitlab —
/// are the ONLY tools reachable from an untrusted worker container. Enforced at allowlist
/// load and again at dispatch on the resolved name. A denylist cannot
/// deliver this scoping: the dev file tools (`read_file`/`list_dir` with no
/// `base_dir` accept any absolute host path, handing the container daemon-
/// user reads of config, env, DB and key material) and every future
/// host-side registration would be exposed by default. The denylist below
/// stays as defense in depth for the worst offenders and to produce a
/// precise load-time message for them.
const PROXY_TOOL_ALLOWLIST: &[&str] = &[
    "memory_read",
    "memory_write",
    "knowledge_search",
    "knowledge_submit_note",
    "knowledge_get_topic",
    "gitlab_tool",
    // This legacy registry spelling is still supported. Do not normalize
    // arbitrary names: e.g. memory-write must not bypass memory_write policy.
    "gitlab-tool",
];

/// Whether a tool name is in the WI#324 phase-1 proxy capability set
/// (MR !1533 DP-2).
fn is_proxy_phase1_tool(name: &str) -> bool {
    PROXY_TOOL_ALLOWLIST.contains(&name)
}

/// Proxy-level hard denylist (MR !1521 DD-4, extended MR !1533 DP-2): tools
/// that must NEVER be reachable from an untrusted worker container, enforced
/// both at allowlist load and at dispatch time. These names are NOT on the
/// engine's `AUTONOMOUS_TOOL_DENYLIST` (which targets jobs/routines), so
/// without this list an operator entry like `tool_allowlist = ["shell"]`
/// would pass every gate and hand the container command execution on the
/// daemon host (direct exec when the Docker sandbox is unavailable). The
/// proxied path is phase-1 scoped to the WI#324 capability set (see
/// `PROXY_TOOL_ALLOWLIST`); this list remains as defense in depth so a
/// registry-side alias or a later-registered tool under one of these names
/// is still refused even if the phase-1 set is ever widened carelessly.
const PROXY_TOOL_DENYLIST: &[&str] = &[
    // Host command/file execution or arbitrary host reads as the daemon user.
    "shell",
    "read_file",
    "write_file",
    "list_dir",
    "apply_patch",
    // Host-side stores.
    "attachment_store",
    // Outbound HTTP with daemon-side credentials.
    "http",
    // Cross-channel messaging and job control/observation planes.
    "message",
    "cancel_job",
    "job_events",
    "job_status",
    "list_jobs",
];

/// Whether a tool name is hard-denied for the proxied path (MR !1521 DD-4).
/// Alias-aware callers pass the resolved name; the check is deliberately
/// independent of the autonomous gates so it cannot be unlocked by an
/// allowlist grant.
fn is_proxy_denied_tool(name: &str) -> bool {
    PROXY_TOOL_DENYLIST.contains(&name)
}

/// Whether a tool name may ever cross the proxied path (MR !1533 DP-2):
/// inside the phase-1 capability set AND not hard-denied. Alias-aware
/// callers pass the resolved name. This is the dispatch/catalog predicate;
/// the load-time sanitizer reports the two failure modes separately.
fn is_proxy_callable(name: &str) -> bool {
    is_proxy_phase1_tool(name) && !is_proxy_denied_tool(name)
}

/// Whether `name` is permitted by a worker's tool allowlist. Deny-by-default:
/// an empty list rejects everything; exact name match only. There is
/// deliberately no `"*"` wildcard (MR !1506 review CQ-1): a wildcard on an
/// untrusted container is a full tenant-admin grant.
fn tool_name_allowed(allowlist: &[String], name: &str) -> bool {
    allowlist.iter().any(|entry| entry == name)
}

/// Sanitize a worker's configured `tool_allowlist` when the manager takes the
/// config (MR !1506 review CQ-1/CQ-7, MR !1521 DD-4, MR !1533 DP-2). Dropped
/// entries are config errors worth surfacing, so each is logged:
/// - `"*"` is not honored — it was the rejected MR's full-admin escape hatch;
/// - names on the autonomous denylist can never pass the execution gates;
/// - names on the proxy denylist (`PROXY_TOOL_DENYLIST`: host-execution,
///   host-read, store and cross-plane tools) must never be reachable from an
///   untrusted container;
/// - names outside the WI#324 phase-1 capability set (`PROXY_TOOL_ALLOWLIST`)
///   are dropped — the proxied surface is a positive list, so unlisted and
///   future host tools are excluded by default;
/// - entries that are not valid tool identifiers are useless;
/// - a cleartext `ws://` endpoint to a non-loopback host strips the whole
///   allowlist: tool authority must never ride a channel an on-path attacker
///   can inject frames into.
///
/// Grants match requested names literally; registry alias resolution is then
/// checked against the same phase-1 set. Both GitLab spellings are supported.
fn sanitize_tool_allowlist(
    worker_name: &str,
    allowlist: &[String],
    cleartext_remote: bool,
) -> Vec<String> {
    if cleartext_remote && !allowlist.is_empty() {
        tracing::error!(
            worker = worker_name,
            "tool_allowlist stripped: cleartext ws:// to a non-loopback host may not carry \
             proxied tool authority; use wss:// or a loopback endpoint"
        );
        return Vec::new();
    }
    let mut sanitized = Vec::with_capacity(allowlist.len());
    for entry in allowlist {
        if entry == "*" {
            tracing::warn!(
                worker = worker_name,
                "tool_allowlist entry \"*\" is not supported and was dropped; list tools by name"
            );
            continue;
        }
        if !is_valid_frame_ident(entry, MAX_TOOL_NAME_BYTES) {
            tracing::warn!(
                worker = worker_name,
                entry = %log_safe(entry, 64),
                "tool_allowlist entry is not a valid tool identifier and was dropped"
            );
            continue;
        }
        if is_autonomous_tool_denylisted(entry) {
            tracing::warn!(
                worker = worker_name,
                entry = %entry.as_str(),
                "tool_allowlist entry is on the autonomous denylist and was dropped"
            );
            continue;
        }
        if is_proxy_denied_tool(entry) {
            tracing::warn!(
                worker = worker_name,
                entry = %entry.as_str(),
                "tool_allowlist entry is on the proxy denylist (host-execution/cross-plane) and was dropped"
            );
            continue;
        }
        if !is_proxy_phase1_tool(entry) {
            tracing::warn!(
                worker = worker_name,
                entry = %entry.as_str(),
                "tool_allowlist entry is outside the WI#324 phase-1 proxy capability set and was dropped"
            );
            continue;
        }
        sanitized.push(entry.clone());
    }
    sanitized
}

/// Whether a worker-supplied frame field is a bounded identifier
/// (`[A-Za-z0-9_-]`, 1..=max bytes). Applied before the value is persisted
/// or logged so newlines/control characters cannot forge log lines or
/// poison job_events rows (MR !1506 review CQ-3).
fn is_valid_frame_ident(value: &str, max: usize) -> bool {
    !value.is_empty()
        && value.len() <= max
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

/// Render an untrusted string safe for a single log line: control characters
/// become spaces and the result is truncated.
fn log_safe(value: &str, max_chars: usize) -> String {
    value
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .take(max_chars)
        .collect()
}

/// Truncate a string for the canonical job_events preview shape (the
/// in-process worker path previews tool input/output at 500 chars).
fn preview(value: &str, max_chars: usize) -> String {
    let mut out: String = value.chars().take(max_chars).collect();
    if value.chars().count() > max_chars {
        out.push('…');
    }
    out
}

/// Build the daemon → worker reply for a `tool_call`. `status` is
/// "success" | "error" | "denied" — a denied call is a hard reject, never a
/// silent empty result. This is the tool-result vocabulary. On the worker →
/// daemon `task_result` side the lanes send "success" | "error" |
/// "cancelled" | "timed_out", and "failed" is additionally accepted — it is
/// the word the daemon stores and reports a failed result under (see
/// [`ExternalTaskStatus::from_worker_status`]).
fn tool_result_envelope(
    call_id: &str,
    status: &str,
    output: String,
    error: Option<String>,
) -> Envelope {
    Envelope::new(
        "tool_result",
        serde_json::json!({
            "call_id": call_id,
            "status": status,
            "output": output,
            "error": error,
        }),
    )
}

/// Send one reply envelope on the task socket. Send failures are logged, not
/// propagated: a broken socket fails the next read anyway, and a tool reply
/// must never abort the surrounding task loop.
async fn send_reply_envelope(write: &mut WsWrite, env: &Envelope, worker_name: &str) {
    let Ok(json) = serde_json::to_string(env) else {
        tracing::warn!(
            "Failed to serialize {} reply for '{worker_name}'",
            env.msg_type
        );
        return;
    };
    if let Err(e) = write
        .send(tokio_tungstenite::tungstenite::Message::Text(json.into()))
        .await
    {
        tracing::warn!(
            "Failed to send {} reply to '{worker_name}': {e}",
            env.msg_type
        );
    }
}

/// Stamp structured events too: history-only tool rows can fall between two
/// streamed messages even if the history request completes much later.
async fn persist_event_value(
    store: Option<&Arc<dyn Database>>,
    job_id: Uuid,
    event_type: &str,
    mut value: serde_json::Value,
) -> ActivityId {
    let event_id = ActivityId::stamp(&mut value);
    save_stamped_event(store, job_id, event_type, &value).await;
    event_id
}

async fn save_stamped_event(
    store: Option<&Arc<dyn Database>>,
    job_id: Uuid,
    event_type: &str,
    value: &serde_json::Value,
) {
    if let Some(db) = store
        && let Err(error) = db.save_job_event(job_id, event_type, value).await
    {
        tracing::warn!(
            %job_id,
            event_type,
            "Failed to persist external worker event: {error}"
        );
    }
}

/// Record a proxied call in the canonical `tool_use {tool_name,input}` shape
/// (same schema as `worker/job.rs`). The input preview is redacted with the
/// resolved tool's sensitive params, passed through the sanitizer's leak scan,
/// and scrubbed for this task's granted values (WI#711). The tool is resolved
/// here only for its `sensitive_params`; the gates re-resolve authoritatively.
async fn record_tool_use(ctx: &ToolCallCtx<'_>, call: &ToolCallPayload) {
    let input = match ctx.proxy {
        Some(proxy) => {
            // The resolved Arc must outlive the `sensitive_params` borrow.
            let resolved = proxy
                .tools
                .get_resolved_for_user(&call.name, ctx.user_id)
                .await;
            let sensitive: &[&str] = match &resolved {
                Some((_, tool)) => tool.sensitive_params(),
                None => &[],
            };
            let redacted = redact_params(&call.arguments, sensitive);
            drop(resolved);
            proxy
                .safety
                .sanitize_tool_output(&call.name, &redacted.to_string())
                .content
        }
        None => call.arguments.to_string(),
    };
    let input = scrub_granted(ctx.granted_redactor, &input);
    let tool_name = scrub_granted(ctx.granted_redactor, &call.name);
    persist_event_value(
        ctx.store,
        ctx.job_id,
        "tool_use",
        serde_json::json!({
            "tool_name": tool_name.as_ref(),
            "input": preview(input.as_ref(), 500),
        }),
    )
    .await;
}

/// Record the outcome in the canonical `tool_result {tool_name,success,
/// output}` shape. `success: false` is load-bearing: the web renderer
/// computes `data.success !== false`, so denied/failed proxied calls must
/// carry it explicitly or they render as green checkmarks (CQ-4).
async fn record_tool_result(
    store: Option<&Arc<dyn Database>>,
    job_id: Uuid,
    tool_name: &str,
    success: bool,
    output: &str,
    granted_redactor: Option<&SecretValueRedactor>,
) {
    let tool_name = scrub_granted(granted_redactor, tool_name);
    let output = scrub_granted(granted_redactor, output);
    persist_event_value(
        store,
        job_id,
        "tool_result",
        serde_json::json!({
            "tool_name": tool_name.as_ref(),
            "success": success,
            "output": preview(output.as_ref(), 500),
        }),
    )
    .await;
}

/// Everything dispatching one `tool_call` needs that the frame itself must
/// never supply: scoping comes from the connection's job, never from
/// worker-controlled frame fields.
struct ToolCallCtx<'a> {
    proxy: Option<&'a ToolProxy>,
    allowlist: &'a [String],
    context_manager: Option<&'a Arc<ContextManager>>,
    store: Option<&'a Arc<dyn Database>>,
    job_id: Uuid,
    worker_name: &'a str,
    user_id: &'a str,
    granted_redactor: Option<&'a SecretValueRedactor>,
}

/// Handle one worker `tool_call` frame: job binding → identifier checks →
/// capability gate → tenant-scoped dispatch with the repo's
/// autonomous-execution hard gates → sanitized reply. Every outcome
/// (success, denial, error, malformed) is persisted in the canonical
/// `tool_use`/`tool_result` job_events shape (MR !1506 review CQ-4). The
/// per-job call cap is enforced by the read loop before dispatch (MR !1521
/// DD-5): every tool_call-typed frame counts there, accepted or not.
async fn handle_tool_call(
    ctx: &ToolCallCtx<'_>,
    call: ToolCallPayload,
    cancel_rx: &watch::Receiver<Option<CancelReason>>,
) -> Envelope {
    if let Some(reply) = frame_binding_rejection(ctx, &call).await {
        return reply;
    }

    // MR !1521 DD-6: a proxied call is job activity. A tool-only worker that
    // never updates `last_activity_at` looks wedged to stuck-job detection
    // (and to a heartbeat watchdog on the same signal) after the idle
    // threshold, so every accepted call refreshes it — mirroring what a
    // genuine `task_progress` delta does in the read loop.
    if let Some(cm) = ctx.context_manager {
        let _ = cm.update_context(ctx.job_id, |c| c.note_activity()).await;
    }

    // CQ-4: canonical audit trail — the call itself first (input scrubbed
    // per DD-7), then exactly one result row for every outcome below.
    record_tool_use(ctx, &call).await;

    // Deny-by-default capability gate (exact names only — no wildcard).
    if !tool_name_allowed(ctx.allowlist, &call.name) {
        let reason = format!(
            "tool '{}' is not in worker '{}' tool_allowlist (deny-by-default)",
            call.name, ctx.worker_name
        );
        return deny_tool_call(ctx, &call, reason).await;
    }

    let Some(proxy) = ctx.proxy else {
        return fail_tool_call(
            ctx,
            &call,
            "tool proxy is not configured on this daemon".to_string(),
        )
        .await;
    };

    match preflight_gates(ctx, proxy, &call).await {
        Ok(prepared) => execute_proxied_call(ctx, proxy, &call, prepared, cancel_rx).await,
        Err(reply) => reply,
    }
}

/// Frame-level rejections, before the call enters the audit trail as a
/// `tool_use`: job binding (CQ-7) and identifier validation (CQ-3). Each
/// rejected frame still gets exactly one canonical `tool_result` event row
/// (CQ-4). Returns `None` when the frame may proceed. The per-job call cap
/// is NOT here — it is enforced by the read loop before dispatch so that
/// rejected frames count too (MR !1521 DD-5).
async fn frame_binding_rejection(
    ctx: &ToolCallCtx<'_>,
    call: &ToolCallPayload,
) -> Option<Envelope> {
    // CQ-7: bind the frame to this connection's job. `task_id` is required
    // and must match — a leftover worker process on a pooled socket must not
    // run calls in the next job's scope.
    let job_id_str = ctx.job_id.to_string();
    if call.task_id.as_deref() != Some(job_id_str.as_str()) {
        record_tool_result(
            ctx.store,
            ctx.job_id,
            "unknown",
            false,
            "tool_call rejected: task_id missing or mismatched",
            ctx.granted_redactor,
        )
        .await;
        return Some(tool_result_envelope(
            &call.call_id,
            "error",
            String::new(),
            Some(format!(
                "task_id must equal this connection's job id ({job_id_str})"
            )),
        ));
    }

    // CQ-3: validate worker-controlled identifiers before they are persisted
    // or logged (raw newlines would forge log lines / poison event rows).
    if !is_valid_frame_ident(&call.call_id, MAX_CALL_ID_BYTES) {
        record_tool_result(
            ctx.store,
            ctx.job_id,
            "unknown",
            false,
            "tool_call rejected: invalid call_id",
            ctx.granted_redactor,
        )
        .await;
        return Some(tool_result_envelope(
            "",
            "error",
            String::new(),
            Some("invalid call_id".to_string()),
        ));
    }
    if !is_valid_frame_ident(&call.name, MAX_TOOL_NAME_BYTES) {
        record_tool_result(
            ctx.store,
            ctx.job_id,
            "unknown",
            false,
            "tool_call rejected: invalid tool name",
            ctx.granted_redactor,
        )
        .await;
        return Some(tool_result_envelope(
            &call.call_id,
            "error",
            String::new(),
            Some("invalid tool name".to_string()),
        ));
    }

    None
}

/// MR !1521 DD-7: denial/failure reasons can embed hook-supplied text or
/// subsystem errors (context-manager or store error strings, hook rejection
/// reasons). They pass through the same `sanitize_tool_output` pipeline as
/// tool output (size cap + LeakDetector redact/block + policy) before
/// reaching the worker or job_events. Without a wired proxy there is no
/// sanitizer; the text is still rendered control-safe for logs.
fn sanitize_proxy_text(ctx: &ToolCallCtx<'_>, tool_name: &str, text: String) -> String {
    match ctx.proxy {
        Some(proxy) => proxy.safety.sanitize_tool_output(tool_name, &text).content,
        None => log_safe(&text, 500),
    }
}

/// Record a denied call and build its reply (status "denied": policy forbids
/// the tool for this worker, regardless of the invocation's validity).
async fn deny_tool_call(ctx: &ToolCallCtx<'_>, call: &ToolCallPayload, reason: String) -> Envelope {
    let reason = sanitize_proxy_text(ctx, &call.name, reason);
    tracing::warn!(
        worker = ctx.worker_name,
        tool = %call.name,
        %reason,
        "Denied proxied tool call"
    );
    record_tool_result(
        ctx.store,
        ctx.job_id,
        &call.name,
        false,
        &reason,
        ctx.granted_redactor,
    )
    .await;
    tool_result_envelope(&call.call_id, "denied", String::new(), Some(reason))
}

/// Record a failed call and build its reply (status "error": the invocation
/// itself could not be carried out).
async fn fail_tool_call(ctx: &ToolCallCtx<'_>, call: &ToolCallPayload, reason: String) -> Envelope {
    let reason = sanitize_proxy_text(ctx, &call.name, reason);
    record_tool_result(
        ctx.store,
        ctx.job_id,
        &call.name,
        false,
        &reason,
        ctx.granted_redactor,
    )
    .await;
    tool_result_envelope(&call.call_id, "error", String::new(), Some(reason))
}

/// A call that passed every preflight gate: the real job context, the
/// resolved (alias-aware) tool name, the vetted tool instance itself, and
/// the normalized, possibly hook-modified parameters.
struct PreparedCall {
    job_ctx: JobContext,
    resolved_name: String,
    tool: Arc<dyn Tool>,
    params: serde_json::Value,
}

/// Run every preflight gate the repo's other autonomous paths enforce
/// (MR !1506 review CQ-1): real job context, user-scoped tool resolution,
/// autonomous hard gates, persisted `Disabled` permission, the memory-write
/// destination policy, per-tool rate limit, and `BeforeToolCall` hooks.
/// Returns the prepared call or the reply to send back.
async fn preflight_gates(
    ctx: &ToolCallCtx<'_>,
    proxy: &ToolProxy,
    call: &ToolCallPayload,
) -> Result<PreparedCall, Envelope> {
    // Real job context (CQ-6): a fabricated `InProgress` context would run
    // calls for cancelled/terminal jobs.
    let job_ctx = match load_job_context(ctx, call).await {
        Ok(c) => c,
        Err(reason) => return Err(fail_tool_call(ctx, call, reason).await),
    };
    if job_ctx.state.is_terminal() {
        return Err(fail_tool_call(
            ctx,
            call,
            format!(
                "job {} is {:?}; no new tool calls",
                ctx.job_id, job_ctx.state
            ),
        )
        .await);
    }

    // User-scoped resolution (CQ-6): alias handling plus visibility —
    // another user's MCP/extension tools are NotFound, not leaked.
    let Some((resolved_name, tool)) = proxy
        .tools
        .get_resolved_for_user(&call.name, &job_ctx.user_id)
        .await
    else {
        return Err(
            fail_tool_call(ctx, call, format!("tool '{}' is not registered", call.name)).await,
        );
    };

    let params = prepare_tool_params(tool.as_ref(), &call.arguments);

    // Proxy capability gate (MR !1521 DD-4, MR !1533 DP-2): only the WI#324
    // phase-1 set may execute for an untrusted container, and the hard
    // denylist is re-checked as defense in depth. Enforced at runtime on the
    // resolved name as well as at allowlist load so a registry-side alias or
    // a later-registered tool under an excluded name cannot slip through.
    if !is_proxy_callable(&resolved_name) {
        return Err(deny_tool_call(
            ctx,
            call,
            format!(
                "tool '{resolved_name}' is outside the proxied-path phase-1 capability set (or hard-denied); only the WI#324 phase-1 tools are worker-callable"
            ),
        )
        .await);
    }

    // Autonomous hard gates (CQ-1): the allowlist acts as the approval
    // grant, but the hard exclusions still hold — per-tool autonomous
    // opt-outs and the AUTONOMOUS_TOOL_DENYLIST (routine_*, event_emit,
    // create_job, job_prompt, restart, tool_*, skill_*, secret_list,
    // secret_delete, ssh, ssh_git). Note: the seeded `AskEachTime`
    // permission default is NOT an approval prompt on this path (a worker
    // cannot answer prompts) — the operator's allowlist entry IS the grant;
    // only a persisted `Disabled` still blocks (checked below). The requested
    // name already passed the exact worker grant in handle_tool_call; bind
    // that grant to this user-visible resolution, including legacy GitLab.
    let requirement = tool.requires_approval(&params);
    let approval = Some(ApprovalContext::autonomous_with_tools([
        resolved_name.clone()
    ]));
    if !tool.allows_autonomous_execution()
        || ApprovalContext::is_blocked_or_default(&approval, &resolved_name, requirement)
    {
        return Err(deny_tool_call(
            ctx,
            call,
            crate::tools::autonomous_unavailable_message(&resolved_name, &job_ctx.user_id),
        )
        .await);
    }

    // Persisted `Disabled` permission (CQ-1): a user who disabled a tool
    // must not have it executed by a worker. Fails closed on read errors.
    if let Some(reason) =
        persisted_disabled_reason(ctx.store, &proxy.tools, &resolved_name, &job_ctx.user_id).await
    {
        return Err(deny_tool_call(ctx, call, reason).await);
    }

    // Untrusted workers cannot plant engine state, persistent system prompts,
    // or write into an explicitly selected memory layer (MR !1540 DX-2).
    if let Some(reason) = proxy_memory_write_guard_reason(&resolved_name, &params, &job_ctx) {
        return Err(deny_tool_call(ctx, call, reason).await);
    }

    // Per-tool rate limit keyed on the job's user (CQ-3).
    if let Some(reason) =
        rate_limit_reason(proxy, &resolved_name, tool.as_ref(), &job_ctx.user_id).await
    {
        return Err(fail_tool_call(ctx, call, reason).await);
    }

    // BeforeToolCall hooks (CQ-1): operator policy may reject or rewrite.
    match run_before_tool_hooks(proxy, &resolved_name, tool.as_ref(), params, &job_ctx).await {
        Ok(params) => Ok(PreparedCall {
            job_ctx,
            resolved_name,
            tool,
            params,
        }),
        Err(reason) => Err(deny_tool_call(ctx, call, reason).await),
    }
}

/// Load the real job context (MR !1506 review CQ-1/CQ-6). With a context
/// manager wired this is authoritative — a missing context fails closed.
/// Harnesses without a context manager fall back to the connection's scope
/// (user_id from the host-side `TaskContext`, state `InProgress`).
async fn load_job_context(
    ctx: &ToolCallCtx<'_>,
    call: &ToolCallPayload,
) -> Result<JobContext, String> {
    match ctx.context_manager {
        Some(cm) => cm
            .get_context(ctx.job_id)
            .await
            .map_err(|e| format!("job context unavailable: {e}")),
        None => {
            let mut job_ctx = JobContext::with_user(
                ctx.user_id,
                format!("external worker '{}' proxied tool call", ctx.worker_name),
                format!("proxied '{}' call (call_id={})", call.name, call.call_id),
            );
            job_ctx.job_id = ctx.job_id;
            job_ctx.state = JobState::InProgress;
            Ok(job_ctx)
        }
    }
}

/// Persisted `Disabled` check against the settings store (MR !1506 review
/// CQ-1), mirroring the engine v2 gate. `None` store = no persisted state to
/// check (harness). Returns the denial reason when the tool may not run.
async fn persisted_disabled_reason(
    store: Option<&Arc<dyn Database>>,
    tools: &Arc<ToolRegistry>,
    name: &str,
    user_id: &str,
) -> Option<String> {
    let store = store?;
    let alias_conflict = matches!(name, "gitlab_tool" | "gitlab-tool")
        && gitlab_permission_alias_conflict(tools).await;
    let mut keys = if alias_conflict {
        vec![format!("tool_permissions.{name}")]
    } else {
        permission_setting_keys(name)
    };
    if let Some(alias) = crate::extensions::naming::legacy_extension_alias(name)
        && !matches!(name, "gitlab_tool" | "gitlab-tool")
    {
        keys.push(format!("tool_permissions.{alias}"));
    }
    for key in keys {
        match store.get_setting(user_id, &key).await {
            Ok(Some(value)) => {
                let state: Option<PermissionState> = serde_json::from_value(value).ok();
                return (state == Some(PermissionState::Disabled)).then(|| {
                    format!("tool '{name}' is disabled for this user in tool permissions")
                });
            }
            Ok(None) => {}
            Err(error) => {
                // Fail closed: an unreadable store may be hiding a persisted
                // `disabled` (mirrors the WI#308 mission gate).
                return Some(format!("tool permissions could not be read: {error}"));
            }
        }
    }
    None
}

/// Confine proxied memory writes to non-prompt, non-engine documents in the
/// default owner scope. Resolve aliases/defaults exactly as MemoryWriteTool
/// does, then use the workspace's prompt classification on normalized paths.
fn proxy_memory_write_guard_reason(
    name: &str,
    params: &serde_json::Value,
    job_ctx: &JobContext,
) -> Option<String> {
    if name != "memory_write" {
        return None;
    }
    if params.get("layer").is_some() {
        return Some("proxied memory_write may not select a memory layer".to_string());
    }
    let target = params
        .get("target")
        .and_then(|v| v.as_str())
        .unwrap_or("daily_log");
    let tz = crate::timezone::parse_timezone(&job_ctx.user_timezone).unwrap_or(chrono_tz::Tz::UTC);
    let path = normalize_path(&resolve_memory_write_target(target, tz));
    if is_engine_internal_path(&path) {
        return Some(
            "proxied memory_write may not write engine-internal paths (engine/**) (WI#322)"
                .to_string(),
        );
    }
    is_system_prompt_file(&path)
        .then(|| "proxied memory_write may not write system-prompt files".to_string())
}

/// Per-tool rate limit, keyed on the job's user (MR !1506 review CQ-3): the
/// limiter the in-process paths consult applies to proxied calls too.
async fn rate_limit_reason(
    proxy: &ToolProxy,
    name: &str,
    tool: &dyn Tool,
    user_id: &str,
) -> Option<String> {
    let config = tool.rate_limit_config()?;
    match proxy
        .tools
        .rate_limiter()
        .check_and_record(user_id, name, &config)
        .await
    {
        RateLimitResult::Limited { retry_after, .. } => Some(format!(
            "tool '{name}' rate limit exceeded; retry after {retry_after:?}"
        )),
        RateLimitResult::Allowed { .. } => None,
    }
}

/// Run `BeforeToolCall` hooks with redacted params (CQ-1): operator hook
/// policy applies to proxied calls exactly as to job/routine calls. Hook
/// modifications are re-normalized before use.
async fn run_before_tool_hooks(
    proxy: &ToolProxy,
    name: &str,
    tool: &dyn Tool,
    params: serde_json::Value,
    job_ctx: &JobContext,
) -> Result<serde_json::Value, String> {
    let hook_params = redact_params(&params, tool.sensitive_params());
    let event = HookEvent::ToolCall {
        tool_name: name.to_string(),
        parameters: hook_params,
        user_id: job_ctx.user_id.clone(),
        context: format!("job:{}", job_ctx.job_id),
    };
    match proxy.hooks.run(&event).await {
        Err(HookError::Rejected { reason }) => Err(format!(
            "Blocked by hook: {reason}. This call cannot succeed unchanged; choose an allowed tool or parameters, or ask the user/operator to change policy."
        )),
        Err(err) => Err(format!(
            "Blocked by hook failure mode: {err}. This call cannot succeed unchanged; choose an allowed tool or parameters, or ask the user/operator to repair the hook policy."
        )),
        Ok(HookOutcome::Continue {
            modified: Some(new_params),
        }) => match serde_json::from_str(&new_params) {
            Ok(parsed) => Ok(prepare_tool_params(tool, &parsed)),
            Err(e) => {
                tracing::warn!(
                    tool = %name,
                    "Hook returned non-JSON modification for ToolCall, ignoring: {}",
                    log_safe(&e.to_string(), 200)
                );
                Ok(params)
            }
        },
        _ => Ok(params),
    }
}

/// Execute a prepared call and build the sanitized reply (MR !1506 review
/// CQ-2): output and error text pass through `sanitize_tool_output` (size
/// cap + LeakDetector + policy) before they are sent to the worker or
/// persisted. Execution runs the exact `Arc<dyn Tool>` instance the
/// preflight gates vetted (MR !1521 DD-8) — there is no second registry
/// lookup between the gates and execution, so a registry swap in that window
/// cannot substitute an unvetted instance — and the call races the job's
/// cancel watch (CQ-8) so a cancel is never queued behind a long tool
/// timeout.
async fn execute_proxied_call(
    ctx: &ToolCallCtx<'_>,
    proxy: &ToolProxy,
    call: &ToolCallPayload,
    prepared: PreparedCall,
    cancel_rx: &watch::Receiver<Option<CancelReason>>,
) -> Envelope {
    // Hooks may rewrite params after preflight; enforce the same destination
    // policy on the final arguments before executing the vetted instance.
    if let Some(reason) = proxy_memory_write_guard_reason(
        &prepared.resolved_name,
        &prepared.params,
        &prepared.job_ctx,
    ) {
        return deny_tool_call(ctx, call, reason).await;
    }
    // Same validator the shared pipeline runs, against the hook-final
    // parameters.
    let validation = proxy
        .safety
        .validator()
        .validate_tool_params(&prepared.params);
    if !validation.is_valid {
        let details = validation
            .errors
            .iter()
            .map(|e| format!("{}: {}", e.field, e.message))
            .collect::<Vec<_>>()
            .join("; ");
        return fail_tool_call(ctx, call, format!("Invalid tool parameters: {details}")).await;
    }

    let started = tokio::time::Instant::now();
    let tool_timeout = prepared.tool.execution_timeout();
    let mut cancel_watch = cancel_rx.clone();
    let execution = crate::tools::execute::execute_timed_tool(
        &proxy.tools,
        prepared.tool.as_ref(),
        prepared.params,
        &prepared.job_ctx,
        tool_timeout,
    );
    tokio::pin!(execution);
    let result = tokio::select! {
        res = &mut execution => Ok(res),
        _ = wait_for_cancellation(&mut cancel_watch) => Err("job cancelled".to_string()),
    };
    let elapsed_ms = started.elapsed().as_millis() as u64;

    let (status, output, error) = match result {
        Ok((Ok(Ok(tool_output)), _)) => {
            // Worker tool calls are text only: note any images returned.
            let tool_output = crate::tools::execute::into_text_only(tool_output);
            let serialized = match serde_json::to_string_pretty(&tool_output.result) {
                Ok(s) => s,
                Err(e) => format!("\"<result serialization failed: {e}>\""),
            };
            let sanitized = proxy
                .safety
                .sanitize_tool_output(&prepared.resolved_name, &serialized);
            ("success", sanitized.content, None)
        }
        Ok((Ok(Err(e)), _)) => {
            let sanitized = proxy
                .safety
                .sanitize_tool_output(&prepared.resolved_name, &format!("Error: {e}"));
            ("error", String::new(), Some(sanitized.content))
        }
        Ok((Err(_elapsed), _)) => (
            "error",
            String::new(),
            Some(format!(
                "tool '{}' timed out after {}s",
                prepared.resolved_name,
                tool_timeout.as_secs()
            )),
        ),
        Err(reason) => ("error", String::new(), Some(reason)),
    };
    tracing::info!(
        worker = ctx.worker_name,
        tool = %prepared.resolved_name,
        status,
        elapsed_ms,
        output_bytes = output.len(),
        "Proxied tool call completed"
    );
    record_tool_result(
        ctx.store,
        ctx.job_id,
        &prepared.resolved_name,
        status == "success",
        error.as_deref().unwrap_or(&output),
        ctx.granted_redactor,
    )
    .await;

    tool_result_envelope(&call.call_id, status, output, error)
}

/// A `tool_catalog` reply carrying an error instead of a tool list (the
/// reply type stays `tool_catalog` so the worker's read loop is not stuck
/// waiting on a shape it does not know).
fn tool_catalog_error(message: &str) -> Envelope {
    Envelope::new(
        "tool_catalog",
        serde_json::json!({ "tools": [], "error": message }),
    )
}

/// Build the `tool_catalog` reply for a worker `tool_list` request: the
/// definitions of exactly the tools this worker could actually call —
/// allowlisted, visible to the job's user, inside the phase-1 capability set
/// and not hard-denied (MR !1533 DP-6a: the catalog applies the same
/// `is_proxy_callable` predicate as dispatch), and not excluded by the
/// autonomous hard gates (MR !1506 review CQ-6) — so a worker-side MCP
/// bridge exposes a truthful `tools/list`.
async fn build_tool_catalog(
    proxy: Option<&ToolProxy>,
    allowlist: &[String],
    user_id: &str,
) -> Envelope {
    let mut tools: Vec<ToolCatalogEntry> = Vec::new();
    if let Some(p) = proxy {
        let mut seen = std::collections::HashSet::new();
        for name in allowlist {
            if !is_proxy_callable(name) {
                continue;
            }
            let Some((resolved, tool)) = p.tools.get_resolved_for_user(name, user_id).await else {
                continue;
            };
            if !seen.insert(resolved.clone()) {
                continue;
            }
            if !is_proxy_callable(&resolved) {
                continue;
            }
            let approval = Some(ApprovalContext::autonomous_with_tools([resolved.clone()]));
            let requirement = tool.requires_approval(&serde_json::Value::Null);
            if tool.allows_autonomous_execution()
                && !ApprovalContext::is_blocked_or_default(&approval, &resolved, requirement)
            {
                tools.push(ToolCatalogEntry {
                    // Advertise the granted spelling so a bridge can call
                    // the catalog entry even when the registry uses an alias.
                    name: name.clone(),
                    description: proxied_catalog_description(&resolved, tool.description())
                        .to_string(),
                    parameters: proxied_catalog_schema(&resolved, tool.parameters_schema()),
                });
            }
        }
        tools.sort_unstable_by(|a, b| a.name.cmp(&b.name));
    }
    Envelope::new("tool_catalog", serde_json::json!({ "tools": tools }))
}

/// MR !1561 EV-2: the catalog description must not advertise calls the
/// proxy boundary always denies. The memory_write tool's own description
/// names the 'memory'/'daily_log'/'heartbeat'/'bootstrap' layer shortcuts,
/// which the DX-2 guard rejects on this surface — the proxied description
/// names only explicit workspace paths.
fn proxied_catalog_description<'a>(resolved_name: &str, original: &'a str) -> &'a str {
    if resolved_name != "memory_write" {
        return original;
    }
    "Write to persistent memory in the tenant workspace at an explicit path \
     (target is REQUIRED on this surface, e.g. 'notes/today.md' or \
     'projects/alpha/notes.md'). The named shortcuts ('memory', 'daily_log', \
     'heartbeat', 'bootstrap'), identity/config files, lorebooks, daily logs \
     and 'engine/**' paths are denied by the proxy boundary. \
     Never pass absolute filesystem paths like '/Users/...' or 'C:\\...'."
}

/// MR !1549 EF-4: the catalog must advertise the schema the proxy boundary
/// actually accepts. The DX-2 guard denies any explicit `layer`, and an
/// omitted `target` resolves to `daily_log`, which the prompt-file
/// classification rejects — so the tool's own schema (layer accepted, target
/// defaulting to daily_log) would advertise calls that are always denied.
/// The proxied memory_write schema drops `layer` (and the layer-only
/// `force`), makes `target` required, and describes the allowed paths.
fn proxied_catalog_schema(resolved_name: &str, original: serde_json::Value) -> serde_json::Value {
    if resolved_name != "memory_write" {
        return original;
    }
    serde_json::json!({
        "type": "object",
        "properties": {
            "content": {
                "type": "string",
                "description": "The content to write to memory. Be concise but include relevant context."
            },
            "target": {
                "type": "string",
                "description": "Workspace-memory path to write, e.g. 'notes/today.md' or 'projects/alpha/notes.md'. REQUIRED on this surface: there is no default — the named shortcuts ('memory', 'daily_log', 'heartbeat', 'bootstrap'), identity/config files, lorebooks, daily logs and 'engine/**' paths are all denied by the proxy boundary."
            },
            "append": {
                "type": "boolean",
                "description": "If true, append to existing content; if false, replace it. Replacement is NOT recoverable on this surface: the backups/<path>.bak shadow copy is kept only for prompt-visible files, which the proxy boundary denies. Always use false for JSON documents — appending corrupts them.",
                "default": true
            }
        },
        "required": ["content", "target"]
    })
}

/// Marker prefix workers use for synthetic keep-alive progress (WI#263).
///
/// These frames prove executor liveness, not CLI output. They stay out of the
/// genuine-evidence stamp but feed the separate external heartbeat stamp.
const WORKER_HEARTBEAT_PREFIX: &str = "[worker] ";

/// Whether a streamed progress delta is genuine worker output rather than a
/// synthetic heartbeat (WI#263).
fn is_genuine_progress(delta: &str) -> bool {
    !delta.trim_start().starts_with(WORKER_HEARTBEAT_PREFIX)
}

/// Route a real external-worker progress frame to the two idle stamps.
/// The production read loop and its regression tests share this exact path.
fn record_external_progress_at(
    ctx: &mut JobContext,
    delta: &str,
    observed_at: chrono::DateTime<Utc>,
) {
    if is_genuine_progress(delta) {
        ctx.note_activity_at(observed_at);
    } else {
        ctx.note_worker_heartbeat_at(observed_at);
    }
}

/// Structural shape of the synthetic keep-alive sentence every in-tree
/// executor emits on its progress timer — kimi says "… for Kimi Code response
/// …", opencode/opencode2 say "… for OpenCode/model response …", all sharing
/// the same `"[worker] Still waiting for …; task remains active."` frame.
/// Matching the shape (rather than the bare `[worker] ` prefix) keeps genuine
/// worker log lines such as `[worker] initialized` and the opencode
/// executors' `[worker] Transient provider failure; retrying …` diagnostics
/// intact (WI#267 / !1235 / !1237 finding 1).
const WORKER_HEARTBEAT_LINE_PREFIX: &str = "[worker] Still waiting for ";
const WORKER_HEARTBEAT_LINE_SUFFIX: &str = "; task remains active.";

/// Whether a single output line is a synthetic executor keep-alive (WI#267).
///
/// The bare `[worker] ` prefix is too broad for evidence cleanup — workers
/// legitimately emit `[worker] initialized`-style logs and transient-failure
/// retry notices — so the full known heartbeat shape is matched instead.
fn is_heartbeat_line(line: &str) -> bool {
    let trimmed = line.trim();
    trimmed.starts_with(WORKER_HEARTBEAT_LINE_PREFIX)
        && trimmed.ends_with(WORKER_HEARTBEAT_LINE_SUFFIX)
}

/// Whether a streamed progress *frame* carries only synthetic keep-alive
/// content (WI#267 / !1237 finding 1 / !1239 finding 1).
///
/// The read loop's evidence gate needs a frame-level predicate: a delta that
/// is entirely heartbeat lines contributes nothing genuine to
/// `accumulated_output`, while a delta mixing genuine content with keep-alive
/// lines keeps its genuine part. This is deliberately narrower than
/// [`is_genuine_progress`]: that broad-prefix predicate drives the idle
/// baseline (any `[worker] ` frame may not prove CLI liveness), but it must
/// not gate the evidence buffer or it would also discard the opencode
/// executors' `[worker] Transient provider failure; retrying …` diagnostics,
/// which are real evidence of what the worker was doing when it timed out.
///
/// At least one actual heartbeat line is required before a frame counts as
/// heartbeat-only (!1239 finding 1): the opencode2 executor forwards raw,
/// untrimmed `session.text.delta` strings, so whitespace-only frames (`" "`,
/// `"\n"`) are genuine stream separators between real content. Treating them
/// as heartbeat-only collapsed `["alpha", " ", "beta", "\n", "gamma"]` into
/// `"alphabetagamma"`, corrupting timeout evidence instead of preserving it.
fn is_heartbeat_only_frame(delta: &str) -> bool {
    let mut saw_heartbeat = false;
    delta.lines().all(|line| {
        let trimmed = line.trim();
        if is_heartbeat_line(trimmed) {
            saw_heartbeat = true;
            true
        } else {
            // Whitespace-only lines are neutral — they carry no keep-alive
            // signal and must not, on their own, mark the frame heartbeat-only.
            trimmed.is_empty()
        }
    }) && saw_heartbeat
}

/// Remove synthetic worker-heartbeat lines from a worker-supplied output
/// buffer (WI#267).
///
/// The daemon's own read loop already keeps heartbeats out of the streamed
/// evidence buffer, but a `task_result.output` comes from the worker and may
/// fold its keep-alives in (e.g. an executor that concatenates every emitted
/// progress frame). Timeout evidence must only ever contain genuine output,
/// so heartbeat lines are dropped here before the buffer is treated as
/// recovered work.
fn strip_worker_heartbeats(output: &str) -> String {
    let mut stripped = String::with_capacity(output.len());
    for line in output.split_inclusive('\n') {
        if is_heartbeat_line(line) {
            continue;
        }
        stripped.push_str(line);
    }
    stripped.trim().to_string()
}

/// Build the persisted result message for a worker-reported timeout (WI#263).
///
/// The worker's `task_result.output` carries whatever the CLI streamed before
/// wedging (e.g. the kimi silence watchdog). Appending it to the persisted
/// result keeps the investigation readable from `job_events` / the job record
/// even though the job resolves as `timed_out`; an error string alone would
/// discard the work.
fn timed_out_result_message(error: Option<&str>, output: &str) -> String {
    let reason = error.unwrap_or("External worker timed out");
    if output.trim().is_empty() {
        reason.to_string()
    } else {
        format!("{reason}\n\nPartial output:\n{output}")
    }
}

/// Cap on the streamed-output snapshot persisted when an external worker task
/// times out (WI#263). Evidence beyond this is already persisted event-by-event
/// via `persist_event`; the snapshot is the tail an operator reads first.
const TIMEOUT_EVIDENCE_SNAPSHOT_BYTES: usize = 16_384;

/// Arm a value redactor from the credential grants handed to an external task
/// (WI#702).
///
/// External lanes receive `create_job` grants inline as
/// [`TaskContext::environment`] — kimi spreads them into the child env and
/// pebble merges them into an already-cleared env — so the decrypted values
/// are already in hand at dispatch. No token-store entry or pull endpoint is
/// involved, which is why the harness/ACP redactor cannot reach these lanes.
///
/// An empty map, or values all below the 8-byte minimum, yields `None` so a
/// task without grants pays no scan and no allocation per frame.
fn granted_value_redactor(environment: &HashMap<String, String>) -> Option<SecretValueRedactor> {
    if environment.is_empty() {
        return None;
    }
    let mut redactor = SecretValueRedactor::default();
    redactor.add_values(environment.values().map(String::as_str));
    redactor.is_armed().then_some(redactor)
}

/// Scrub granted credential values out of worker-supplied text before it
/// reaches an event, a stream consumer, or the job context (WI#702).
///
/// `None` is the no-grants fast path: the original text is borrowed.
fn scrub_granted<'a>(redactor: Option<&SecretValueRedactor>, text: &'a str) -> Cow<'a, str> {
    match redactor {
        Some(redactor) => Cow::Owned(redactor.scrub(text)),
        None => Cow::Borrowed(text),
    }
}

/// Scrub a worker result before any of its text is persisted, emitted, or
/// returned to the parent agent (WI#702). A grant value could reach `output`
/// or `error` directly — a task that echoes its environment, or a worker
/// that folds streamed deltas into its terminal message.
fn scrub_task_result(
    result: ExternalTaskResult,
    redactor: Option<&SecretValueRedactor>,
) -> ExternalTaskResult {
    let Some(redactor) = redactor else {
        return result;
    };
    ExternalTaskResult {
        output: redactor.scrub(&result.output),
        error: result.error.as_deref().map(|error| redactor.scrub(error)),
        ..result
    }
}

/// Scrub worker-influenced failure text at the blocking dispatch boundary so
/// `execute_task` never returns a granted value to `create_job` (WI#711).
/// Preserve the error variant for callers that distinguish connection and
/// protocol failures.
fn scrub_external_task_error(
    error: OrchestratorError,
    redactor: Option<&SecretValueRedactor>,
) -> OrchestratorError {
    let Some(redactor) = redactor else {
        return error;
    };
    match error {
        OrchestratorError::ExternalWorkerConnectionFailed {
            worker_name,
            reason,
        } => OrchestratorError::ExternalWorkerConnectionFailed {
            worker_name,
            reason: redactor.scrub(&reason),
        },
        OrchestratorError::ExternalWorkerProtocolError {
            worker_name,
            reason,
        } => OrchestratorError::ExternalWorkerProtocolError {
            worker_name,
            reason: redactor.scrub(&reason),
        },
        other => other,
    }
}

/// Preserve a partial-evidence snapshot when an external worker task times out
/// (WI#263).
///
/// Real investigations routinely exceed the task deadline at the final
/// report-composition step; until now the streamed evidence was dropped with
/// the connection and the report was unrecoverable. Store the output tail in
/// `JobContext.metadata["partial_output"]` (bounded) and persist an explicit
/// event so the work is visible from `job_events` / `job_status` even though
/// the job resolves as TimedOut. Applies to both the daemon-deadline path and
/// worker-reported timeouts (the kimi silence watchdog), for wait=true and
/// wait=false callers alike.
///
/// Any **nonempty** genuine output is preserved (WI#263 review finding): a
/// short streamed investigation is still real evidence, and dropping it under
/// an arbitrary size floor left `job_status.partial_output` null exactly when
/// the recovery path was needed most.
///
/// The caller's buffer is already value-redacted (WI#702): progress deltas are
/// scrubbed at ingest and a worker result is scrubbed before the result is
/// built, so both the `partial_output` metadata snapshot and the persisted
/// event inherit scrubbed text.
async fn preserve_timeout_evidence(
    job_id: Uuid,
    worker_name: &str,
    accumulated_output: &str,
    context_manager: Option<&Arc<ContextManager>>,
    store: Option<&Arc<dyn Database>>,
) {
    let trimmed = accumulated_output.trim();
    if trimmed.is_empty() {
        // Nothing genuine streamed — nothing to preserve.
        return;
    }

    let snapshot: String = if trimmed.len() <= TIMEOUT_EVIDENCE_SNAPSHOT_BYTES {
        trimmed.to_string()
    } else {
        let start = floor_char_boundary(trimmed, trimmed.len() - TIMEOUT_EVIDENCE_SNAPSHOT_BYTES);
        trimmed[start..].to_string()
    };

    if let Some(cm) = context_manager {
        let stored = cm
            .update_context(job_id, |ctx| {
                if !ctx.metadata.is_object() {
                    ctx.metadata = serde_json::json!({});
                }
                ctx.metadata["partial_output"] = serde_json::Value::String(snapshot.clone());
            })
            .await;
        if stored.is_err() {
            tracing::warn!(%job_id, "Failed to store partial output in job context");
        }
    }

    persist_event(
        store,
        job_id,
        "partial_output",
        &format!(
            "[worker {worker_name} timed out after streaming {total} bytes; tail preserved]\n{snapshot}",
            total = accumulated_output.len(),
        ),
    )
    .await;
}

/// UTF-8-safe floor of a char boundary, mirroring `str::floor_char_boundary`
/// (still unstable on our MSRV).
fn floor_char_boundary(s: &str, index: usize) -> usize {
    if index >= s.len() {
        return s.len();
    }
    let mut i = index;
    while i > 0 && !s.is_char_boundary(i) {
        i -= 1;
    }
    i
}

async fn record_external_task_error(
    job_id: Uuid,
    worker_name: &str,
    error: &OrchestratorError,
    event_tx: Option<&broadcast::Sender<(Uuid, String, SseEvent)>>,
    context_manager: Option<&Arc<ContextManager>>,
    store: Option<&Arc<dyn Database>>,
    granted_redactor: Option<&SecretValueRedactor>,
) {
    // WI#702: a protocol-error reason can embed worker-supplied text, and an
    // external lane's granted values live in the worker's child env — scrub
    // before the reason reaches the log, context, event, or DB row.
    let reason = scrub_granted(granted_redactor, &error.to_string()).into_owned();
    // WI#464 (note #11332): the blocking (wait=true) dispatch path had no
    // tracing on final connect failure, so a dead worker was invisible in
    // daemon.log until an operator noticed the failed job.  This function is
    // the single shared failure record for both the blocking and spawned
    // paths, so the ERROR line lives here and both paths emit it exactly once.
    tracing::error!(
        "External worker '{}' job {} failed: {}",
        worker_name,
        job_id,
        reason
    );
    let status = if matches!(error, OrchestratorError::ExternalWorkerTimeout { .. }) {
        "timed_out"
    } else {
        "failed"
    };
    let mut user_id = String::new();

    if let Some(cm) = context_manager {
        if let Ok(context) = cm.get_context(job_id).await {
            user_id = context.user_id;
        }
        let _ = cm
            .update_context(job_id, |ctx| {
                ctx.transition_to(JobState::Failed, Some(reason.clone()))
            })
            .await;
    }

    let event_id =
        persist_result_event(store, job_id, status, false, &format!("{status}: {reason}")).await;
    emit_event(
        event_tx,
        job_id,
        &user_id,
        SseEvent::JobResult {
            event_id: Some(event_id),
            job_id: job_id.to_string(),
            status: status.to_string(),
            // WI#1214: this path only runs for a failed external task.
            success: Some(false),
            session_id: None,
            fallback_deliverable: None,
        },
    );

    if let Some(db) = store {
        let _ = db
            .update_sandbox_job_status(
                job_id,
                status,
                Some(false),
                Some(&reason),
                None,
                Some(Utc::now()),
            )
            .await;
    }
}

async fn record_external_task_cancelled(
    job_id: Uuid,
    user_id: &str,
    event_tx: Option<&broadcast::Sender<(Uuid, String, SseEvent)>>,
    context_manager: Option<&Arc<ContextManager>>,
    store: Option<&Arc<dyn Database>>,
    reason: &str,
    granted_redactor: Option<&SecretValueRedactor>,
) {
    // WI#702: scrub the worker-influenced reason before any persistence.
    let reason = scrub_granted(granted_redactor, reason);
    if let Some(context_manager) = context_manager {
        let _ = context_manager
            .update_context(job_id, |context| {
                if context.state == JobState::Cancelled {
                    Ok(())
                } else {
                    context.transition_to(JobState::Cancelled, Some(reason.to_string()))
                }
            })
            .await;
    }
    let event_id = persist_result_event(store, job_id, "cancelled", false, reason.as_ref()).await;
    emit_event(
        event_tx,
        job_id,
        user_id,
        SseEvent::JobResult {
            event_id: Some(event_id),
            job_id: job_id.to_string(),
            status: "cancelled".to_string(),
            // WI#1214: a cancelled task is an unsuccessful outcome.
            success: Some(false),
            session_id: None,
            fallback_deliverable: None,
        },
    );
    if let Some(store) = store {
        let _ = store
            .update_sandbox_job_status(
                job_id,
                "cancelled",
                Some(false),
                Some(reason.as_ref()),
                None,
                Some(Utc::now()),
            )
            .await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::LoadBalanceStrategy;
    use lunarwing_common::PromptContextRole;
    use tracing_test::traced_test;

    #[test]
    fn tool_allowlist_gate_is_deny_by_default() {
        // WI#324 + MR !1506 review (CQ-1): empty allowlist rejects
        // everything; exact names opt in; non-matching names stay rejected.
        // There is no "*" wildcard — it was a full tenant-admin grant.
        let empty: &[String] = &[];
        assert!(!tool_name_allowed(empty, "memory_read"));

        let named: Vec<String> = vec!["memory_read".to_string(), "knowledge_search".to_string()];
        assert!(tool_name_allowed(&named, "memory_read"));
        assert!(tool_name_allowed(&named, "knowledge_search"));
        assert!(!tool_name_allowed(&named, "memory_write"));
        assert!(!tool_name_allowed(&named, "shell"));

        let wildcard: Vec<String> = vec!["*".to_string()];
        assert!(!tool_name_allowed(&wildcard, "shell"));
    }

    #[test]
    fn allowlist_sanitizer_drops_wildcard_denylisted_and_invalid_entries() {
        // MR !1506 review (CQ-1): denylisted names can never pass the
        // execution gates, wildcards are not honored, and non-identifier
        // entries are useless — all are dropped at manager load.
        // MR !1533 DP-2/DP-5: proxy-denylisted host tools ("shell",
        // "read_file") and names outside the phase-1 capability set ("echo")
        // are dropped too.
        let raw: Vec<String> = vec![
            "memory_read".to_string(),
            "*".to_string(),
            "restart".to_string(),
            "create_job".to_string(),
            "secret_list".to_string(),
            "not a tool".to_string(),
            "line\nbreak".to_string(),
            "shell".to_string(),
            "read_file".to_string(),
            "echo".to_string(),
        ];
        let sanitized = sanitize_tool_allowlist("w", &raw, false);
        assert_eq!(sanitized, vec!["memory_read".to_string()]);
    }

    #[test]
    fn proxy_capability_set_is_positive_and_complete() {
        // MR !1533 DP-2/DP-5: the proxy surface is the positive WI#324
        // phase-1 set. Host execution/read tools, host stores, HTTP, the
        // messaging/job planes, unlisted-but-harmless tools, and mission
        // writes are all denied even if an operator lists them.
        for name in [
            "memory_read",
            "memory_write",
            "knowledge_search",
            "knowledge_submit_note",
            "knowledge_get_topic",
            "gitlab_tool",
            "gitlab-tool",
        ] {
            assert!(is_proxy_callable(name), "{name} must be proxy-callable");
        }
        for name in [
            "shell",
            "read_file",
            "write_file",
            "list_dir",
            "apply_patch",
            "attachment_store",
            "http",
            "message",
            "cancel_job",
            "job_events",
            "job_status",
            "list_jobs",
            // Unlisted-but-harmless names are still outside the phase-1 set.
            "echo",
            "time",
            "memory_search",
            "memory-write",
            "mission_status",
            "mission_history",
            "mission_list",
            // Mission writes stay out while #311/#317 are open.
            "mission_create",
            "mission_fire",
            "mission_delete",
        ] {
            assert!(
                !is_proxy_callable(name),
                "{name} must not be proxy-callable"
            );
        }
    }

    #[test]
    fn type_probe_classifies_unicode_escaped_type_without_borrowing() {
        let raw = r#"{"type":"\u0074ool_call","payload":{"arguments":{}}}"#;
        let probe: TypeProbe<'_> = serde_json::from_str(raw).expect("escaped type");
        assert_eq!(probe.msg_type, "tool_call");
        assert!(matches!(probe.msg_type, std::borrow::Cow::Owned(_)));
    }

    #[test]
    fn proxied_memory_write_schema_drops_layer_and_requires_target() {
        // MR !1549 EF-4: the DX-2 guard denies any explicit `layer` and an
        // omitted target resolves to the always-denied daily_log — the
        // catalog must not advertise a shape that can never succeed.
        let original = serde_json::json!({
            "type": "object",
            "properties": { "content": {"type": "string"}, "layer": {"type": "string"} },
            "required": ["content"]
        });
        let schema = proxied_catalog_schema("memory_write", original.clone());
        let props = schema["properties"].as_object().expect("properties");
        assert!(!props.contains_key("layer"), "layer must not be advertised");
        assert!(
            !props.contains_key("force"),
            "layer-only force must not be advertised"
        );
        assert!(props.contains_key("content") && props.contains_key("target"));
        let required = schema["required"].as_array().expect("required");
        assert!(required.contains(&serde_json::json!("target")));
        // MR !1561 EV-2: the append description must not promise a backup
        // the proxy boundary can never produce (the backups/<path>.bak
        // shadow copy is kept only for prompt-visible files, which the
        // boundary denies).
        let append_desc = props["append"]["description"]
            .as_str()
            .expect("append desc");
        assert!(
            !append_desc.contains("previous version is kept"),
            "the proxied append text must not promise a backup: {append_desc}"
        );
        assert!(
            append_desc.contains("NOT recoverable"),
            "the proxied append text must state replace is not recoverable: {append_desc}"
        );
        // Other tools keep their own schema untouched.
        assert_eq!(
            proxied_catalog_schema("memory_read", original.clone()),
            original
        );
    }

    #[test]
    fn proxied_memory_write_description_names_only_workspace_paths() {
        // MR !1561 EV-2: the tool's own description advertises the
        // 'memory'/'daily_log'/'heartbeat'/'bootstrap' layer shortcuts the
        // DX-2 guard always denies on this surface — the catalog must send
        // a proxied description naming only explicit workspace paths.
        // MR !1571 review FE-5: pin the exact text — the previous contains
        // loop passed vacuously for any description containing the word
        // "denied" (which the real text does).
        let desc = proxied_catalog_description("memory_write", "original");
        assert_eq!(
            desc,
            "Write to persistent memory in the tenant workspace at an explicit path \
             (target is REQUIRED on this surface, e.g. 'notes/today.md' or \
             'projects/alpha/notes.md'). The named shortcuts ('memory', 'daily_log', \
             'heartbeat', 'bootstrap'), identity/config files, lorebooks, daily logs \
             and 'engine/**' paths are denied by the proxy boundary. \
             Never pass absolute filesystem paths like '/Users/...' or 'C:\\...'."
        );
        // Other tools keep their own description untouched.
        assert_eq!(
            proxied_catalog_description("memory_read", "original"),
            "original"
        );
    }

    #[test]
    fn endpoint_container_key_normalizes_aliases() {
        // MR !1571 review FE-1: the shared-endpoint strip keys on a
        // normalized container identity, so the obvious re-spellings of the
        // same endpoint are caught.
        let cron = endpoint_container_key("ws://127.0.0.1:9/ws/agent");
        // Exact string.
        assert_eq!(endpoint_container_key("ws://127.0.0.1:9/ws/agent"), cron);
        // Loopback spellings fold into one class.
        assert_eq!(endpoint_container_key("ws://localhost:9/ws/agent"), cron);
        assert_eq!(endpoint_container_key("ws://[::1]:9/ws/agent"), cron);
        assert_eq!(endpoint_container_key("ws://LOCALHOST:9/ws/agent"), cron);
        // Path and query are ignored.
        assert_eq!(
            endpoint_container_key("ws://127.0.0.1:9/ws/agent?a=1"),
            cron
        );
        assert_eq!(endpoint_container_key("ws://127.0.0.1:9/ws/agent/"), cron);
        // Host case and scheme-default port normalize.
        assert_eq!(
            endpoint_container_key("wss://KIMI.example/ws/agent"),
            endpoint_container_key("wss://kimi.example:443/ws/agent")
        );
        assert_eq!(
            endpoint_container_key("ws://kimi.example/ws/agent"),
            endpoint_container_key("ws://kimi.example:80/ws/agent")
        );
        // A different port is a different container.
        assert_ne!(endpoint_container_key("ws://127.0.0.1:10/ws/agent"), cron);
        // An unparseable URL keeps only its exact raw string as the key.
        assert_eq!(endpoint_container_key("not a url"), "not a url");
    }

    /// Cron-mode worker fixture for the WI#396 shared-listener tests: the
    /// manager's load-time grouping keys on the normalized endpoint and the
    /// sanitized `cron.tool_allowlist`.
    fn cron_test_config(name: &str, url: &str, grants: &[&str]) -> ExternalWorkerConfig {
        ExternalWorkerConfig {
            mode: crate::config::ExternalWorkerMode::Cron,
            cron: Some(crate::config::CronWorkerConfig {
                schedule: "0 15 10 * * *".to_string(),
                goal: "Watch the herd".to_string(),
                mission_id: Some(format!("{name}-mission")),
                heartbeat_timeout_secs: Some(300),
                tick_timeout_ms: Some(60_000),
                max_reentries: Some(2),
                allow_subminute_schedule: None,
                project_dir: None,
                timezone: None,
                tool_allowlist: grants.iter().map(|grant| grant.to_string()).collect(),
                retain_last_ticks: None,
            }),
            ..ExternalWorkerConfig::test_config(name, url)
        }
    }

    fn loaded_cron_grants(mgr: &ExternalWorkerManager, name: &str) -> Vec<String> {
        mgr.workers[name]
            .cron
            .as_ref()
            .map(|cron| cron.tool_allowlist.clone())
            .unwrap_or_default()
    }

    #[test]
    fn shared_cron_endpoint_with_differing_grants_is_stripped_at_load() {
        // WI#396: two cron entries sharing one endpoint listener (here
        // re-spelled: localhost vs 127.0.0.1 folds to the same normalized
        // key, and the differing paths are ignored) while carrying
        // DIFFERENT cron.tool_allowlist grants — one mission's tick could
        // borrow the other's grants through that mission's relay socket, so
        // the manager fails closed and strips every cron grant on the
        // shared listener.
        let mgr = ExternalWorkerManager::new(vec![
            cron_test_config("cron-a", "ws://127.0.0.1:9/ws/a", &["memory_read"]),
            cron_test_config("cron-b", "ws://localhost:9/ws/b", &["knowledge_search"]),
            // Control: a third cron entry on its own listener is untouched.
            cron_test_config("cron-c", "ws://127.0.0.1:10/ws/c", &["memory_read"]),
        ]);
        for name in ["cron-a", "cron-b"] {
            assert!(
                loaded_cron_grants(&mgr, name).is_empty(),
                "differing grants on a shared listener must be stripped: {name}"
            );
        }
        assert_eq!(
            loaded_cron_grants(&mgr, "cron-c"),
            vec!["memory_read".to_string()],
            "a cron entry on its own listener keeps its grant"
        );
    }

    #[test]
    fn shared_cron_endpoint_with_identical_grants_survives_at_load() {
        // WI#396: identical grants on a shared listener are the same
        // authority on both sides, so they stay (with a warn!). Order and
        // duplicates are not authority — compare as sets.
        let mgr = ExternalWorkerManager::new(vec![
            cron_test_config(
                "cron-a",
                "ws://127.0.0.1:9/ws/a",
                &["memory_read", "knowledge_search"],
            ),
            cron_test_config(
                "cron-b",
                "ws://localhost:9/ws/b",
                &["knowledge_search", "memory_read", "knowledge_search"],
            ),
        ]);
        for name in ["cron-a", "cron-b"] {
            let mut grants = loaded_cron_grants(&mgr, name);
            grants.sort();
            grants.dedup();
            assert_eq!(
                grants,
                vec!["knowledge_search".to_string(), "memory_read".to_string()],
                "identical grants on a shared listener must survive: {name}"
            );
        }
    }

    #[test]
    fn shared_cron_endpoint_self_alias_is_not_flagged() {
        // WI#396: one cron entry whose own endpoint list aliases itself
        // (localhost vs 127.0.0.1 on the same port) is not a share — the
        // grouping dedups entry names per key (run-143 JO-1: without that
        // dedup this test's grouping assertion fails — the entry pairs with
        // itself as "identical" and only a spurious warn! differs).
        let mut config = cron_test_config("cron-a", "ws://127.0.0.1:9/ws/a", &["memory_read"]);
        config.endpoints = vec![
            crate::config::WorkerEndpoint {
                url: "ws://127.0.0.1:9/ws/a".to_string(),
                auth_token: None,
                weight: None,
            },
            crate::config::WorkerEndpoint {
                url: "ws://localhost:9/ws/b".to_string(),
                auth_token: None,
                weight: None,
            },
        ];
        let workers = HashMap::from([("cron-a".to_string(), config)]);
        assert!(
            shared_cron_listener_groups(&workers).is_empty(),
            "a self-aliasing cron entry must not form a shared listener group"
        );
        let mgr = ExternalWorkerManager::new(workers.into_values().collect());
        assert_eq!(
            loaded_cron_grants(&mgr, "cron-a"),
            vec!["memory_read".to_string()],
            "a self-aliasing cron entry keeps its grant"
        );
    }

    #[test]
    fn shared_cron_listener_on_a_second_endpoint_is_stripped() {
        // Run-143 JO-1 (mutant M9): a multi-endpoint entry shares the
        // listener through its SECOND endpoint — grouping only the first
        // endpoint would pass the other WI#396 pins and reopen the borrow.
        let mut a = cron_test_config("cron-a", "ws://127.0.0.1:9/ws/a", &["memory_read"]);
        a.endpoints = vec![
            crate::config::WorkerEndpoint {
                url: "ws://127.0.0.1:9/ws/a".to_string(),
                auth_token: None,
                weight: None,
            },
            crate::config::WorkerEndpoint {
                url: "ws://127.0.0.1:11/ws/a2".to_string(),
                auth_token: None,
                weight: None,
            },
        ];
        let b = cron_test_config("cron-b", "ws://localhost:11/ws/b", &["knowledge_search"]);
        let mgr = ExternalWorkerManager::new(vec![a, b]);
        for name in ["cron-a", "cron-b"] {
            assert!(
                loaded_cron_grants(&mgr, name).is_empty(),
                "second-endpoint share must be stripped: {name}"
            );
        }
    }

    #[test]
    fn shared_cron_listener_with_an_empty_grant_neighbour_is_stripped() {
        // Run-143 JO-1 (mutant M11): a mission added WITHOUT grants on an
        // existing mission's container is the most likely real-world pairing;
        // its ticks can still reach the granted mission's relay socket, so
        // an empty list next to a granted one counts as differing.
        let mgr = ExternalWorkerManager::new(vec![
            cron_test_config("cron-a", "ws://127.0.0.1:9/ws/a", &["memory_read"]),
            cron_test_config("cron-b", "ws://localhost:9/ws/b", &[]),
        ]);
        assert!(
            loaded_cron_grants(&mgr, "cron-a").is_empty(),
            "an empty-grant neighbour must strip the granted entry"
        );
        assert!(
            loaded_cron_grants(&mgr, "cron-b").is_empty(),
            "the grantless neighbour stays grantless"
        );
    }

    #[test]
    fn allowlist_sanitizer_strips_everything_on_cleartext_remote() {
        // MR !1506 review (CQ-7): cleartext ws:// to a non-loopback host may
        // not carry tool authority — an on-path attacker could inject
        // tool_call frames. Loopback cleartext keeps its allowlist.
        let raw: Vec<String> = vec!["memory_read".to_string()];
        assert!(sanitize_tool_allowlist("w", &raw, true).is_empty());
        assert_eq!(
            sanitize_tool_allowlist("w", &raw, false),
            vec!["memory_read".to_string()]
        );
    }

    #[test]
    fn frame_ident_validation_rejects_control_and_oversized() {
        assert!(is_valid_frame_ident("memory_read", MAX_TOOL_NAME_BYTES));
        assert!(is_valid_frame_ident("gitlab-tool", MAX_TOOL_NAME_BYTES));
        assert!(!is_valid_frame_ident("", MAX_TOOL_NAME_BYTES));
        assert!(!is_valid_frame_ident("has space", MAX_TOOL_NAME_BYTES));
        assert!(!is_valid_frame_ident("line\nbreak", MAX_TOOL_NAME_BYTES));
        assert!(!is_valid_frame_ident("dot.name", MAX_TOOL_NAME_BYTES));
        let oversized = "a".repeat(MAX_TOOL_NAME_BYTES + 1);
        assert!(!is_valid_frame_ident(&oversized, MAX_TOOL_NAME_BYTES));
        assert_eq!(log_safe("a\nb\rc", 16), "a b c");
    }

    #[test]
    fn tool_result_envelope_shape() {
        // The worker correlates replies by call_id; status is one of
        // success/error/denied. Serialize the envelope and inspect the wire
        // shape a worker-side bridge would parse.
        let env = tool_result_envelope("call-7", "denied", String::new(), Some("nope".to_string()));
        let json = serde_json::to_string(&env).expect("serialize");
        let parsed: serde_json::Value = serde_json::from_str(&json).expect("parse");
        assert_eq!(parsed["type"], "tool_result");
        assert_eq!(parsed["payload"]["call_id"], "call-7");
        assert_eq!(parsed["payload"]["status"], "denied");
        assert_eq!(parsed["payload"]["error"], "nope");
    }

    #[test]
    fn tool_call_payload_deserializes_with_defaults() {
        // `arguments` and `task_id` are optional at the serde layer; the
        // handler still requires `task_id` to equal the connection's job id.
        let payload: ToolCallPayload =
            serde_json::from_str(r#"{"call_id":"c1","name":"memory_read"}"#)
                .expect("minimal payload");
        assert_eq!(payload.call_id, "c1");
        assert_eq!(payload.name, "memory_read");
        assert!(payload.arguments.is_null());
        assert!(payload.task_id.is_none());
    }

    #[test]
    fn floor_char_boundary_is_utf8_safe() {
        // ASCII passes through unchanged.
        assert_eq!(floor_char_boundary("hello", 3), 3);
        // Index beyond the end clamps to the length.
        assert_eq!(floor_char_boundary("hello", 99), 5);
        // "é" occupies bytes 3..5 in "café": an index landing mid-codepoint
        // backs up to the preceding boundary instead of splitting it.
        let s = "café";
        assert_eq!(floor_char_boundary(s, 3), 3);
        assert_eq!(floor_char_boundary(s, 4), 3);
        // The tail slice must itself be valid UTF-8 (no panic on slicing).
        let long = format!("{}{}", "é".repeat(100), "x".repeat(50));
        let start = floor_char_boundary(&long, long.len() - 10);
        assert!(long.is_char_boundary(start));
        let _tail = &long[start..];
    }

    #[test]
    fn heartbeats_are_not_genuine_progress() {
        // WI#263/WI#475: keep-alives never refresh the genuine-activity
        // stamp; they refresh only external executor liveness. A wedged CLI
        // that keeps heartbeating is bounded by the outer task deadline.
        assert!(!is_genuine_progress(
            "[worker] Still waiting for Kimi Code response; task remains active."
        ));
        assert!(!is_genuine_progress("  [worker] Still waiting…"));
        // Real CLI output (including output that merely mentions the worker)
        // still counts.
        assert!(is_genuine_progress(
            "Investigation step: evidence gathered."
        ));
        assert!(is_genuine_progress("[assistant] partial report"));
        assert!(is_genuine_progress(""));
    }

    #[test]
    fn timed_out_result_message_keeps_partial_output() {
        // WI#263: a worker-reported timeout carrying streamed output must
        // persist that output alongside the error — the investigation is the
        // deliverable, and it is unrecoverable from the error string alone.
        let msg = timed_out_result_message(
            Some("kimi produced no stream output for 900000ms"),
            "Investigation step: evidence gathered.",
        );
        assert!(msg.contains("no stream output for 900000ms"));
        assert!(msg.contains("Partial output:"));
        assert!(msg.contains("Investigation step: evidence gathered."));

        // Without output (or whitespace-only), the reason stands alone.
        assert_eq!(
            timed_out_result_message(Some("External worker timed out"), "   "),
            "External worker timed out"
        );
        assert_eq!(
            timed_out_result_message(None, ""),
            "External worker timed out"
        );
    }

    #[test]
    fn granted_values_arm_a_redactor_only_when_present() {
        // WI#702: no grants (or values below the 8-byte floor) must leave the
        // per-frame path untouched.
        assert!(granted_value_redactor(&HashMap::new()).is_none());

        let mut short = HashMap::new();
        short.insert("SHORT".to_string(), "abc".to_string());
        assert!(granted_value_redactor(&short).is_none());

        let mut grants = HashMap::new();
        grants.insert("DB_PASSWORD".to_string(), "s3cret-db-pass".to_string());
        assert!(granted_value_redactor(&grants).is_some());
    }

    #[test]
    fn granted_values_are_scrubbed_from_worker_text() {
        let mut grants = HashMap::new();
        grants.insert("DB_PASSWORD".to_string(), "s3cret-db-pass".to_string());
        let redactor = granted_value_redactor(&grants);

        let text = "env: DB_PASSWORD=s3cret-db-pass";
        let scrubbed = scrub_granted(redactor.as_ref(), text);
        assert!(!scrubbed.contains("s3cret-db-pass"));
        assert!(scrubbed.contains("[redacted-secret]"));

        // No grants: the original text is borrowed, not copied.
        assert!(matches!(
            scrub_granted(None, text),
            Cow::Borrowed(t) if t == text
        ));
    }

    #[test]
    fn granted_values_are_scrubbed_in_base64_form() {
        use base64::Engine;
        let value = "db-password-1234";
        let mut grants = HashMap::new();
        grants.insert("DB_PASSWORD".to_string(), value.to_string());
        let redactor = granted_value_redactor(&grants);

        let encoded = base64::engine::general_purpose::STANDARD.encode(value);
        assert!(!encoded.is_empty());
        let text = format!("printenv | base64: {encoded}");
        let scrubbed = scrub_granted(redactor.as_ref(), &text);
        assert!(!scrubbed.contains(&encoded));
    }

    #[test]
    fn task_result_output_and_error_are_scrubbed() {
        let mut grants = HashMap::new();
        grants.insert("DB_PASSWORD".to_string(), "s3cret-db-pass".to_string());
        let redactor = granted_value_redactor(&grants);

        let result = ExternalTaskResult {
            status: ExternalTaskStatus::Failed,
            output: "leaked s3cret-db-pass in output".to_string(),
            error: Some("failed with s3cret-db-pass".to_string()),
            duration_ms: 7,
        };
        let scrubbed = scrub_task_result(result, redactor.as_ref());
        assert!(!scrubbed.output.contains("s3cret-db-pass"));
        assert!(
            !scrubbed
                .error
                .as_deref()
                .unwrap_or_default()
                .contains("s3cret-db-pass")
        );

        // No grants: identity, including the terminal status and duration.
        let result = ExternalTaskResult {
            status: ExternalTaskStatus::Success,
            output: "unchanged".to_string(),
            error: None,
            duration_ms: 3,
        };
        let untouched = scrub_task_result(result, None);
        assert_eq!(untouched.status, ExternalTaskStatus::Success);
        assert_eq!(untouched.output, "unchanged");
        assert!(untouched.error.is_none());
        assert_eq!(untouched.duration_ms, 3);
    }

    #[tokio::test]
    async fn preserve_timeout_evidence_stores_bounded_tail() {
        let cm = std::sync::Arc::new(crate::context::ContextManager::new(10));
        let job_id = Uuid::new_v4();
        cm.register_sandbox_job(job_id, "user-1", "task", "desc")
            .await
            .unwrap();

        let streamed = "evidence line\n".repeat(4_000); // ~56 KB, over the cap
        preserve_timeout_evidence(job_id, "kimi", &streamed, Some(&cm), None).await;

        let ctx = cm.get_context(job_id).await.unwrap();
        let partial = ctx
            .metadata
            .get("partial_output")
            .and_then(|v| v.as_str())
            .unwrap_or_default();
        assert!(!partial.is_empty());
        assert!(
            partial.len() <= TIMEOUT_EVIDENCE_SNAPSHOT_BYTES + 16,
            "snapshot must be bounded, got {}",
            partial.len()
        );
        // Bounded tail keeps the END of the stream (the report-composition
        // step), not the beginning.
        assert!(partial.ends_with("evidence line"));
    }

    #[tokio::test]
    async fn preserve_timeout_evidence_skips_trivial_output() {
        let cm = std::sync::Arc::new(crate::context::ContextManager::new(10));
        let job_id = Uuid::new_v4();
        cm.register_sandbox_job(job_id, "user-1", "task", "desc")
            .await
            .unwrap();

        preserve_timeout_evidence(job_id, "kimi", "   ", Some(&cm), None).await;

        let ctx = cm.get_context(job_id).await.unwrap();
        assert!(ctx.metadata.get("partial_output").is_none());
    }

    /// WI#263 review finding: short genuine evidence must be preserved too.
    /// A streamed investigation of only a few bytes (e.g. the silence
    /// watchdog firing shortly after the CLI's first — and only — progress
    /// event) is still real evidence; the old 512-byte floor dropped it and
    /// left `job_status.partial_output` null.
    #[tokio::test]
    async fn preserve_timeout_evidence_keeps_short_genuine_output() {
        let cm = std::sync::Arc::new(crate::context::ContextManager::new(10));
        let job_id = Uuid::new_v4();
        cm.register_sandbox_job(job_id, "user-1", "task", "desc")
            .await
            .unwrap();

        let short = "Investigation step: evidence gathered.";
        preserve_timeout_evidence(job_id, "kimi", short, Some(&cm), None).await;

        let ctx = cm.get_context(job_id).await.unwrap();
        assert_eq!(
            ctx.metadata.get("partial_output").and_then(|v| v.as_str()),
            Some(short),
            "short genuine output must be preserved verbatim"
        );
    }

    /// WI#263/WI#475: the production router keeps heartbeat liveness separate
    /// from genuine output. A heartbeating but wedged CLI is bounded by the
    /// outer task deadline, not by self-repair (the !1980 PS-3 trade-off).
    #[tokio::test]
    async fn heartbeat_refreshes_liveness_without_forging_genuine_activity() {
        let cm = std::sync::Arc::new(crate::context::ContextManager::new(10));
        let job_id = Uuid::new_v4();
        cm.register_sandbox_job(job_id, "user-1", "task", "desc")
            .await
            .unwrap();

        let started_at = Utc::now() - chrono::Duration::seconds(3600);
        let heartbeat_at = Utc::now() - chrono::Duration::seconds(120);
        cm.update_context(job_id, |ctx| {
            ctx.external_worker = Some("kimi".to_string());
            ctx.started_at = Some(started_at);
            ctx.last_activity_at = Some(started_at);
        })
        .await
        .unwrap();

        let heartbeat = "[worker] Still waiting for Kimi Code response; task remains active.";
        cm.update_context(job_id, |ctx| {
            record_external_progress_at(ctx, heartbeat, heartbeat_at);
        })
        .await
        .unwrap();

        let ctx = cm.get_context(job_id).await.unwrap();
        assert_eq!(ctx.last_activity_at, Some(started_at));
        assert_eq!(ctx.last_worker_heartbeat_at, Some(heartbeat_at));
        assert_eq!(ctx.idle_baseline(), Some(heartbeat_at));

        let genuine_at = heartbeat_at + chrono::Duration::seconds(60);
        cm.update_context(job_id, |ctx| {
            record_external_progress_at(ctx, "genuine output", genuine_at);
        })
        .await
        .unwrap();
        let ctx = cm.get_context(job_id).await.unwrap();
        assert_eq!(ctx.last_activity_at, Some(genuine_at));
        assert_eq!(ctx.last_worker_heartbeat_at, Some(heartbeat_at));
    }

    /// WI#475 PS-2: drive the production routing function through a 40-minute
    /// wait with a heartbeat every two minutes. The start and genuine activity
    /// are older than the 30-minute threshold, so only the heartbeats keep the
    /// job out of repair. A silent-worker control must still be detected.
    #[tokio::test]
    async fn heartbeat_only_streams_keep_external_job_out_of_repair() {
        let cm = std::sync::Arc::new(crate::context::ContextManager::new(10));
        let job_id = Uuid::new_v4();
        cm.register_sandbox_job(job_id, "user-1", "task", "desc")
            .await
            .unwrap();

        let started_at = Utc::now() - chrono::Duration::seconds(2400);
        cm.update_context(job_id, |ctx| {
            ctx.external_worker = Some("kimi".to_string());
            ctx.started_at = Some(started_at);
            ctx.last_activity_at = Some(started_at);
        })
        .await
        .unwrap();

        let heartbeat = "[worker] Still waiting for Kimi Code response; task remains active.";
        for heartbeat_index in 1..=20 {
            let observed_at = started_at + chrono::Duration::seconds(120 * heartbeat_index);
            cm.update_context(job_id, |ctx| {
                record_external_progress_at(ctx, heartbeat, observed_at);
            })
            .await
            .unwrap();
        }

        let stuck = cm
            .find_stuck_jobs_with_thresholds(
                Some(std::time::Duration::from_secs(300)),
                Some(std::time::Duration::from_secs(1800)),
            )
            .await;
        assert!(
            !stuck.contains(&job_id),
            "heartbeats every 2 min during a 40-min LLM wait are healthy"
        );

        cm.update_context(job_id, |ctx| {
            ctx.last_worker_heartbeat_at = Some(Utc::now() - chrono::Duration::seconds(1801));
        })
        .await
        .unwrap();
        let stuck = cm
            .find_stuck_jobs_with_thresholds(
                Some(std::time::Duration::from_secs(300)),
                Some(std::time::Duration::from_secs(1800)),
            )
            .await;
        assert!(stuck.contains(&job_id), "silent worker must be detected");
    }

    #[test]
    fn strip_worker_heartbeats_removes_only_keepalive_lines() {
        // WI#267: a worker-supplied buffer that folded its synthetic
        // keep-alives in must lose them (and only them) before it can be
        // treated as timeout evidence.
        let heartbeat = "[worker] Still waiting for Kimi Code response; task remains active.";
        let mixed = format!(
            "{heartbeat}\nInvestigation step: evidence gathered.\n{heartbeat}\n[tool result] ok\n  {heartbeat}\n"
        );
        assert_eq!(
            strip_worker_heartbeats(&mixed),
            "Investigation step: evidence gathered.\n[tool result] ok"
        );

        // A heartbeat-only buffer strips to empty — nothing genuine streamed.
        assert_eq!(
            strip_worker_heartbeats(&format!("{heartbeat}\n{heartbeat}")),
            ""
        );

        // Genuine-only buffers survive verbatim (modulo the tail trim).
        let genuine = "line one\nline two";
        assert_eq!(strip_worker_heartbeats(genuine), genuine);
        assert_eq!(strip_worker_heartbeats(""), "");

        // The opencode executors emit the same shape with a different subject
        // — it is the same synthetic keep-alive and must go too.
        assert_eq!(
            strip_worker_heartbeats(
                "[worker] Still waiting for OpenCode/model response; task remains active."
            ),
            ""
        );

        // A genuine worker log line sharing the `[worker] ` prefix is NOT a
        // heartbeat and must survive (!1235 finding 2) — including the
        // opencode executors' transient-failure retry diagnostics, which are
        // real evidence of what the worker was doing (!1237 finding 1).
        assert_eq!(
            strip_worker_heartbeats("[worker] initialized session"),
            "[worker] initialized session"
        );
        assert_eq!(
            strip_worker_heartbeats(
                "[worker] Transient provider failure; retrying same OpenCode session (1/3)."
            ),
            "[worker] Transient provider failure; retrying same OpenCode session (1/3)."
        );
        // Nor is a near-miss of the heartbeat sentence.
        assert_eq!(
            strip_worker_heartbeats("[worker] Still waiting for Kimi Code response (retrying)"),
            "[worker] Still waiting for Kimi Code response (retrying)"
        );
    }

    #[test]
    fn heartbeat_only_frames_are_genuine_progress_diagnostics_survive() {
        // !1237 finding 1: the evidence-buffer gate is the narrow
        // keep-alive-shape predicate, NOT the broad idle-baseline prefix.
        // Synthetic keep-alives must be excluded from the buffer…
        assert!(is_heartbeat_only_frame(
            "[worker] Still waiting for Kimi Code response; task remains active."
        ));
        assert!(is_heartbeat_only_frame(
            "[worker] Still waiting for OpenCode/model response; task remains active.\n"
        ));
        assert!(is_heartbeat_only_frame(
            "  [worker] Still waiting for Kimi Code response; task remains active.  \n\n"
        ));
        // !1239 finding 1: a frame must carry an actual heartbeat line to be
        // heartbeat-only. Whitespace-only frames are genuine stream
        // separators (the opencode2 executor forwards raw, untrimmed
        // `session.text.delta` strings) and empty deltas carry nothing —
        // neither may be dropped from the evidence buffer.
        assert!(!is_heartbeat_only_frame(""));
        assert!(!is_heartbeat_only_frame(" "));
        assert!(!is_heartbeat_only_frame("\n"));
        assert!(!is_heartbeat_only_frame(" \n \n  "));

        // …while genuine `[worker] `-prefixed diagnostics stay in the buffer.
        let transient =
            "[worker] Transient provider failure; retrying same OpenCode session (2/5).";
        assert!(!is_heartbeat_only_frame(transient));
        assert!(!is_heartbeat_only_frame("[worker] initialized session"));
        // The two predicates intentionally disagree on the transient notice:
        // it refreshes external executor liveness but not genuine activity
        // (any `[worker] ` frame is executor-authored, not CLI-authored)…
        assert!(!is_genuine_progress(transient));
        // …but it IS recoverable evidence.
        let mut buffer = String::new();
        if !is_heartbeat_only_frame(transient) {
            buffer.push_str(transient);
        }
        assert_eq!(buffer, transient);
    }

    /// !1239 finding 1 regression: the evidence gate must preserve
    /// whitespace-only progress frames. The opencode2 executor forwards raw,
    /// untrimmed `session.text.delta` strings, so separators arrive as their
    /// own `" "` / `"\n"` frames between genuine deltas; dropping them
    /// concatenated the surrounding words and corrupted the recovered
    /// evidence (`"alpha beta\ngamma"` became `"alphabetagamma"`).
    #[test]
    fn whitespace_only_frames_are_preserved_in_the_evidence_buffer() {
        // Simulate the read loop's progress handling on a delta stream with
        // whitespace separators as standalone frames — exact opencode2 shape.
        let frames = ["alpha", " ", "beta", "\n", "gamma"];
        let mut accumulated_output = String::new();
        for delta in frames {
            if !is_heartbeat_only_frame(delta) {
                accumulated_output.push_str(delta);
            }
        }
        assert_eq!(accumulated_output, "alpha beta\ngamma");

        // A heartbeat interleaved with genuine separators stays excluded
        // without eating the separators around it.
        let heartbeat = "[worker] Still waiting for OpenCode/model response; task remains active.";
        let mut mixed = String::new();
        for delta in ["one\n", heartbeat, "\ntwo"] {
            if !is_heartbeat_only_frame(delta) {
                mixed.push_str(delta);
            }
        }
        assert_eq!(mixed, "one\n\ntwo");
    }

    /// WI#267: the companion case to the short-genuine-output finding. The
    /// read loop now keeps synthetic heartbeats out of the evidence buffer,
    /// so a heartbeat-only timeout (a wedged CLI behind a healthy executor)
    /// must preserve NOTHING — the streamed buffer is empty of genuine work
    /// and must not be presented as a recovered investigation.
    #[tokio::test]
    async fn heartbeat_only_timeout_preserves_no_evidence() {
        let cm = std::sync::Arc::new(crate::context::ContextManager::new(10));
        let job_id = Uuid::new_v4();
        cm.register_sandbox_job(job_id, "user-1", "task", "desc")
            .await
            .unwrap();

        // Simulate the read loop's progress handling on heartbeat frames
        // only — exactly what a wedged CLI with a healthy executor streams
        // until the 15-minute silence watchdog fires.
        let mut accumulated_output = String::new();
        for _ in 0..5 {
            let delta = "[worker] Still waiting for Kimi Code response; task remains active.";
            if !is_heartbeat_only_frame(delta) {
                accumulated_output.push_str(delta);
            }
        }

        // The worker's timeout result carries no genuine output either (the
        // kimi executor only accumulates real CLI stdout), so the daemon's
        // fallback for an empty result output is the heartbeat-free buffer.
        let evidence = if accumulated_output.is_empty() {
            String::new()
        } else {
            accumulated_output
        };
        preserve_timeout_evidence(job_id, "kimi", &evidence, Some(&cm), None).await;

        let ctx = cm.get_context(job_id).await.unwrap();
        assert!(
            ctx.metadata.get("partial_output").is_none(),
            "a heartbeat-only timeout must not be preserved as evidence"
        );
    }

    #[test]
    fn describe_connect_failure_enriches_subprotocol_rejection() {
        use tokio_tungstenite::tungstenite::http::Response;

        let rejected = tokio_tungstenite::tungstenite::Error::Http(
            Response::builder()
                .status(400)
                .body(Some(Vec::new()))
                .expect("valid http response"),
        );
        let reason = describe_connect_failure(&rejected);
        assert!(
            reason.contains("lunarwing-agent-v1"),
            "hint should name the only offered subprotocol: {reason}"
        );
        assert!(
            reason.contains("ironclaw-agent-v1"),
            "hint should name the removed alias: {reason}"
        );
    }

    #[test]
    fn describe_connect_failure_keeps_other_errors_plain() {
        use tokio_tungstenite::tungstenite::Error;

        let io_error = Error::Io(std::io::Error::other("refused"));
        assert_eq!(
            describe_connect_failure(&io_error),
            io_error.to_string(),
            "non-HTTP failures must keep their plain display form"
        );
    }

    #[test]
    fn describe_connect_failure_keeps_auth_rejection_plain() {
        // Regression test for the !893 follow-up review: an auth rejection
        // (401, no echoed subprotocol) must NOT carry the rolling-upgrade
        // hint — the operator's real problem is a mismatched AGENT_AUTH_TOKEN,
        // not a stale worker container.
        use tokio_tungstenite::tungstenite::http::Response;

        let rejected = tokio_tungstenite::tungstenite::Error::Http(
            Response::builder()
                .status(401)
                .body(Some(Vec::new()))
                .expect("valid http response"),
        );
        let reason = describe_connect_failure(&rejected);
        assert!(
            !reason.contains("ironclaw-agent-v1"),
            "auth rejection must not carry the worker-upgrade hint: {reason}"
        );
    }

    #[test]
    fn describe_connect_failure_enriches_upgrade_required_rejection() {
        // 426 Upgrade Required is the other protocol-mismatch status the
        // heuristic recognizes; it must still get the operator hint.
        use tokio_tungstenite::tungstenite::http::Response;

        let rejected = tokio_tungstenite::tungstenite::Error::Http(
            Response::builder()
                .status(426)
                .body(Some(Vec::new()))
                .expect("valid http response"),
        );
        let reason = describe_connect_failure(&rejected);
        assert!(
            reason.contains("ironclaw-agent-v1"),
            "426 rejection should carry the worker-upgrade hint: {reason}"
        );
    }

    #[test]
    fn envelope_serialization() {
        let env = Envelope::new("task_request", serde_json::json!({"prompt": "hello"}));
        let json = serde_json::to_string(&env).unwrap();
        assert!(json.contains("\"type\":\"task_request\""));
        assert!(json.contains("\"prompt\":\"hello\""));
    }

    #[test]
    fn envelope_deserialization() {
        let json = r#"{"id":"abc","type":"ready","timestamp":"2026-01-01T00:00:00Z","payload":{"worker_id":"w1","version":"1.0","mode":"websocket"}}"#;
        let env: Envelope = serde_json::from_str(json).unwrap();
        assert_eq!(env.msg_type, "ready");
        let ready: ReadyPayload = serde_json::from_value(env.payload).unwrap();
        assert_eq!(ready.worker_id, "w1");
    }

    #[test]
    fn task_result_deserialization() {
        let json = r#"{"task_id":"abc","status":"success","output":"done","error":null,"duration_ms":1234}"#;
        let result: TaskResultPayload = serde_json::from_str(json).unwrap();
        assert_eq!(result.status, "success");
        assert_eq!(result.output, "done");
        assert!(result.error.is_none());
        assert_eq!(result.duration_ms, 1234);
    }

    // ── WI#328 runtime control channel ──────────────────────────────

    use crate::config::ExternalWorkerConfig;

    fn control_test_manager() -> ExternalWorkerManager {
        ExternalWorkerManager::new(vec![ExternalWorkerConfig::test_config(
            "harness",
            "ws://127.0.0.1:9/ws/agent",
        )])
    }

    /// Reserve a job owned by "user" with the control channel marked as
    /// supported — the state a job reaches once a capable worker's `ready`
    /// handshake has completed.
    async fn reserve_capable(mgr: &ExternalWorkerManager, job_id: Uuid) {
        mgr.reserve_task(job_id, "harness", "user").await.unwrap();
        mgr.force_control_capability(job_id, ControlCapability::Supported)
            .await;
    }

    #[tokio::test]
    async fn task_prompt_envelope_over_wire() {
        // EJ-4: exercise the real deliver_control_prompt serialization and
        // framing instead of hand-building a parallel JSON literal.
        use futures::StreamExt;
        use tokio_tungstenite::tungstenite::protocol::Role;

        let (client_io, server_io) = tokio::io::duplex(4096);
        let client_ws = WebSocketStream::from_raw_socket(client_io, Role::Client, None).await;
        let server_ws = WebSocketStream::from_raw_socket(server_io, Role::Server, None).await;
        let (mut write, _client_read) = client_ws.split();
        let (_server_write, mut server_read) = server_ws.split();

        let job_id = Uuid::new_v4();
        let control = ControlPrompt {
            seq: 3,
            prompt: "wrap up".to_string(),
            done: true,
        };
        deliver_control_prompt(&mut write, job_id, "harness", &control)
            .await
            .unwrap();

        let message = server_read.next().await.unwrap().unwrap();
        let tokio_tungstenite::tungstenite::Message::Text(text) = message else {
            panic!("expected a text frame, got {message:?}");
        };
        let env: serde_json::Value = serde_json::from_str(&text).unwrap();
        assert_eq!(env["type"], "task_prompt");
        assert!(env["id"].is_string());
        assert!(env["timestamp"].is_string());
        assert_eq!(env["payload"]["task_id"], job_id.to_string());
        assert_eq!(env["payload"]["seq"], 3);
        assert_eq!(env["payload"]["prompt"], "wrap up");
        assert_eq!(env["payload"]["done"], true);
    }

    #[test]
    fn ready_payload_defaults_to_no_capabilities() {
        // Older workers send no capabilities field: they must parse and read
        // as unsupported, not fail the handshake.
        let ready: ReadyPayload =
            serde_json::from_str(r#"{"worker_id":"w1","version":"1.0","mode":"websocket"}"#)
                .unwrap();
        assert!(ready.capabilities.is_empty());

        let capable: ReadyPayload = serde_json::from_str(
            r#"{"worker_id":"w1","version":"1.0","mode":"websocket","capabilities":["task_prompt"]}"#,
        )
        .unwrap();
        assert!(
            capable
                .capabilities
                .iter()
                .any(|c| c == CAPABILITY_TASK_PROMPT)
        );
    }

    #[test]
    fn task_prompt_ack_deserialization() {
        let json = r#"{"task_id":"abc","seq":7,"accepted":true}"#;
        let ack: TaskPromptAckPayload = serde_json::from_str(json).unwrap();
        assert_eq!(ack.task_id, "abc");
        assert_eq!(ack.seq, 7);
        assert_eq!(ack.accepted, Some(true));

        // `accepted` is optional — minimal acks still parse.
        let minimal: TaskPromptAckPayload =
            serde_json::from_str(r#"{"task_id":"abc","seq":1}"#).unwrap();
        assert_eq!(minimal.seq, 1);
        assert!(minimal.accepted.is_none());
    }

    #[tokio::test]
    async fn send_prompt_rejects_unknown_job() {
        let mgr = control_test_manager();
        let result = mgr
            .send_prompt(Uuid::new_v4(), "user", "hello", false)
            .await;
        let error = result.unwrap_err();
        assert!(
            matches!(error, OrchestratorError::ExternalWorkerTaskNotActive { .. }),
            "expected TaskNotActive, got: {error}"
        );
    }

    #[tokio::test]
    async fn send_prompt_validates_content() {
        let mgr = control_test_manager();
        let job_id = Uuid::new_v4();
        reserve_capable(&mgr, job_id).await;

        let empty = mgr.send_prompt(job_id, "user", "   ", false).await;
        assert!(matches!(
            empty.unwrap_err(),
            OrchestratorError::ExternalWorkerInvalidControlPrompt { .. }
        ));

        let nul = mgr.send_prompt(job_id, "user", "bad\0prompt", false).await;
        assert!(matches!(
            nul.unwrap_err(),
            OrchestratorError::ExternalWorkerInvalidControlPrompt { .. }
        ));

        let too_long = "x".repeat(MAX_CONTROL_PROMPT_LEN + 1);
        let long = mgr.send_prompt(job_id, "user", &too_long, false).await;
        assert!(matches!(
            long.unwrap_err(),
            OrchestratorError::ExternalWorkerInvalidControlPrompt { .. }
        ));

        // Validation failures must not consume sequence numbers: the next
        // valid prompt is still seq=1.
        let seq = mgr
            .send_prompt(job_id, "user", "first valid", false)
            .await
            .unwrap();
        assert_eq!(seq, 1);
    }

    #[tokio::test]
    async fn send_prompt_rejects_until_capability_handshake_completes() {
        // CT-1: a reserved-but-not-yet-connected job reports "still
        // connecting" instead of accepting a prompt the worker may drop.
        let mgr = control_test_manager();
        let job_id = Uuid::new_v4();
        mgr.reserve_task(job_id, "harness", "user").await.unwrap();

        let error = mgr
            .send_prompt(job_id, "user", "too early", false)
            .await
            .unwrap_err();
        assert!(
            matches!(error, OrchestratorError::ExternalWorkerTaskNotActive { .. }),
            "pre-handshake prompt must be rejected, got: {error}"
        );

        // A worker that completed its handshake without the capability gets
        // the explicit unsupported rejection, not a silent queue.
        mgr.force_control_capability(job_id, ControlCapability::Unsupported)
            .await;
        let error = mgr
            .send_prompt(job_id, "user", "hello", false)
            .await
            .unwrap_err();
        assert!(
            matches!(
                error,
                OrchestratorError::ExternalWorkerControlUnsupported { .. }
            ),
            "unsupported worker must be rejected explicitly, got: {error}"
        );
    }

    #[tokio::test]
    async fn send_prompt_rejects_non_owner_like_an_unknown_job() {
        // CT-5: a cross-user prompt fails with the same shape as an unknown
        // job, so the handle's existence is not leaked.
        let mgr = control_test_manager();
        let job_id = Uuid::new_v4();
        reserve_capable(&mgr, job_id).await;

        let result = mgr.send_prompt(job_id, "mallory", "sneaky", false).await;
        assert!(
            matches!(
                result.unwrap_err(),
                OrchestratorError::ExternalWorkerTaskNotActive { .. }
            ),
            "non-owner must get the unknown-job rejection"
        );

        // The rejection consumed no sequence number.
        let seq = mgr
            .send_prompt(job_id, "user", "legitimate", false)
            .await
            .unwrap();
        assert_eq!(seq, 1);
    }

    #[tokio::test]
    async fn send_prompt_enqueues_ordered_by_seq() {
        let mgr = control_test_manager();
        let job_id = Uuid::new_v4();
        reserve_capable(&mgr, job_id).await;

        let seq1 = mgr
            .send_prompt(job_id, "user", "first", false)
            .await
            .unwrap();
        let seq2 = mgr
            .send_prompt(job_id, "user", "second, wrap up", true)
            .await
            .unwrap();
        assert_eq!((seq1, seq2), (1, 2));

        // Drain the control queue the way execute_task's read loop would.
        let mut rx = {
            let mut handles = mgr.active_handles.write().await;
            handles
                .get_mut(&job_id)
                .and_then(|h| h.prompt_rx.take())
                .unwrap()
        };
        let first = rx.recv().await.unwrap();
        let second = rx.recv().await.unwrap();
        assert_eq!(first.seq, 1);
        assert_eq!(first.prompt, "first");
        assert!(!first.done);
        assert_eq!(second.seq, 2);
        assert_eq!(second.prompt, "second, wrap up");
        assert!(second.done);
    }

    #[tokio::test]
    async fn send_prompt_rejects_after_done_accepted() {
        // DW-4: once a wrap-up (done=true) prompt is accepted, every later
        // prompt is rejected — the worker closes its side of the channel when
        // the done prompt lands, so a queued post-done prompt would be acked
        // accepted=true and silently dropped.
        let mgr = control_test_manager();
        let job_id = Uuid::new_v4();
        reserve_capable(&mgr, job_id).await;

        let seq = mgr
            .send_prompt(job_id, "user", "wrap up", true)
            .await
            .unwrap();
        assert_eq!(seq, 1);

        let error = mgr
            .send_prompt(job_id, "user", "one more thing", false)
            .await
            .unwrap_err();
        assert!(
            matches!(error, OrchestratorError::ExternalWorkerTaskNotActive { .. }),
            "post-done prompt must be rejected as not-active (409), got: {error}"
        );
        assert!(
            error.to_string().contains("wrap-up already requested"),
            "rejection must name the cause: {error}"
        );
    }

    #[tokio::test]
    async fn send_prompt_rejects_when_bounded_queue_is_full() {
        // CT-4: the queue is bounded; a worker that never drains it produces
        // ControlQueueFull, not unbounded memory growth.
        let mgr = control_test_manager();
        let job_id = Uuid::new_v4();
        reserve_capable(&mgr, job_id).await;

        for index in 0..CONTROL_QUEUE_BOUND {
            mgr.send_prompt(job_id, "user", &format!("prompt {index}"), false)
                .await
                .unwrap();
        }
        let error = mgr
            .send_prompt(job_id, "user", "one too many", false)
            .await
            .unwrap_err();
        assert!(
            matches!(
                error,
                OrchestratorError::ExternalWorkerControlQueueFull { .. }
            ),
            "full queue must reject, got: {error}"
        );
    }

    #[tokio::test]
    async fn send_prompt_enforces_per_job_prompt_cap() {
        // CT-4: even a worker that drains steadily cannot absorb more than
        // MAX_CONTROL_PROMPTS_PER_JOB prompts for one job — each accepted
        // prompt costs job-event rows.
        let mgr = control_test_manager();
        let job_id = Uuid::new_v4();
        reserve_capable(&mgr, job_id).await;
        let mut rx = {
            let mut handles = mgr.active_handles.write().await;
            handles
                .get_mut(&job_id)
                .and_then(|h| h.prompt_rx.take())
                .unwrap()
        };

        for index in 0..MAX_CONTROL_PROMPTS_PER_JOB {
            mgr.send_prompt(job_id, "user", &format!("prompt {index}"), false)
                .await
                .unwrap();
            rx.try_recv().unwrap(); // keep the queue drained
        }
        let error = mgr
            .send_prompt(job_id, "user", "past the cap", false)
            .await
            .unwrap_err();
        assert!(
            matches!(
                error,
                OrchestratorError::ExternalWorkerControlQueueFull { .. }
            ),
            "per-job cap must reject, got: {error}"
        );
    }

    #[tokio::test]
    async fn close_control_queue_rejects_late_senders_and_drains() {
        // CT-2: once the read loop exits and closes the queue, late senders
        // get TaskNotActive instead of a false "queued".
        let mgr = control_test_manager();
        let job_id = Uuid::new_v4();
        reserve_capable(&mgr, job_id).await;
        mgr.send_prompt(job_id, "user", "in flight", false)
            .await
            .unwrap();

        let mut rx = {
            let mut handles = mgr.active_handles.write().await;
            handles
                .get_mut(&job_id)
                .and_then(|h| h.prompt_rx.take())
                .unwrap()
        };
        close_control_queue(job_id, &mut rx, None).await;

        let error = mgr
            .send_prompt(job_id, "user", "too late", false)
            .await
            .unwrap_err();
        assert!(
            matches!(error, OrchestratorError::ExternalWorkerTaskNotActive { .. }),
            "closed queue must reject, got: {error}"
        );
    }

    #[tokio::test]
    async fn send_prompt_concurrent_senders_preserve_seq_fifo_order() {
        // MR !1525 DI-9 (CT-10 mutation coverage): seq assignment and
        // try_send share one write-lock critical section, so N concurrent
        // senders produce exactly seqs 1..=N and the queue's FIFO order
        // matches seq order. If the lock stopped covering both, a sender
        // could interleave seq N+1 ahead of seq N in the FIFO and this test
        // would (eventually) catch the inversion.
        let mgr = std::sync::Arc::new(control_test_manager());
        let job_id = Uuid::new_v4();
        reserve_capable(&mgr, job_id).await;

        const SENDERS: u64 = 8;
        let mut tasks = Vec::new();
        for i in 0..SENDERS {
            let mgr = std::sync::Arc::clone(&mgr);
            tasks.push(tokio::spawn(async move {
                mgr.send_prompt(job_id, "user", &format!("prompt {i}"), false)
                    .await
            }));
        }
        let mut seqs = Vec::new();
        for task in tasks {
            seqs.push(task.await.unwrap().unwrap()); // safety: test
        }
        seqs.sort_unstable();
        assert_eq!(seqs, (1..=SENDERS).collect::<Vec<_>>());

        // FIFO order == seq order.
        let mut delivered = Vec::new();
        {
            let mut handles = mgr.active_handles.write().await;
            let rx = handles
                .get_mut(&job_id)
                .and_then(|h| h.prompt_rx.as_mut())
                .unwrap(); // safety: test
            while let Ok(prompt) = rx.try_recv() {
                delivered.push(prompt);
            }
        }
        assert_eq!(delivered.len(), SENDERS as usize);
        for (index, prompt) in delivered.iter().enumerate() {
            assert_eq!(
                prompt.seq,
                index as u64 + 1,
                "FIFO slot {index} holds seq {} — seq/FIFO interleave",
                prompt.seq
            );
        }
    }

    #[tokio::test]
    async fn send_prompt_fails_after_handle_removed() {
        let mgr = control_test_manager();
        let job_id = Uuid::new_v4();
        mgr.reserve_task(job_id, "harness", "user").await.unwrap();
        mgr.release_task_reservation(job_id).await;

        let result = mgr.send_prompt(job_id, "user", "too late", false).await;
        assert!(
            matches!(
                result.unwrap_err(),
                OrchestratorError::ExternalWorkerTaskNotActive { .. }
            ),
            "released reservation must reject prompts"
        );
    }

    #[test]
    fn manager_new_empty() {
        let mgr = ExternalWorkerManager::new(vec![]);
        assert!(mgr.is_empty());
        assert!(mgr.get_worker("nanocode").is_none());
    }

    #[test]
    fn manager_new_with_workers() {
        let mgr = ExternalWorkerManager::new(vec![
            ExternalWorkerConfig {
                auth_token: Some(secrecy::SecretString::from("tok")),
                ..ExternalWorkerConfig::test_config("nanocode", "ws://localhost:9090/ws/agent")
            },
            ExternalWorkerConfig {
                timeout_ms: 600_000,
                ..ExternalWorkerConfig::test_config("pebble", "ws://localhost:8443")
            },
        ]);
        assert!(!mgr.is_empty());
        assert!(mgr.get_worker("nanocode").is_some());
        assert!(mgr.get_worker("pebble").is_some());
        assert!(mgr.get_worker("unknown").is_none());
        assert_eq!(mgr.worker_names().len(), 2);
    }

    #[test]
    fn job_mode_db_roundtrip() {
        use crate::orchestrator::job_manager::JobMode;
        let ext = JobMode::External("nanocode".to_string());
        assert_eq!(ext.db_value(), "external:nanocode");
        assert_eq!(JobMode::from_db_value("external:nanocode"), ext);

        let worker = JobMode::Worker;
        assert_eq!(worker.db_value(), "worker");
        assert_eq!(JobMode::from_db_value("worker"), worker);
    }

    #[test]
    fn task_context_full_roundtrip() {
        let ctx = TaskContext {
            project_dir: Some("/workspace/myproject".to_string()),
            conversation_history: vec![
                ConversationMessage {
                    role: PromptContextRole::User,
                    content: "fix the bug".to_string(),
                },
                ConversationMessage {
                    role: PromptContextRole::Assistant,
                    content: "working on it".to_string(),
                },
            ],
            environment: [("API_KEY".to_string(), "secret123".to_string())]
                .into_iter()
                .collect(),
            user_id: "user-42".to_string(),
            metadata: [("priority".to_string(), "high".to_string())]
                .into_iter()
                .collect(),
            ..Default::default()
        };

        let json = serde_json::to_string(&ctx).unwrap();
        let deserialized: TaskContext = serde_json::from_str(&json).unwrap();

        assert_eq!(
            deserialized.project_dir,
            Some("/workspace/myproject".to_string())
        );
        assert_eq!(deserialized.conversation_history.len(), 2);
        assert_eq!(
            deserialized.conversation_history[0].role,
            PromptContextRole::User
        );
        assert_eq!(deserialized.conversation_history[0].content, "fix the bug");
        assert_eq!(
            deserialized.environment.get("API_KEY"),
            Some(&"secret123".to_string())
        );
        assert_eq!(deserialized.user_id, "user-42");
        assert_eq!(
            deserialized.metadata.get("priority"),
            Some(&"high".to_string())
        );
    }

    #[test]
    fn task_context_backward_compat() {
        let json = r#"{}"#;
        let ctx: TaskContext = serde_json::from_str(json).unwrap();

        assert_eq!(ctx.project_dir, None);
        assert!(ctx.conversation_history.is_empty());
        assert!(ctx.environment.is_empty());
        assert_eq!(ctx.user_id, "");

        assert!(ctx.metadata.is_empty());
    }

    #[test]
    fn task_context_omits_none_fields_on_wire() {
        // The TS worker bridges (kimi/opencode) distinguish an absent JSON key
        // from an explicit `null`: kimi's payload validator rejects
        // `project_dir: null` ("context.project_dir must be a string") but
        // accepts an absent key. Regression: serializing a default TaskContext
        // must not emit `"project_dir": null`.
        let ctx = TaskContext::default();
        let json = serde_json::to_string(&ctx).unwrap();
        assert!(
            !json.contains("project_dir"),
            "project_dir must be omitted when None, got: {json}"
        );
        assert!(
            !json.contains("null"),
            "no field may serialize as JSON null, got: {json}"
        );

        // Round-trip stays lossless.
        let deserialized: TaskContext = serde_json::from_str(&json).unwrap();
        assert_eq!(deserialized.project_dir, None);
    }

    #[test]
    fn task_status_enum_serde() {
        assert_eq!(
            serde_json::to_string(&ExternalTaskStatus::Success).unwrap(),
            "\"success\""
        );
        assert_eq!(
            serde_json::to_string(&ExternalTaskStatus::Failed).unwrap(),
            "\"failed\""
        );
        assert_eq!(
            serde_json::to_string(&ExternalTaskStatus::Cancelled).unwrap(),
            "\"cancelled\""
        );
        assert_eq!(
            serde_json::to_string(&ExternalTaskStatus::TimedOut).unwrap(),
            "\"timed_out\""
        );

        let success: ExternalTaskStatus = serde_json::from_str("\"success\"").unwrap();
        assert_eq!(success, ExternalTaskStatus::Success);

        let failed: ExternalTaskStatus = serde_json::from_str("\"failed\"").unwrap();
        assert_eq!(failed, ExternalTaskStatus::Failed);
        let cancelled: ExternalTaskStatus = serde_json::from_str("\"cancelled\"").unwrap();
        assert_eq!(cancelled, ExternalTaskStatus::Cancelled);
        let timed_out: ExternalTaskStatus = serde_json::from_str("\"timed_out\"").unwrap();
        assert_eq!(timed_out, ExternalTaskStatus::TimedOut);
    }

    #[test]
    fn task_status_enum_matching() {
        let success = ExternalTaskStatus::Success;
        let failed = ExternalTaskStatus::Failed;
        let cancelled = ExternalTaskStatus::Cancelled;

        assert!(matches!(success, ExternalTaskStatus::Success));
        assert!(!matches!(failed, ExternalTaskStatus::Success));
        assert!(!matches!(cancelled, ExternalTaskStatus::Success));
    }

    #[test]
    fn worker_task_status_parsing_fails_closed_on_unknown_values() {
        let job_id = Uuid::nil();
        for (raw, expected) in [
            ("success", ExternalTaskStatus::Success),
            ("failed", ExternalTaskStatus::Failed),
            // WI#751: worker lanes report honest failures as "error".
            ("error", ExternalTaskStatus::Failed),
            ("cancelled", ExternalTaskStatus::Cancelled),
            ("timed_out", ExternalTaskStatus::TimedOut),
        ] {
            assert_eq!(
                ExternalTaskStatus::from_worker_status(raw, job_id, "test-worker"),
                expected
            );
        }

        for raw in ["partial", "success\nforged", ""] {
            assert_eq!(
                ExternalTaskStatus::from_worker_status(raw, job_id, "test-worker"),
                ExternalTaskStatus::Failed
            );
        }
    }

    /// WI#751 acceptance: an `"error"` task result parses as `Failed` with no
    /// "Unrecognized" warning, while a genuinely unknown status still warns
    /// and still fails closed.
    #[test]
    #[traced_test]
    fn worker_task_status_error_alias_is_quiet_but_unknown_statuses_warn() {
        let job_id = Uuid::nil();

        assert_eq!(
            ExternalTaskStatus::from_worker_status("error", job_id, "test-worker"),
            ExternalTaskStatus::Failed
        );
        assert!(
            !logs_contain("Unrecognized external worker task status"),
            "\"error\" is a recognized failure term, not an unknown status"
        );

        assert_eq!(
            ExternalTaskStatus::from_worker_status("partial", job_id, "test-worker"),
            ExternalTaskStatus::Failed
        );
        assert!(
            logs_contain("Unrecognized external worker task status"),
            "a genuinely unknown status must still warn"
        );
    }

    #[test]
    fn load_balancer_round_robin() {
        use crate::config::WorkerEndpoint;

        let endpoints = vec![
            WorkerEndpoint {
                url: "ws://a:9090".to_string(),
                auth_token: None,
                weight: None,
            },
            WorkerEndpoint {
                url: "ws://b:9090".to_string(),
                auth_token: None,
                weight: None,
            },
            WorkerEndpoint {
                url: "ws://c:9090".to_string(),
                auth_token: None,
                weight: None,
            },
        ];
        let lb = LoadBalancer::new(endpoints, LoadBalanceStrategy::RoundRobin);

        assert_eq!(lb.acquire().url, "ws://a:9090");
        assert_eq!(lb.acquire().url, "ws://b:9090");
        assert_eq!(lb.acquire().url, "ws://c:9090");
        assert_eq!(lb.acquire().url, "ws://a:9090");
        assert_eq!(lb.acquire().url, "ws://b:9090");
        assert_eq!(lb.acquire().url, "ws://c:9090");
    }

    #[test]
    fn load_balancer_single_endpoint() {
        use crate::config::WorkerEndpoint;

        let endpoints = vec![WorkerEndpoint {
            url: "ws://only:9090".to_string(),
            auth_token: None,
            weight: None,
        }];
        let lb = LoadBalancer::new(endpoints, LoadBalanceStrategy::RoundRobin);

        for _ in 0..10 {
            assert_eq!(lb.acquire().url, "ws://only:9090");
        }
    }

    #[test]
    fn load_balancer_least_connections_picks_least_loaded() {
        // Regression for H3: LeastConnections must select by in-flight count,
        // not silently round-robin.
        // Noted in audit document for Jun 23 2026
        use crate::config::WorkerEndpoint;

        let endpoints = vec![
            WorkerEndpoint {
                url: "ws://a".to_string(),
                auth_token: None,
                weight: None,
            },
            WorkerEndpoint {
                url: "ws://b".to_string(),
                auth_token: None,
                weight: None,
            },
            WorkerEndpoint {
                url: "ws://c".to_string(),
                auth_token: None,
                weight: None,
            },
        ];
        let lb = LoadBalancer::new(endpoints, LoadBalanceStrategy::LeastConnections);

        // All zero: tie resolves to lowest index (a).
        let l0 = lb.acquire();
        assert_eq!(l0.url, "ws://a");
        assert_eq!(lb.active_for(0), 1);

        // a=1, b=0, c=0 -> pick b (lowest of the zeros).
        let l1 = lb.acquire();
        assert_eq!(l1.url, "ws://b");
        assert_eq!(lb.active_for(1), 1);

        // a=1, b=1, c=0 -> pick c.
        let l2 = lb.acquire();
        assert_eq!(l2.url, "ws://c");
        assert_eq!(lb.active_for(2), 1);

        // a=1, b=1, c=1 -> tie, lowest index a.
        let l3 = lb.acquire();
        assert_eq!(l3.url, "ws://a");
        assert_eq!(lb.active_for(0), 2);
        assert_eq!(lb.active_for(1), 1);
        assert_eq!(lb.active_for(2), 1);
    }

    #[test]
    fn load_balancer_lease_release_on_drop() {
        // Holding a lease bumps the count; dropping it restores the count so the
        // next LeastConnections pick returns to the released endpoint.
        use crate::config::WorkerEndpoint;

        let endpoints = vec![
            WorkerEndpoint {
                url: "ws://a".to_string(),
                auth_token: None,
                weight: None,
            },
            WorkerEndpoint {
                url: "ws://b".to_string(),
                auth_token: None,
                weight: None,
            },
        ];
        let lb = LoadBalancer::new(endpoints, LoadBalanceStrategy::LeastConnections);

        // Pin a load on endpoint a.
        let held = lb.acquire();
        assert_eq!(held.url, "ws://a");
        assert_eq!(lb.active_for(0), 1);

        // While a is loaded, b is preferred.
        let _b = lb.acquire();
        assert_eq!(_b.url, "ws://b");
        assert_eq!(lb.active_for(1), 1);

        // Dropping the a-lease makes a least-loaded again.
        drop(held);
        assert_eq!(lb.active_for(0), 0);

        let next = lb.acquire();
        assert_eq!(next.url, "ws://a");
        assert_eq!(lb.active_for(0), 1);
    }

    #[test]
    fn load_balancer_strategies_diverge() {
        // Concrete demonstration that H3 is fixed: the same acquire sequence
        // yields different endpoints under the two strategies.
        use crate::config::WorkerEndpoint;

        let mk = || {
            vec![
                WorkerEndpoint {
                    url: "ws://a".to_string(),
                    auth_token: None,
                    weight: None,
                },
                WorkerEndpoint {
                    url: "ws://b".to_string(),
                    auth_token: None,
                    weight: None,
                },
            ]
        };

        // RoundRobin: a, b, a, b ...
        let rr = LoadBalancer::new(mk(), LoadBalanceStrategy::RoundRobin);
        assert_eq!(rr.acquire().url, "ws://a");
        assert_eq!(rr.acquire().url, "ws://b");
        assert_eq!(rr.acquire().url, "ws://a");

        // LeastConnections with leases held: a, b, b, b ... (a stays loaded, so
        // every subsequent pick prefers the least-loaded b).
        let lc = LoadBalancer::new(mk(), LoadBalanceStrategy::LeastConnections);
        let _hold_a = lc.acquire();
        assert_eq!(_hold_a.url, "ws://a");
        assert_eq!(lc.acquire().url, "ws://b");
        assert_eq!(lc.acquire().url, "ws://b");
    }

    #[test]
    fn endpoint_lease_is_send_sync() {
        // EndpointLease must be Send+Sync so it can move into tokio::spawn on
        // the fire-and-forget path and decrement across threads on drop.
        fn assert_send_sync<T: Send + Sync>() {}
        assert_send_sync::<EndpointLease>();
    }

    #[test]
    fn build_task_context_populates_fields() {
        let env: HashMap<String, String> = [("API_KEY".to_string(), "secret".to_string())]
            .into_iter()
            .collect();
        let history = vec![ConversationMessage {
            role: PromptContextRole::User,
            content: "do the thing".to_string(),
        }];
        let meta: HashMap<String, String> = [("priority".to_string(), "high".to_string())]
            .into_iter()
            .collect();

        let ctx = build_task_context("user-1", Some("/workspace"), env, history, meta);

        assert_eq!(ctx.user_id, "user-1");
        assert_eq!(ctx.project_dir.as_deref(), Some("/workspace"));
        assert_eq!(ctx.environment.get("API_KEY").unwrap(), "secret");
        assert_eq!(ctx.conversation_history.len(), 1);
        assert_eq!(ctx.conversation_history[0].content, "do the thing");
        assert_eq!(ctx.metadata.get("priority").unwrap(), "high");
    }

    #[test]
    fn build_task_context_defaults() {
        let ctx = build_task_context("u", None, HashMap::new(), vec![], HashMap::new());

        assert_eq!(ctx.user_id, "u");
        assert!(ctx.project_dir.is_none());
        assert!(ctx.environment.is_empty());
        assert!(ctx.conversation_history.is_empty());
        assert!(ctx.metadata.is_empty());
    }

    #[tokio::test]
    async fn pool_try_acquire_empty_returns_none() {
        let pool = WorkerConnectionPool::new(2, Duration::from_secs(60));
        assert!(
            pool.try_acquire("nanocode:ws://localhost:9090")
                .await
                .is_none()
        );
    }

    #[tokio::test]
    async fn pool_evict_stale_removes_old() {
        let pool = WorkerConnectionPool::new(2, Duration::from_millis(1));
        // Pool is empty, evict should be a no-op
        pool.evict_stale().await;
        assert_eq!(pool.pool_size().await, 0);
    }

    #[tokio::test]
    async fn pool_drain_empties_all() {
        let pool = WorkerConnectionPool::new(2, Duration::from_secs(300));
        pool.drain().await;
        assert_eq!(pool.pool_size().await, 0);
    }

    #[test]
    fn manager_initializes_load_balancers() {
        use crate::config::WorkerEndpoint;

        let mgr = ExternalWorkerManager::new(vec![ExternalWorkerConfig {
            endpoints: vec![
                WorkerEndpoint {
                    url: "ws://a:9090".to_string(),
                    auth_token: None,
                    weight: None,
                },
                WorkerEndpoint {
                    url: "ws://b:9090".to_string(),
                    auth_token: None,
                    weight: None,
                },
            ],
            ..ExternalWorkerConfig::test_config("multi", "ws://fallback:9090")
        }]);

        let lb = mgr.load_balancers.get("multi").unwrap();
        assert_eq!(lb.endpoint_count(), 2);
        assert_eq!(lb.acquire().url, "ws://a:9090");
        assert_eq!(lb.acquire().url, "ws://b:9090");
        assert_eq!(lb.acquire().url, "ws://a:9090");
    }

    #[test]
    fn cleartext_classification_is_userinfo_safe_and_fails_closed() {
        // Loopback cleartext stays allowed (local worker containers).
        assert!(!is_cleartext_non_loopback("ws://127.0.0.1:9090/ws/agent"));
        assert!(!is_cleartext_non_loopback("ws://localhost/path"));
        assert!(!is_cleartext_non_loopback("ws://[::1]:9000/kimi"));
        // TLS is never "cleartext".
        assert!(!is_cleartext_non_loopback(
            "wss://worker.example.com:443/ws"
        ));
        // Remote cleartext strips the allowlist.
        assert!(is_cleartext_non_loopback("ws://worker.example.com/ws"));
        assert!(is_cleartext_non_loopback("ws://192.168.1.100:9000"));
        // MR !1521 DD-9: userinfo must not spoof a loopback classification —
        // this URL connects to agent-hub.example, not localhost.
        assert!(is_cleartext_non_loopback(
            "ws://localhost:9000@agent-hub.example/kimi"
        ));
        // Fail closed: unparseable or authority-less cleartext URLs count as
        // non-loopback rather than silently keeping tool authority.
        assert!(is_cleartext_non_loopback("ws://"));
        assert!(is_cleartext_non_loopback("ws://[::1"));
    }

    #[test]
    fn is_loopback_detects_local_hosts() {
        assert!(is_loopback("127.0.0.1"));
        assert!(is_loopback("localhost"));
        assert!(is_loopback("::1"));
        assert!(is_loopback("[::1]"));
        assert!(!is_loopback("worker.example.com"));
        assert!(!is_loopback("192.168.1.100"));
    }

    // ── WI#464: external worker liveness probe ──────────────────────

    /// Read the bound address of a fresh listener, then drop it so a
    /// subsequent dial gets `Connection refused`.
    async fn closed_loopback_addr() -> std::net::SocketAddr {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind ephemeral"); // safety: test
        let addr = listener.local_addr().expect("local addr"); // safety: test
        drop(listener);
        addr
    }

    /// Spawn a minimal `lunarwing-agent-v1` worker on a loopback port: it
    /// negotiates the offered subprotocol (as a real worker does), sends a
    /// `ready` envelope, and keeps the socket open long enough for the probe
    /// to complete the handshake.
    async fn spawn_ready_worker() -> std::net::SocketAddr {
        use futures::{SinkExt, StreamExt};
        use tokio_tungstenite::tungstenite::Message;
        use tokio_tungstenite::tungstenite::handshake::server::{ErrorResponse, Response};
        use tokio_tungstenite::tungstenite::http::HeaderValue;

        // Real workers echo the negotiated `Sec-WebSocket-Protocol`; the
        // client (connect_and_handshake) rejects a server that omits it.
        // SUBPROTOCOL is a static str, so HeaderValue cannot fail here.
        let subprotocol = HeaderValue::from_static(SUBPROTOCOL);
        // The accept callback's signature mandates Result<Response,
        // ErrorResponse> where the Err variant is a large http::Response; the
        // closure here never errors, so the lint is a false positive.
        #[allow(clippy::result_large_err)]
        let callback = move |_req: &tokio_tungstenite::tungstenite::handshake::server::Request,
                             mut response: Response| {
            response
                .headers_mut()
                .insert("Sec-WebSocket-Protocol", subprotocol.clone());
            Ok::<Response, ErrorResponse>(response)
        };

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind worker"); // safety: test
        let addr = listener.local_addr().expect("worker addr"); // safety: test
        tokio::spawn(async move {
            let Ok((stream, _)) = listener.accept().await else {
                return;
            };
            let Ok(mut ws) = tokio_tungstenite::accept_hdr_async(stream, callback).await else {
                return;
            };
            let ready = serde_json::json!({
                "id": "ready-1",
                "type": "ready",
                "timestamp": Utc::now().to_rfc3339(),
                "payload": {
                    "worker_id": "test-worker",
                    "version": "test",
                    "mode": "task",
                    "capabilities": []
                }
            });
            let _ = ws.send(Message::Text(ready.to_string().into())).await;
            // Hold the socket briefly; the probe drops its side after ready.
            let _ = ws.next().await;
        });
        addr
    }

    #[test]
    fn probe_endpoint_display_has_no_token_or_path() {
        // The display is host:port only — never the token, path or query.
        assert_eq!(
            probe_endpoint_display("ws://127.0.0.1:9000/ws/agent?token=secret"),
            "loopback:9000"
        );
        assert_eq!(
            probe_endpoint_display("ws://worker.example.com/kimi"),
            "worker.example.com:80"
        );
        assert_eq!(
            probe_endpoint_display("wss://worker.example.com/kimi"),
            "worker.example.com:443"
        );
        // No userinfo/token material leaks through the display.
        assert!(!probe_endpoint_display("ws://127.0.0.1:9000@host/ws").contains('@'));
    }

    #[tokio::test]
    async fn probe_dead_socket_is_unreachable_with_reason() {
        let addr = closed_loopback_addr().await;
        let url = format!("ws://{addr}/ws/agent");
        let result = probe_worker_endpoint("kimi", &url, None).await;
        assert!(result.is_err(), "a closed listener must be unreachable");
        // The reason names the transport failure, never a token, and carries
        // no second "External worker '<name>' connection failed" prefix
        // (MR !2118 review TM-2).
        let reason = result.unwrap_err();
        assert!(!reason.contains("Bearer"));
        assert!(
            !reason.starts_with("External worker '"),
            "reason must be the inner cause, not a re-prefixed display: {reason}"
        );
    }

    #[tokio::test]
    async fn probe_live_worker_completes_the_real_handshake() {
        let addr = spawn_ready_worker().await;
        let url = format!("ws://{addr}/ws/agent");
        // Give the accept task a moment to be listening.
        tokio::time::sleep(Duration::from_millis(50)).await;
        let result = probe_worker_endpoint("kimi", &url, Some("test-token")).await;
        assert!(
            result.is_ok(),
            "a live worker must complete the ready handshake: {result:?}"
        );
    }

    #[tokio::test]
    async fn boot_probe_records_reachable_and_unreachable_state() {
        // One live worker and one dead socket: the live one is reachable,
        // the dead one is recorded unreachable, and startup is never gated.
        let live = spawn_ready_worker().await;
        let dead = closed_loopback_addr().await;
        tokio::time::sleep(Duration::from_millis(50)).await;

        let mgr = ExternalWorkerManager::new(vec![
            ExternalWorkerConfig::test_config("live", &format!("ws://{live}/ws/agent")),
            ExternalWorkerConfig::test_config("dead", &format!("ws://{dead}/ws/agent")),
        ]);

        // The probe returns normally (it never propagates a failure).
        mgr.probe_all_workers(ProbeMode::Steady).await;

        let states = mgr.worker_probe_states();
        assert_eq!(states.len(), 2, "both workers recorded");
        let live_state = states.iter().find(|s| s.worker == "live").expect("live");
        let dead_state = states.iter().find(|s| s.worker == "dead").expect("dead");
        assert!(live_state.reachable, "live worker must read reachable");
        assert!(!dead_state.reachable, "dead worker must read unreachable");
        assert!(
            dead_state.reason.is_some(),
            "unreachable state carries a reason"
        );
    }

    #[tokio::test]
    async fn partially_degraded_worker_reports_its_dead_endpoint() {
        // MR !2118 review TM-4: one dead endpoint beside a live one must not
        // vanish.  The worker reads reachable (any-endpoint semantics) and the
        // dead endpoint is named in the outcome failures.
        let live = spawn_ready_worker().await;
        let dead = closed_loopback_addr().await;
        tokio::time::sleep(Duration::from_millis(50)).await;

        let mut config =
            ExternalWorkerConfig::test_config("kimi", &format!("ws://{live}/ws/agent"));
        config.endpoints = vec![
            WorkerEndpoint {
                url: format!("ws://{live}/ws/agent"),
                auth_token: None,
                weight: None,
            },
            WorkerEndpoint {
                url: format!("ws://{dead}/ws/agent"),
                auth_token: None,
                weight: None,
            },
        ];

        let outcome = probe_worker_config("kimi", &config.endpoints()).await;
        assert!(outcome.state.reachable, "the live endpoint wins");
        assert_eq!(outcome.failures.len(), 1, "the dead endpoint is recorded");
        assert!(
            outcome.failures[0].0.contains(&dead.port().to_string()),
            "the failure names the dead endpoint port: {:?}",
            outcome.failures[0].0
        );
    }

    #[tokio::test]
    async fn boot_liveness_probe_never_blocks_startup() {
        // MR !2118 review TM-3/TM-1: the boot sequence is a spawned task with
        // a startup grace, so the caller returns immediately and no probe has
        // run by the time the manager is handed to the agent.
        let dead = closed_loopback_addr().await;
        let mgr = ExternalWorkerManager::new(vec![ExternalWorkerConfig::test_config(
            "dead",
            &format!("ws://{dead}/ws/agent"),
        )]);
        let (shutdown_tx, _) = tokio::sync::broadcast::channel::<()>(1);

        let started = std::time::Instant::now();
        mgr.spawn_boot_liveness_probe(shutdown_tx.subscribe());
        assert!(
            started.elapsed() < Duration::from_secs(1),
            "spawning the boot probe must not wait for the grace or the dial"
        );
        assert!(
            mgr.worker_probe_states().is_empty(),
            "the grace period has not elapsed, so no probe state exists yet"
        );
    }

    #[test]
    fn boot_confirm_pass_waits_out_the_worker_startup_budget() {
        // WI#994 ask #2: the bridge Quadlets carry TimeoutStartSec=120 and the
        // split launchers wait up to 120s for the task runner socket, so the
        // pass that promotes WARN→ERROR must not fire inside that budget.  The
        // derpy pebble reports were the WARN→ERROR pair at +30s/+60s, which
        // could not distinguish a slow lane from a dead one.
        assert_eq!(WORKER_LIVENESS_BOOT_GRACE, Duration::from_secs(30));
        assert_eq!(WORKER_LIVENESS_STARTUP_BUDGET, Duration::from_secs(120));
        let confirm_at = WORKER_LIVENESS_BOOT_GRACE + boot_confirm_delay();
        assert!(
            confirm_at >= WORKER_LIVENESS_STARTUP_BUDGET,
            "the authoritative pass fired at {confirm_at:?}, inside the lane's start budget"
        );
        assert!(
            boot_confirm_delay() >= WORKER_LIVENESS_CONFIRM_DELAY,
            "the confirmation still keeps the original minimum delay"
        );
    }

    #[tokio::test]
    async fn periodic_reprobe_records_every_pass_for_a_still_dead_worker() {
        // WI#1288 ask #3: a lane that never binds produced no line after the
        // boot ERROR, because the periodic pass only logged a transition.  The
        // pass must keep recording state (and now reports continued refusal)
        // rather than going silent.
        let dead = closed_loopback_addr().await;
        let mgr = ExternalWorkerManager::new(vec![ExternalWorkerConfig::test_config(
            "pebble",
            &format!("ws://{dead}/ws/agent"),
        )]);

        mgr.periodic_reprobe().await;
        let first = mgr.worker_probe_states();
        assert_eq!(first.len(), 1, "the pass records the worker");
        assert!(!first[0].reachable, "a dead lane reads unreachable");

        mgr.periodic_reprobe().await;
        let second = mgr.worker_probe_states();
        assert_eq!(second.len(), 1, "a second pass still records the worker");
        assert!(
            !second[0].reachable,
            "continued refusal stays visible instead of vanishing"
        );
    }

    #[tokio::test]
    async fn dead_worker_still_lets_dispatch_report_connection_failed() {
        // The probe does not disable the worker or change dispatch: the first
        // dispatch to a dead worker still returns ExternalWorkerConnectionFailed.
        let dead = closed_loopback_addr().await;
        let config = ExternalWorkerConfig::test_config("dead", &format!("ws://{dead}/ws/agent"));
        let mgr = ExternalWorkerManager::new(vec![config]);

        let job_id = Uuid::new_v4();
        let result = mgr
            .execute_task(job_id, "dead", "hello", None, true, TaskContext::default())
            .await;

        match result {
            Err(OrchestratorError::ExternalWorkerConnectionFailed { worker_name, .. }) => {
                assert_eq!(worker_name, "dead");
            }
            other => panic!("expected ExternalWorkerConnectionFailed, got {other:?}"),
        }
    }
}
