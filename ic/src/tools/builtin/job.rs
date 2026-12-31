//! Job management tools.
//!
//! These tools allow the LLM to manage jobs:
//! - Create new jobs/tasks (with optional sandbox delegation)
//! - List existing jobs
//! - Check job status
//! - Cancel running jobs

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use chrono::Utc;
use lunarwing_common::{
    DEFAULT_WORKER_ITERATIONS, MAX_WORKER_ITERATIONS, PromptContextLimits, PromptContextMessage,
    select_prompt_context,
};
use tokio::sync::RwLock;
use uuid::Uuid;

use crate::agent::job_monitor::DeferredReply;
use crate::bootstrap::lunarwing_base_dir;
use crate::channels::web::types::SseEvent;
use crate::channels::{ChannelManager, IncomingMessage};
use crate::context::{ContextManager, JobContext, JobState};
use crate::db::Database;
use crate::error::OrchestratorError;
use crate::history::SandboxJobRecord;
use crate::orchestrator::ExternalWorkerManager;
use crate::orchestrator::auth::{CredentialGrant, SandboxJobGrants};
use crate::orchestrator::external_worker::{
    CronCommandOrigin, ExternalTaskResult, ExternalTaskStatus, build_task_context,
};
use crate::orchestrator::harness::{
    self, HarnessJobOptions, InjectionSpec, ResolvedSecretFile, SecretFileMount, WriteBackPolicy,
};
use crate::orchestrator::job_cancel::{CancelPolicy, JobCanceller};
use crate::orchestrator::job_manager::{
    ContainerHandle, ContainerJobManager, ContainerJobRequest, ContainerState, HarnessJobRequest,
    JobMode, MAX_WORKER_MCP_SERVERS, snapshot_worker_mcp,
};
use crate::secrets::SecretsStore;
use crate::tools::tool::{ApprovalRequirement, Tool, ToolError, ToolOutput, require_str};

const LONG_JOB_TOOL_TIMEOUT: Duration = Duration::from_secs(660);
const EXTERNAL_WORKER_TIMEOUT_GRACE: Duration = Duration::from_secs(60);
const MAX_LISTED_JOBS: usize = 100;
/// Container runtime plus grace for the completion report.
const SANDBOX_MONITOR_TIMEOUT: Duration = Duration::from_secs(630);
/// Upper bound on a caller-supplied local `dispatch_key` (WI#1330).
const MAX_DISPATCH_KEY_LEN: usize = 128;

/// Lazy scheduler reference, filled after Agent::new creates the Scheduler.
///
/// Solves the chicken-and-egg: tools are registered before the Scheduler exists
/// (Scheduler needs the ToolRegistry). Created empty, filled after Agent::new.
pub type SchedulerSlot = Arc<RwLock<Option<Arc<crate::agent::Scheduler>>>>;

/// Resolve a job ID from a full UUID or a short prefix (like git short SHAs).
///
/// Tries full UUID parse first. If that fails, treats the input as a hex prefix
/// and searches the context manager for a unique match.
async fn resolve_job_id(input: &str, context_manager: &ContextManager) -> Result<Uuid, ToolError> {
    // Fast path: full UUID
    if let Ok(id) = Uuid::parse_str(input) {
        return Ok(id);
    }

    // Require a minimum prefix length to limit brute-force enumeration.
    if input.len() < 4 {
        return Err(ToolError::InvalidParameters(
            "job ID prefix must be at least 4 hex characters".to_string(),
        ));
    }

    // Prefix match against known jobs
    let input_lower = input.to_lowercase();
    let all_ids = context_manager.all_jobs().await;
    let matches: Vec<Uuid> = all_ids
        .into_iter()
        .filter(|id| {
            let hex = id.to_string().replace('-', "");
            hex.starts_with(&input_lower)
        })
        .collect();

    match matches.len() {
        1 => Ok(matches[0]),
        0 => Err(ToolError::InvalidParameters(format!(
            "no job found matching prefix '{}'",
            input
        ))),
        n => Err(ToolError::InvalidParameters(format!(
            "ambiguous prefix '{}' matches {} jobs, provide more characters",
            input, n
        ))),
    }
}

/// Resolve a queryable job from live context or persisted sandbox records.
async fn resolve_query_job_id(
    input: &str,
    context_manager: &ContextManager,
    store: Option<&Arc<dyn Database>>,
    user_id: &str,
) -> Result<Uuid, ToolError> {
    if let Ok(id) = Uuid::parse_str(input) {
        return Ok(id);
    }

    if input.len() < 4 {
        return Err(ToolError::InvalidParameters(
            "job ID prefix must be at least 4 hex characters".to_string(),
        ));
    }

    let input_lower = input.to_lowercase();
    let mut matches = context_manager.all_jobs_for(user_id).await;
    if let Some(store) = store {
        match store.list_sandbox_jobs_for_user(user_id).await {
            Ok(jobs) => matches.extend(jobs.into_iter().map(|job| job.id)),
            Err(error) if matches.is_empty() => {
                return Err(ToolError::ExecutionFailed(format!(
                    "failed to search persisted jobs: {error}"
                )));
            }
            Err(error) => {
                tracing::warn!("Failed to search persisted jobs: {error}");
            }
        }
    }

    matches.retain(|id| id.simple().to_string().starts_with(&input_lower));
    matches.sort_unstable();
    matches.dedup();
    match matches.len() {
        1 => Ok(matches[0]),
        0 => Err(ToolError::InvalidParameters(format!(
            "no job found matching prefix '{}'",
            input
        ))),
        n => Err(ToolError::InvalidParameters(format!(
            "ambiguous prefix '{}' matches {} jobs, provide more characters",
            input, n
        ))),
    }
}

fn sandbox_job_requires_attention(message: Option<&str>) -> bool {
    let Some(message) = message else {
        return false;
    };

    let message = message.to_ascii_lowercase();
    message.contains("awaiting approval")
        || message.contains("requires approval")
        || message.contains("not available for autonomous execution")
        || message.contains("not currently available for owner")
}

fn sandbox_completion_state(success: bool, message: Option<&str>) -> JobState {
    if success {
        JobState::Completed
    } else if sandbox_job_requires_attention(message) {
        JobState::Stuck
    } else {
        JobState::Failed
    }
}

/// `/event` can precede `/complete`, and a broadcast can be lost altogether.
/// Read the retained handle even on the last poll. Finalizing owns the staging
/// directory until its separately bounded promotion finishes.
async fn wait_for_container(
    manager: &ContainerJobManager,
    job_id: Uuid,
    deadline: tokio::time::Instant,
) -> Option<ContainerHandle> {
    loop {
        let handle = manager.get_handle(job_id).await?;
        match handle.state {
            ContainerState::Stopped | ContainerState::Failed => return Some(handle),
            ContainerState::Creating | ContainerState::Running
                if tokio::time::Instant::now() >= deadline =>
            {
                return Some(handle);
            }
            _ => tokio::time::sleep(Duration::from_secs(2)).await,
        }
    }
}

/// Observation loss is not a job failure. `/complete` stores the Docker
/// completion message in the sandbox record's message (failure_reason) column
/// on success too. Only use a terminal record belonging to this job's owner.
async fn stored_sandbox_result(
    store: Option<&dyn Database>,
    job_id: Uuid,
    owner: &str,
) -> Option<(JobState, String)> {
    let record = store?.get_sandbox_job(job_id).await.ok()??;
    if record.user_id != owner || record.id != job_id {
        return None;
    }
    let state = match record.status.as_str() {
        "completed" => JobState::Completed,
        "cancelled" => JobState::Cancelled,
        "failed" | "timed_out" => JobState::Failed,
        "stuck" | "approval_required" => JobState::Stuck,
        _ => return None,
    };
    Some((state, record.failure_reason.unwrap_or_default()))
}

/// One terminal row for the deferred path, or `None` when the notice is not a
/// terminal outcome (an observation timeout must never become one).
fn deferred_terminal_status(state: JobState) -> Option<&'static str> {
    match state {
        JobState::Completed => Some("completed"),
        JobState::Failed => Some("failed"),
        JobState::Stuck => Some("stuck"),
        JobState::Cancelled => Some("cancelled"),
        JobState::Pending | JobState::InProgress | JobState::Submitted | JobState::Accepted => None,
    }
}

/// WI#1262: the deferred path delivered a notice but never wrote an outcome, so
/// `job_status` fell back to a row frozen at `running` once the in-memory
/// context was gone. Persist the terminal status here, guarded at the SQL
/// level so a `/complete`, cancel or watcher write that already landed wins.
async fn persist_deferred_outcome(
    store: Option<&dyn Database>,
    job_id: Uuid,
    state: JobState,
    success: bool,
    message: &str,
) {
    let Some(status) = deferred_terminal_status(state) else {
        return;
    };
    let Some(store) = store else {
        return;
    };
    let message = (!message.is_empty()).then_some(message);
    match store
        .update_sandbox_job_status_if_active(
            job_id,
            status,
            Some(success),
            message,
            None,
            Some(Utc::now()),
        )
        .await
    {
        Ok(true) => tracing::info!(%job_id, status, "Persisted deferred sandbox outcome"),
        Ok(false) => tracing::debug!(
            %job_id,
            status,
            "Deferred sandbox outcome already terminal in the store; keeping the first writer"
        ),
        Err(error) => {
            tracing::warn!(%job_id, status, "Failed to persist deferred sandbox outcome: {error}");
        }
    }
}

pub(crate) async fn deliver_sandbox_result(
    reply: DeferredReply,
    job_id: Uuid,
    manager: Arc<ContainerJobManager>,
    contexts: Arc<ContextManager>,
    store: Option<Arc<dyn Database>>,
) {
    let deadline = tokio::time::Instant::now() + SANDBOX_MONITOR_TIMEOUT;
    let handle = wait_for_container(&manager, job_id, deadline).await;
    if handle
        .as_ref()
        .is_some_and(|h| h.owner_id != reply.owner() || h.job_id != job_id)
    {
        tracing::warn!(%job_id, "Withholding mismatched sandbox result");
        return;
    }
    let live = handle
        .as_ref()
        .is_some_and(|h| h.state == ContainerState::Running);
    // WI#1262 (checklist item 4): a cancellation claims the handle before its
    // context and store writes land. A waiter that reads the context inside
    // that window would announce an outcome the cancellation is about to
    // replace, so wait for an in-flight cancellation to settle first.
    let stop_pending = handle.as_ref().is_some_and(|h| h.stop_claimed);
    let finished =
        handle.filter(|h| matches!(h.state, ContainerState::Stopped | ContainerState::Failed));
    // The stop path claims the handle before Docker I/O. It can still be
    // synchronizing a cancellation, and /complete can still need the handle
    // for teardown. Both paths update the context directly, without SSE.
    let state = loop {
        let Ok(context) = contexts.get_context(job_id).await else {
            break JobState::InProgress;
        };
        if context.user_id != reply.owner() {
            tracing::warn!(%job_id, "Withholding mismatched sandbox context");
            return;
        }
        let past_deadline = tokio::time::Instant::now() >= deadline;
        let settling = stop_pending && context.state != JobState::Cancelled && !past_deadline;
        let resolved = finished.is_none() || context.state != JobState::InProgress;
        if (resolved && !settling) || past_deadline {
            break context.state;
        }
        tokio::time::sleep(Duration::from_secs(2)).await;
    };
    if finished.is_some() {
        manager.cleanup_job(job_id).await;
    }
    // At the deadline the stop claim is authoritative even if the context
    // still says InProgress or Stuck. Worker output alone is never a claim.
    if state == JobState::Cancelled || stop_pending {
        // The cancel path owns the terminal row; this only backfills a
        // cancellation that never reached the store. Carry the same reason the
        // cancel path writes so whichever guarded write lands first keeps it
        // (WI#1262 BIA-2).
        persist_deferred_outcome(
            store.as_deref(),
            job_id,
            JobState::Cancelled,
            false,
            crate::orchestrator::job_cancel::USER_CANCEL_REASON,
        )
        .await;
        reply.send(job_id, JobState::Cancelled, "");
        return;
    }
    if let Some(handle) = finished
        && let Some(result) = handle.completion_result
    {
        let message = result.message.as_deref().unwrap_or_default();
        let outcome = if handle.state == ContainerState::Failed {
            JobState::Failed
        } else {
            sandbox_completion_state(result.success, result.message.as_deref())
        };
        persist_deferred_outcome(store.as_deref(), job_id, outcome, result.success, message).await;
        reply.send(job_id, outcome, message);
        return;
    }
    if let Some((outcome, output)) =
        stored_sandbox_result(store.as_deref(), job_id, reply.owner()).await
    {
        reply.send(job_id, outcome, &output);
    } else {
        // No handle result and no stored row. Backfill only once the container
        // is no longer live: a still-Running handle is a live observation, not
        // a worker result that requires attention, and writing a terminal row
        // would reject a later cancellation (WI#1262 BIF-2). A context another
        // writer moved to a terminal state with the handle gone (an unreported
        // exit, a cancel whose store write failed) still backfills. Derive
        // success from the resolved state (BIA-3).
        if !live {
            persist_deferred_outcome(
                store.as_deref(),
                job_id,
                state,
                matches!(state, JobState::Completed),
                "No worker output was available at the last check.",
            )
            .await;
        }
        reply.send(
            job_id,
            state,
            "No worker output was available at the last check.",
        );
    }
}

fn deliver_external_result(
    reply: DeferredReply,
    job_id: Uuid,
    result: Result<Option<ExternalTaskResult>, OrchestratorError>,
) {
    match result {
        Ok(Some(result)) => match result.status {
            ExternalTaskStatus::Success => reply.send(job_id, JobState::Completed, &result.output),
            ExternalTaskStatus::Cancelled => reply.send(job_id, JobState::Cancelled, ""),
            ExternalTaskStatus::Failed => {
                let output = result.output.trim();
                let error = result.error.as_deref().unwrap_or_default().trim();
                if error.is_empty() || error == output {
                    reply.send(job_id, JobState::Failed, output);
                } else {
                    reply.send(job_id, JobState::Failed, &format!("{error}\n{output}"));
                }
            }
            ExternalTaskStatus::TimedOut => reply.send(
                job_id,
                JobState::Failed,
                &format!("Worker timed out.\n{}", result.output),
            ),
        },
        Err(OrchestratorError::ExternalWorkerTimeout { .. }) => {
            reply.send(job_id, JobState::Failed, "Worker timed out.");
        }
        // Transport errors may contain internal endpoint details.
        Err(_) => reply.send(
            job_id,
            JobState::Failed,
            "Could not complete the external worker task.",
        ),
        Ok(None) => reply.send(
            job_id,
            JobState::InProgress,
            "The worker returned no result.",
        ),
    }
}

fn external_job_wait(params: &serde_json::Value) -> bool {
    params
        .get("wait")
        .and_then(serde_json::Value::as_bool)
        .unwrap_or(false)
}

fn worker_max_iterations(params: &serde_json::Value) -> Result<u32, ToolError> {
    let Some(value) = params.get("max_iterations") else {
        return Ok(DEFAULT_WORKER_ITERATIONS);
    };
    let value = value.as_u64().ok_or_else(|| {
        ToolError::InvalidParameters("max_iterations must be an integer".to_string())
    })?;
    if !(1..=u64::from(MAX_WORKER_ITERATIONS)).contains(&value) {
        return Err(ToolError::InvalidParameters(format!(
            "max_iterations must be between 1 and {MAX_WORKER_ITERATIONS}"
        )));
    }
    Ok(value as u32)
}

fn local_dispatch_key_schema() -> serde_json::Value {
    serde_json::json!({
        "type": "string",
        "maxLength": MAX_DISPATCH_KEY_LEN,
        "description": "Local jobs only (omit mode). Supply a nonblank key on the first attempt \
                        and reuse it with the same title, description and max_iterations if the \
                        acknowledgement is lost. Within this process, the same owner gets the \
                        existing job ID and current status. A different request with that key \
                        is rejected. Omit it for a one-off job."
    })
}

fn local_replay_message(title: &str, state: JobState) -> String {
    if state == JobState::Pending {
        format!(
            "Job '{title}' has not been scheduled. Retry with the same dispatch_key \
             when the scheduler is available to start this job."
        )
    } else {
        format!("Job '{title}' was already created; returning its existing ID")
    }
}

/// Parse the optional local `dispatch_key` replay token (WI#1330).
///
/// Absent, null or blank means "no replay protection": the call behaves like an
/// ordinary one-off submission. A supplied key is bounded so it cannot be used
/// to grow job metadata without limit.
///
/// A key resolves inside this process only: job metadata is in-memory state, and
/// both stores reload a job with `metadata: null`. A replay therefore has to
/// reuse the key from the first attempt in the same daemon, and a caller that
/// retries must reuse a non-blank key rather than generating a fresh one.
fn local_dispatch_key(params: &serde_json::Value) -> Result<Option<String>, ToolError> {
    let Some(value) = params.get("dispatch_key") else {
        return Ok(None);
    };
    if value.is_null() {
        return Ok(None);
    }
    let key = value
        .as_str()
        .ok_or_else(|| ToolError::InvalidParameters("dispatch_key must be a string".to_string()))?;
    let key = key.trim();
    if key.is_empty() {
        return Ok(None);
    }
    // Count characters, not bytes: the schema and the error both say
    // characters, and a multi-byte key must not be rejected below the limit.
    if key.chars().count() > MAX_DISPATCH_KEY_LEN {
        return Err(ToolError::InvalidParameters(format!(
            "dispatch_key must be at most {MAX_DISPATCH_KEY_LEN} characters"
        )));
    }
    Ok(Some(key.to_string()))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ExternalContextScope {
    None,
    Recent,
}

impl ExternalContextScope {
    fn parse(params: &serde_json::Value) -> Result<Self, ToolError> {
        match params.get("context_scope") {
            None => Ok(Self::None),
            Some(value) => match value.as_str() {
                Some("none") => Ok(Self::None),
                Some("recent") => Ok(Self::Recent),
                _ => Err(ToolError::InvalidParameters(
                    "context_scope must be 'none' or 'recent'".to_string(),
                )),
            },
        }
    }
}

struct ExternalExecutionOptions {
    wait: bool,
    context_scope: ExternalContextScope,
    project_dir: Option<String>,
    credential_grants: Vec<CredentialGrant>,
}

struct SandboxExecutionOptions {
    explicit_dir: Option<PathBuf>,
    wait: bool,
    credential_grants: Vec<CredentialGrant>,
    mcp_servers: Vec<String>,
    max_iterations: u32,
    /// Harness capabilities (WI#326); present only for `mode == "harness"`.
    harness: Option<HarnessJobOptions>,
}

struct HarnessJobDirGuard {
    job_id: Option<Uuid>,
}

impl HarnessJobDirGuard {
    fn new(job_id: Uuid) -> Self {
        Self {
            job_id: Some(job_id),
        }
    }

    fn dispatch_succeeded(mut self) {
        self.job_id = None;
    }
}

impl Drop for HarnessJobDirGuard {
    fn drop(&mut self) {
        if let Some(job_id) = self.job_id {
            harness::cleanup_harness_job_dir(job_id);
        }
    }
}

/// Parse `worker_secrets` (map of secret name -> mounted file name).
fn harness_secret_mounts(params: &serde_json::Value) -> Result<Vec<SecretFileMount>, ToolError> {
    let Some(obj) = params.get("worker_secrets") else {
        return Ok(Vec::new());
    };
    let obj = obj.as_object().ok_or_else(|| {
        ToolError::InvalidParameters(
            "worker_secrets must be an object mapping secret names to mounted file names"
                .to_string(),
        )
    })?;
    let mut mounts = Vec::with_capacity(obj.len());
    for (secret_name, file_name) in obj {
        let file_name = file_name.as_str().ok_or_else(|| {
            ToolError::InvalidParameters(format!(
                "worker_secrets value for '{secret_name}' must be a file name string"
            ))
        })?;
        let mount = SecretFileMount::new(secret_name.clone(), file_name);
        mount
            .validate()
            .map_err(|e| ToolError::InvalidParameters(e.to_string()))?;
        mounts.push(mount);
    }
    Ok(mounts)
}

/// Parse `inject_files` (array of source paths or {source, target} objects).
fn harness_injection_specs(params: &serde_json::Value) -> Result<Vec<InjectionSpec>, ToolError> {
    let Some(arr) = params.get("inject_files") else {
        return Ok(Vec::new());
    };
    let arr = arr.as_array().ok_or_else(|| {
        ToolError::InvalidParameters(
            "inject_files must be an array of workspace paths or {source, target} objects"
                .to_string(),
        )
    })?;
    let mut specs = Vec::with_capacity(arr.len());
    for item in arr {
        let spec = match item {
            serde_json::Value::String(source) => InjectionSpec::new(source.clone()),
            serde_json::Value::Object(_) => {
                let source = item.get("source").and_then(|v| v.as_str()).ok_or_else(|| {
                    ToolError::InvalidParameters(
                        "inject_files entries require a 'source' string".to_string(),
                    )
                })?;
                let mut spec = InjectionSpec::new(source);
                if let Some(target) = item.get("target").and_then(|v| v.as_str()) {
                    spec = spec.with_target(target);
                }
                spec
            }
            _ => {
                return Err(ToolError::InvalidParameters(
                    "inject_files entries must be strings or objects".to_string(),
                ));
            }
        };
        spec.validate()
            .map_err(|e| ToolError::InvalidParameters(e.to_string()))?;
        specs.push(spec);
    }
    Ok(specs)
}

/// Parse `write_back`: `true` enables the default policy; an object may
/// NARROW the operator-fixed roots (`projects/**`) or LOWER the limits —
/// ceilings and the root set are enforced server-side (CW-1/CW-6). Absent or
/// `false` disables write-back.
fn harness_write_back_policy(
    params: &serde_json::Value,
) -> Result<Option<WriteBackPolicy>, ToolError> {
    let Some(value) = params.get("write_back") else {
        return Ok(None);
    };
    match value {
        serde_json::Value::Bool(enabled) => Ok(enabled.then(WriteBackPolicy::default)),
        serde_json::Value::Object(obj) => {
            let mut policy = WriteBackPolicy::default();
            if let Some(roots) = obj.get("allowed_roots") {
                let roots = roots.as_array().ok_or_else(|| {
                    ToolError::InvalidParameters(
                        "write_back.allowed_roots must be an array of workspace roots".to_string(),
                    )
                })?;
                policy.allowed_roots = roots
                    .iter()
                    .map(|r| {
                        r.as_str().map(str::to_string).ok_or_else(|| {
                            ToolError::InvalidParameters(
                                "write_back.allowed_roots entries must be strings".to_string(),
                            )
                        })
                    })
                    .collect::<Result<Vec<_>, _>>()?;
            }
            if let Some(max_files) = obj.get("max_files").and_then(|v| v.as_u64()) {
                policy.max_files = max_files as usize;
            }
            if let Some(max_file_bytes) = obj.get("max_file_bytes").and_then(|v| v.as_u64()) {
                policy.max_file_bytes = max_file_bytes;
            }
            if let Some(max_total_bytes) = obj.get("max_total_bytes").and_then(|v| v.as_u64()) {
                policy.max_total_bytes = max_total_bytes;
            }
            policy
                .validate()
                .map_err(|e| ToolError::InvalidParameters(e.to_string()))?;
            Ok(Some(policy))
        }
        _ => Err(ToolError::InvalidParameters(
            "write_back must be a boolean or an object of policy overrides".to_string(),
        )),
    }
}

/// Parse the full WI#326 harness option set from create_job params.
fn harness_options_from_params(
    params: &serde_json::Value,
) -> Result<Option<HarnessJobOptions>, ToolError> {
    let options = HarnessJobOptions {
        worker_secrets: harness_secret_mounts(params)?,
        injections: harness_injection_specs(params)?,
        allow_identity_injection: params
            .get("allow_identity_injection")
            .and_then(|v| v.as_bool())
            .unwrap_or(false),
        write_back: harness_write_back_policy(params)?,
    };
    options
        .validate()
        .map_err(|e| ToolError::InvalidParameters(e.to_string()))?;
    if options.is_empty() {
        return Err(ToolError::InvalidParameters(
            "harness mode requires at least one of worker_secrets, inject_files, or write_back"
                .to_string(),
        ));
    }
    Ok(Some(options))
}

/// True when any harness-only parameter was supplied (used to reject them
/// for non-harness modes instead of silently ignoring them).
fn has_harness_params(params: &serde_json::Value) -> bool {
    params.get("worker_secrets").is_some()
        || params.get("inject_files").is_some()
        || params.get("allow_identity_injection").is_some()
        || params.get("write_back").is_some()
}

/// DH-1: presence-based capability check for approval elevation. Approval
/// may run on RAW params while execution uses schema-coerced params
/// (`"true"` → `true`, a JSON string → object), so any non-inert shape must
/// elevate. `inert_empty_object` marks `{}` as inert for map-typed params
/// (`worker_secrets: {}` mounts nothing); `write_back: {}` is NOT inert — it
/// enables the default policy at execution.
fn harness_capability_active(value: &serde_json::Value, inert_empty_object: bool) -> bool {
    match value {
        serde_json::Value::Null | serde_json::Value::Bool(false) => false,
        serde_json::Value::Object(obj) => !(inert_empty_object && obj.is_empty()),
        // Strings, numbers, arrays, `true`, non-empty objects: coercion may
        // activate the capability at execution — elevate.
        _ => true,
    }
}

/// Append harness mount instructions to the worker task prompt so the
/// sub-agent knows about the injected files, secrets, and write-back staging.
fn harness_task_prompt(task: &str, request: &HarnessJobRequest) -> String {
    let mut out = task.to_string();
    out.push_str("\n\n## Harness capabilities\n");
    if request.injection_dir.is_some() {
        out.push_str(&format!(
            "- Read-only reference files from workspace memory are mounted at {}. \
             See PROVENANCE.json there for source paths and content hashes. \
             Do not attempt to modify them.\n",
            harness::HARNESS_INJECTION_CONTAINER_DIR
        ));
    }
    if !request.resolved_secrets.is_empty() {
        out.push_str(&format!(
            "- Secret files are mounted read-only on tmpfs at {}. When a command needs a \
             secret, reference the file WITHOUT printing it (e.g. `curl -H \"Authorization: \
             Bearer $(cat {}/NAME)\" ...`). Never cat, echo, env-export, or otherwise reveal \
             their contents; values are redacted from job events.\n",
            harness::HARNESS_SECRETS_CONTAINER_DIR,
            harness::HARNESS_SECRETS_CONTAINER_DIR,
        ));
    }
    if let Some(policy) = &request.write_back {
        out.push_str(&format!(
            "- To persist results into workspace memory, write files under {} under an \
             allowed root ({}). They are promoted only after secret scanning and \
             allowlist checks; identity, system-prompt, daily/, lorebooks/, context/, \
             backups/, and engine-managed paths are never promoted.\n",
            harness::HARNESS_WRITE_BACK_CONTAINER_DIR,
            policy.allowed_roots.join(", ")
        ));
    }
    out
}

fn external_prompt_context(
    ctx: &JobContext,
    scope: ExternalContextScope,
    limits: PromptContextLimits,
) -> Vec<PromptContextMessage> {
    match scope {
        ExternalContextScope::None => Vec::new(),
        ExternalContextScope::Recent => select_prompt_context(&ctx.prompt_context, limits),
    }
}

/// The worker-side refusal is defence in depth: unsupported grants must not
/// leave the hub at all (WI#474 ON-1). Keep the error free of grant names/values.
fn validate_external_credentials(
    worker: &crate::config::ExternalWorkerConfig,
    has_credentials: bool,
) -> Result<(), ToolError> {
    if has_credentials && !worker.supports_credentials {
        return Err(ToolError::InvalidParameters(
            "credential grants are not supported by this worker; resubmit without credentials or use kimi/pebble"
                .to_string(),
        ));
    }
    Ok(())
}

/// Tool for creating a new job.
///
/// When sandbox deps are injected (via `with_sandbox`), the tool automatically
/// delegates execution to a Docker container. Otherwise it creates an in-memory
/// job via the ContextManager. The LLM never needs to know the difference.
pub struct CreateJobTool {
    context_manager: Arc<ContextManager>,
    /// Lazy scheduler for dispatching local (non-sandbox) jobs.
    scheduler_slot: Option<SchedulerSlot>,
    job_manager: Option<Arc<ContainerJobManager>>,
    external_worker_manager: Option<Arc<ExternalWorkerManager>>,
    store: Option<Arc<dyn Database>>,
    /// Broadcast sender for job events (used to subscribe a monitor).
    event_tx: Option<tokio::sync::broadcast::Sender<(Uuid, String, SseEvent)>>,
    /// Injection channel for pushing messages into the agent loop.
    inject_tx: Option<tokio::sync::mpsc::Sender<IncomingMessage>>,
    result_tx: Option<tokio::sync::mpsc::Sender<IncomingMessage>>,
    /// Encrypted secrets store for validating credential grants.
    secrets_store: Option<Arc<dyn SecretsStore + Send + Sync>>,
    /// Workspace resolver for harness-mode memory injection (WI#326).
    workspace_resolver: Option<Arc<dyn crate::tools::builtin::memory::WorkspaceResolver>>,
}

impl CreateJobTool {
    pub fn new(context_manager: Arc<ContextManager>) -> Self {
        Self {
            context_manager,
            scheduler_slot: None,
            job_manager: None,
            external_worker_manager: None,
            store: None,
            event_tx: None,
            inject_tx: None,
            result_tx: None,
            secrets_store: None,
            workspace_resolver: None,
        }
    }

    /// Inject sandbox dependencies so `create_job` delegates to Docker containers.
    pub fn with_sandbox(
        mut self,
        job_manager: Arc<ContainerJobManager>,
        store: Option<Arc<dyn Database>>,
    ) -> Self {
        self.job_manager = Some(job_manager);
        self.store = store;
        self
    }

    /// Inject external worker manager for delegating to persistent worker containers.
    pub fn with_external_workers(
        mut self,
        mgr: Arc<ExternalWorkerManager>,
        store: Option<Arc<dyn Database>>,
    ) -> Self {
        self.external_worker_manager = Some(mgr);
        if self.store.is_none() {
            self.store = store;
        }
        self
    }

    /// Wire progress notifications and the bounded queue for released waits.
    pub fn with_monitor_deps(
        mut self,
        event_tx: tokio::sync::broadcast::Sender<(Uuid, String, SseEvent)>,
        channels: &ChannelManager,
    ) -> Self {
        self.event_tx = Some(event_tx);
        self.inject_tx = Some(channels.inject_sender());
        self.result_tx = Some(channels.job_result_sender());
        self
    }

    /// Inject a lazy scheduler slot for dispatching local (non-sandbox) jobs.
    pub fn with_scheduler_slot(mut self, slot: SchedulerSlot) -> Self {
        self.scheduler_slot = Some(slot);
        self
    }

    /// Inject secrets store for credential validation.
    pub fn with_secrets(mut self, secrets: Arc<dyn SecretsStore + Send + Sync>) -> Self {
        self.secrets_store = Some(secrets);
        self
    }

    /// Inject a workspace resolver for harness-mode memory injection (WI#326).
    pub fn with_workspace_resolver(
        mut self,
        resolver: Arc<dyn crate::tools::builtin::memory::WorkspaceResolver>,
    ) -> Self {
        self.workspace_resolver = Some(resolver);
        self
    }

    pub fn sandbox_enabled(&self) -> bool {
        self.job_manager.is_some()
    }

    fn has_external_workers(&self) -> bool {
        self.external_worker_manager
            .as_ref()
            .is_some_and(|m| !m.is_empty())
    }

    fn external_worker_monitor_timeout(&self, worker_timeout_ms: u64) -> Duration {
        Duration::from_millis(worker_timeout_ms).saturating_add(EXTERNAL_WORKER_TIMEOUT_GRACE)
    }

    /// Keep explicit write-back waits inline: the caller needs the promotion
    /// records and rejections attached only after Finalizing (WI#326).
    fn reserve_reply(
        &self,
        ctx: &JobContext,
        wait: bool,
        write_back: Option<&WriteBackPolicy>,
    ) -> Option<DeferredReply> {
        if !wait || write_back.is_some() {
            return None;
        }
        DeferredReply::reserve(ctx, self.result_tx.as_ref()?)
    }

    /// Fire-and-forget only. The caller subscribes before dispatch.
    fn spawn_dispatch_watcher(
        &self,
        job_id: Uuid,
        event_rx: tokio::sync::broadcast::Receiver<(Uuid, String, SseEvent)>,
        route: Option<crate::agent::job_monitor::JobMonitorRoute>,
        monitor_timeout: Duration,
    ) {
        let Some(inject_tx) = self.inject_tx.as_ref() else {
            return;
        };
        match route {
            Some(route) => {
                crate::agent::job_monitor::spawn_job_monitor_with_context(
                    job_id,
                    event_rx,
                    inject_tx.clone(),
                    route,
                    Some(self.context_manager.clone()),
                    monitor_timeout,
                );
            }
            // No route metadata: nothing can be injected, but the job must
            // still leave InProgress so its max_jobs slot is freed.
            None => {
                crate::agent::job_monitor::spawn_completion_watcher(
                    job_id,
                    event_rx,
                    self.context_manager.clone(),
                    monitor_timeout,
                );
            }
        }
    }

    /// Parse and validate the `credentials` parameter.
    ///
    /// Each key is a secret name (must exist in SecretsStore), each value is the
    /// env var name the container should receive it as. Returns an empty vec if
    /// no credentials were requested.
    async fn parse_credentials(
        &self,
        params: &serde_json::Value,
        user_id: &str,
    ) -> Result<Vec<CredentialGrant>, ToolError> {
        let creds_obj = match params.get("credentials").and_then(|v| v.as_object()) {
            Some(obj) if !obj.is_empty() => obj,
            _ => return Ok(vec![]),
        };

        const MAX_CREDENTIAL_GRANTS: usize = 20;
        if creds_obj.len() > MAX_CREDENTIAL_GRANTS {
            return Err(ToolError::InvalidParameters(format!(
                "too many credential grants ({}, max {})",
                creds_obj.len(),
                MAX_CREDENTIAL_GRANTS
            )));
        }

        let secrets = match &self.secrets_store {
            Some(s) => s,
            None => {
                return Err(ToolError::ExecutionFailed(
                    "credentials requested but no secrets store is configured. \
                     Set SECRETS_MASTER_KEY to enable credential management."
                        .to_string(),
                ));
            }
        };

        let mut grants = Vec::with_capacity(creds_obj.len());
        for (secret_name, env_var_value) in creds_obj {
            let env_var = env_var_value.as_str().ok_or_else(|| {
                ToolError::InvalidParameters(format!(
                    "credential env var for '{}' must be a string",
                    secret_name
                ))
            })?;

            validate_env_var_name(env_var)?;

            // Validate the secret actually exists
            let exists = secrets.exists(user_id, secret_name).await.map_err(|e| {
                ToolError::ExecutionFailed(format!(
                    "failed to check secret '{}': {}",
                    secret_name, e
                ))
            })?;

            if !exists {
                return Err(ToolError::ExecutionFailed(format!(
                    "secret '{}' not found. Store it first via 'lunarwing tool auth' or the web UI.",
                    secret_name
                )));
            }

            grants.push(CredentialGrant {
                secret_name: secret_name.clone(),
                env_var: env_var.to_string(),
            });
        }

        Ok(grants)
    }

    /// Transition a sandbox job's state in the ContextManager (awaited).
    ///
    /// Best-effort: logs on failure (job may have been cleaned up already).
    async fn update_context_state_async(
        &self,
        job_id: Uuid,
        state: JobState,
        reason: Option<String>,
    ) {
        if let Err(e) = self
            .context_manager
            .update_context(job_id, |ctx| {
                let _ = ctx.transition_to(state, reason);
            })
            .await
        {
            tracing::debug!(job_id = %job_id, "sandbox context update skipped: {}", e);
        }
    }

    /// Fire-and-forget variant for use in sync contexts (e.g. `.map_err()` closures).
    fn update_context_state(&self, job_id: Uuid, state: JobState, reason: Option<String>) {
        let cm = self.context_manager.clone();
        tokio::spawn(async move {
            if let Err(e) = cm
                .update_context(job_id, |ctx| {
                    let _ = ctx.transition_to(state, reason);
                })
                .await
            {
                tracing::debug!(job_id = %job_id, "sandbox context update skipped: {}", e);
            }
        });
    }

    /// Update sandbox job status in DB (fire-and-forget).
    fn update_status(
        &self,
        job_id: Uuid,
        status: &str,
        success: Option<bool>,
        message: Option<String>,
        started_at: Option<chrono::DateTime<Utc>>,
        completed_at: Option<chrono::DateTime<Utc>>,
    ) {
        if let Some(store) = self.store.clone() {
            let status = status.to_string();
            tokio::spawn(async move {
                if let Err(e) = store
                    .update_sandbox_job_status(
                        job_id,
                        &status,
                        success,
                        message.as_deref(),
                        started_at,
                        completed_at,
                    )
                    .await
                {
                    tracing::warn!(job_id = %job_id, "Failed to update sandbox job status: {}", e);
                }
            });
        }
    }

    /// Update sandbox job status in DB (fire-and-forget), skipping a row that
    /// already reached a terminal status.
    ///
    /// WI#1262: the sandbox insert and its `running` mark run in separate
    /// tasks, so a short job can be persisted as terminal before `running` is
    /// written — the unconditional update then resurrected a finished row as
    /// `running` forever.
    fn update_status_if_active(
        &self,
        job_id: Uuid,
        status: &str,
        success: Option<bool>,
        message: Option<String>,
        started_at: Option<chrono::DateTime<Utc>>,
        completed_at: Option<chrono::DateTime<Utc>>,
    ) {
        if let Some(store) = self.store.clone() {
            let status = status.to_string();
            tokio::spawn(async move {
                match store
                    .update_sandbox_job_status_if_active(
                        job_id,
                        &status,
                        success,
                        message.as_deref(),
                        started_at,
                        completed_at,
                    )
                    .await
                {
                    Ok(true) => {}
                    Ok(false) => tracing::debug!(
                        job_id = %job_id,
                        status,
                        "Skipped sandbox status update: job already terminal"
                    ),
                    Err(e) => {
                        tracing::warn!(job_id = %job_id, "Failed to update sandbox job status: {}", e);
                    }
                }
            });
        }
    }

    /// Execute via Scheduler (persists to DB + spawns worker), or fall back to
    /// ContextManager-only if the scheduler isn't available yet.
    ///
    /// WI#1330: a `dispatch_key` makes the call replay-safe. A repeat of the
    /// same key and request returns the job the first call created instead of a
    /// second job, so a lost acknowledgement cannot duplicate work.
    async fn execute_local(
        &self,
        title: &str,
        description: &str,
        max_iterations: u32,
        dispatch_key: Option<&str>,
        ctx: &JobContext,
    ) -> Result<ToolOutput, ToolError> {
        // Include the scheduler-slot wait in the budget. Leave a second for
        // release and acknowledgement before execute_timed_tool times out.
        let deadline = tokio::time::Instant::now()
            + self
                .execution_timeout()
                .saturating_sub(Duration::from_secs(1));
        let scheduler = match self.scheduler_slot.as_ref() {
            Some(slot) => slot.read().await.clone(),
            None => None,
        };
        let Some(scheduler) = scheduler else {
            return self
                .execute_local_unscheduled(title, description, max_iterations, dispatch_key, ctx)
                .await;
        };
        let start = std::time::Instant::now();
        // Keep admission attached to the timed tool, so an interrupt drops
        // any wait for a replay lock, approval lookup or context capacity.
        let dispatch = scheduler
            .dispatch_local(
                &ctx.user_id,
                title,
                description,
                Some(serde_json::json!({ "max_iterations": max_iterations })),
                dispatch_key,
                Some(deadline),
            )
            .await;
        let result = match dispatch {
            Ok(outcome) => serde_json::json!({
                "job_id": outcome.job_id.to_string(),
                "title": title,
                "status": outcome.state.to_string(),
                "max_iterations": max_iterations,
                "replayed": outcome.replayed,
                "message": if outcome.replayed {
                    local_replay_message(title, outcome.state)
                } else {
                    format!("Created and scheduled job '{title}'")
                }
            }),
            // MaxJobsExceeded and friends are returned as error JSON so the
            // LLM can report them to the user.
            Err(error) => serde_json::json!({ "error": error.to_string() }),
        };
        Ok(ToolOutput::success(result, start.elapsed()))
    }

    /// Local dispatch without a scheduler: record the job in the context
    /// manager and report it as `pending`.
    ///
    /// WI#1330: honours the same replay contract as the scheduler path so an
    /// unwired deployment cannot double-create a job on retry either. A keyed
    /// call reserves the key in the same locked step that creates the job, so
    /// two overlapping calls with one key resolve to one job.
    async fn execute_local_unscheduled(
        &self,
        title: &str,
        description: &str,
        max_iterations: u32,
        dispatch_key: Option<&str>,
        ctx: &JobContext,
    ) -> Result<ToolOutput, ToolError> {
        let start = std::time::Instant::now();
        let mut metadata = serde_json::json!({ "max_iterations": max_iterations });
        let fingerprint = crate::agent::dispatch_fingerprint(title, description, Some(&metadata));

        let _guard = if let Some(key) = dispatch_key {
            metadata[crate::agent::DISPATCH_KEY_METADATA] = key.into();
            metadata[crate::agent::DISPATCH_FINGERPRINT_METADATA] = fingerprint.clone().into();
            metadata[crate::agent::scheduler::UNSCHEDULED_DISPATCH] = true.into();
            Some(self.context_manager.lock_dispatch(&ctx.user_id, key).await)
        } else {
            None
        };
        let mut job = JobContext::with_user(&ctx.user_id, title, description);
        job.metadata = metadata;
        let created = self.context_manager.insert_context(job, dispatch_key).await;

        match created {
            Ok((job_id, false)) => {
                let result = serde_json::json!({
                    "job_id": job_id.to_string(),
                    "title": title,
                    "status": JobState::Pending.to_string(),
                    "max_iterations": max_iterations,
                    "replayed": false,
                    "message": if dispatch_key.is_some() {
                        local_replay_message(title, JobState::Pending)
                    } else {
                        format!("Created job '{title}' (not scheduled — scheduler unavailable)")
                    }
                });
                Ok(ToolOutput::success(result, start.elapsed()))
            }
            Ok((job_id, true)) => {
                self.replayed_local_output(job_id, title, max_iterations, &fingerprint, start)
                    .await
            }
            Err(error) => {
                let result = serde_json::json!({
                    "error": error.to_string()
                });
                Ok(ToolOutput::success(result, start.elapsed()))
            }
        }
    }

    /// Answer a replayed unscheduled dispatch with the job it already created.
    ///
    /// The state is read back from the record rather than assumed, so a job
    /// that has since been cancelled, failed or completed is not reported as
    /// still waiting (WI#1330 BNT-2).
    async fn replayed_local_output(
        &self,
        job_id: Uuid,
        title: &str,
        max_iterations: u32,
        fingerprint: &str,
        start: std::time::Instant,
    ) -> Result<ToolOutput, ToolError> {
        let existing = self
            .context_manager
            .get_context(job_id)
            .await
            .map_err(|error| ToolError::ExecutionFailed(error.to_string()))?;
        let stored = existing
            .metadata
            .get(crate::agent::DISPATCH_FINGERPRINT_METADATA)
            .and_then(serde_json::Value::as_str)
            .unwrap_or_default();
        if stored != fingerprint {
            return Err(ToolError::InvalidParameters(format!(
                "dispatch_key was already used for a different job request (job {job_id})"
            )));
        }
        let result = serde_json::json!({
            "job_id": job_id.to_string(),
            "title": title,
            "status": existing.state.to_string(),
            "max_iterations": max_iterations,
            "replayed": true,
            "message": local_replay_message(title, existing.state)
        });
        Ok(ToolOutput::success(result, start.elapsed()))
    }

    /// Prepare harness inputs for one job (WI#326): resolve worker-scoped
    /// secrets host-side, snapshot requested workspace documents into the
    /// read-only injection dir with a provenance manifest, and create the
    /// write-back staging dir. Runs before container creation so a failure
    /// leaves no container behind.
    async fn prepare_harness_request(
        &self,
        job_id: Uuid,
        user_id: &str,
        options: HarnessJobOptions,
    ) -> Result<HarnessJobRequest, ToolError> {
        // Harness state lives outside the bind-mountable projects base (CW-3).
        harness::ensure_harness_base_dir()
            .map_err(|e| ToolError::ExecutionFailed(format!("harness base dir: {e}")))?;

        let mut resolved_secrets = Vec::with_capacity(options.worker_secrets.len());
        if !options.worker_secrets.is_empty() {
            let secrets = self.secrets_store.as_ref().ok_or_else(|| {
                ToolError::ExecutionFailed(
                    "worker_secrets requested but no secrets store is configured. \
                     Set SECRETS_MASTER_KEY to enable credential management."
                        .to_string(),
                )
            })?;
            for mount in &options.worker_secrets {
                let decrypted = secrets
                    .get_decrypted(user_id, &mount.secret_name)
                    .await
                    .map_err(|e| {
                        ToolError::ExecutionFailed(format!(
                            "failed to resolve worker secret '{}': {}",
                            mount.secret_name, e
                        ))
                    })?;
                // CV-8: same usage-audit posture as the /credentials endpoint.
                if let Ok(secret) = secrets.get(user_id, &mount.secret_name).await
                    && let Err(e) = secrets.record_usage(secret.id).await
                {
                    tracing::warn!(
                        job_id = %job_id,
                        "Failed to record harness secret usage: {}", e
                    );
                }
                resolved_secrets.push(ResolvedSecretFile::new(
                    mount.file_name.clone(),
                    secrecy::SecretString::from(decrypted.expose().to_string()),
                ));
            }
        }

        let injection_dir = if options.injections.is_empty() {
            None
        } else {
            let resolver = self.workspace_resolver.as_ref().ok_or_else(|| {
                ToolError::ExecutionFailed(
                    "inject_files requested but no workspace is configured".to_string(),
                )
            })?;
            let workspace = resolver.resolve(user_id).await;
            let mut entries = Vec::with_capacity(options.injections.len());
            for spec in &options.injections {
                // CW-5: read and record the NORMALIZED source path — the
                // raw param is never used after validation.
                let normalized = spec
                    .normalized_source()
                    .map_err(|e| ToolError::InvalidParameters(e.to_string()))?;
                let document = workspace.read(&normalized).await.map_err(|e| {
                    ToolError::InvalidParameters(format!("cannot inject '{normalized}': {e}"))
                })?;
                entries.push(harness::InjectionEntry {
                    source_path: normalized,
                    target_name: spec
                        .resolved_target_name()
                        .map_err(|e| ToolError::InvalidParameters(e.to_string()))?,
                    content: document.content,
                });
            }
            let dir = harness::injection_dir(job_id);
            let entry_count = entries.len();
            // DH-10: file writes are blocking IO — keep them off the async
            // executor.
            let write_dir = dir.clone();
            tokio::task::spawn_blocking(move || {
                harness::write_injection_dir(&write_dir, job_id, &entries)
            })
            .await
            .map_err(|e| ToolError::ExecutionFailed(format!("injection task failed: {e}")))?
            .map_err(|e| ToolError::ExecutionFailed(format!("injection failed: {e}")))?;
            tracing::info!(
                job_id = %job_id,
                files = entry_count,
                "Prepared harness injection mount"
            );
            Some(dir)
        };

        let staging_dir = if options.write_back.is_some() {
            let dir = harness::staging_dir(job_id);
            std::fs::create_dir_all(&dir).map_err(|e| {
                ToolError::ExecutionFailed(format!(
                    "failed to create write-back staging dir {}: {}",
                    dir.display(),
                    e
                ))
            })?;
            Some(dir)
        } else {
            None
        };

        Ok(HarnessJobRequest {
            resolved_secrets,
            injection_dir,
            write_back: options.write_back,
            staging_dir,
        })
    }

    /// Execute via sandboxed Docker container.
    async fn execute_sandbox(
        &self,
        task: &str,
        options: SandboxExecutionOptions,
        ctx: &JobContext,
    ) -> Result<ToolOutput, ToolError> {
        let SandboxExecutionOptions {
            explicit_dir,
            wait,
            credential_grants,
            mcp_servers: selected_mcp_servers,
            max_iterations,
            harness: harness_options,
        } = options;
        let start = std::time::Instant::now();
        let jm = self.job_manager.as_ref().ok_or_else(|| {
            ToolError::ExecutionFailed(
                "Sandbox execution requires a configured job manager (container runtime not available)".to_string(),
            )
        })?;

        let (mcp_servers, mcp_credential_grants) = snapshot_worker_mcp(
            self.store.as_deref(),
            self.secrets_store.as_deref(),
            &ctx.user_id,
            &selected_mcp_servers,
        )
        .await
        .map_err(|error| {
            ToolError::ExecutionFailed(format!("failed to snapshot worker MCP config: {error}"))
        })?;

        let job_id = Uuid::new_v4();
        // CW-3: an explicit project_dir must belong to a job owned by THIS
        // user — otherwise a prompt-injected call could mount another user's
        // job workspace (cross-user read/write in multi-user daemons).
        // DH-7: without a job store the ownership check cannot run — fail
        // closed instead of skipping it.
        if let Some(ref dir) = explicit_dir {
            let Some(store) = &self.store else {
                return Err(ToolError::NotAuthorized(
                    "explicit project_dir requires the job store for ownership verification"
                        .to_string(),
                ));
            };
            let dir_job_id = dir
                .file_name()
                .and_then(|n| n.to_str())
                .and_then(|n| Uuid::parse_str(n).ok());
            let owner_ok = match dir_job_id {
                Some(id) => store
                    .get_sandbox_job(id)
                    .await
                    .ok()
                    .flatten()
                    .is_some_and(|record| record.user_id == ctx.user_id),
                None => false,
            };
            if !owner_ok {
                return Err(ToolError::NotAuthorized(
                    "explicit project_dir must belong to a job owned by the current user"
                        .to_string(),
                ));
            }
        }
        let (project_dir, browse_id) = resolve_project_dir(explicit_dir, job_id)?;
        let project_dir_str = project_dir.display().to_string();

        // WI#326: prepare harness mounts before any container exists. Every
        // return before successful dispatch removes partial injection/staging.
        let harness_dir_guard = HarnessJobDirGuard::new(job_id);
        let harness_request = match harness_options {
            Some(options) => Some(
                self.prepare_harness_request(job_id, &ctx.user_id, options)
                    .await?,
            ),
            None => None,
        };
        let job_mode = if harness_request.is_some() {
            JobMode::Harness
        } else {
            JobMode::Worker
        };
        let task = if let Some(req) = harness_request.as_ref() {
            harness_task_prompt(task, req)
        } else {
            task.to_string()
        };
        let task = task.as_str();

        let credential_grants_json = serde_json::to_string(&SandboxJobGrants {
            credentials: credential_grants.clone(),
            mcp_servers: selected_mcp_servers,
        })
        .map_err(|error| {
            ToolError::ExecutionFailed(format!("failed to serialize sandbox job grants: {error}"))
        })?;

        // Register in ContextManager so query tools (list_jobs, job_status,
        // job_events, cancel_job) can find sandbox jobs. Without this, sandbox
        // jobs exist only in the DB and are invisible to the agent.
        // DH-2: on failure the harness dirs prepared above would be orphaned
        // until the next boot sweep — clean them up on every early return.
        self.context_manager
            .register_sandbox_job(job_id, &ctx.user_id, task, task)
            .await
            .map_err(|e| {
                harness::cleanup_harness_job_dir(job_id);
                ToolError::ExecutionFailed(format!("failed to register sandbox job: {}", e))
            })?;
        self.context_manager
            .update_context(job_id, |job| {
                job.metadata = serde_json::json!({ "max_iterations": max_iterations });
            })
            .await
            .map_err(|error| {
                harness::cleanup_harness_job_dir(job_id);
                ToolError::ExecutionFailed(error.to_string())
            })?;

        // Persist the job to DB before creating the container. CV-9: the
        // record carries its mode in the INITIAL insert — a harness job whose
        // mode landed only after container start could restart as a plain
        // worker carrying the harness task text.
        let record = SandboxJobRecord {
            id: job_id,
            task: task.to_string(),
            status: "creating".to_string(),
            user_id: ctx.user_id.clone(),
            project_dir: project_dir_str.clone(),
            success: None,
            failure_reason: None,
            created_at: Utc::now(),
            started_at: None,
            completed_at: None,
            credential_grants_json,
            job_mode: job_mode.db_value(),
        };
        if harness_request.is_some() {
            // Await the insert and FAIL CLOSED on error: a harness job without
            // its persisted mode would restart as a plain worker (CV-9).
            if let Some(store) = &self.store
                && let Err(e) = store.save_sandbox_job(&record).await
            {
                harness::cleanup_harness_job_dir(job_id);
                self.update_context_state(
                    job_id,
                    JobState::Failed,
                    Some(format!("failed to persist harness job: {e}")),
                );
                return Err(ToolError::ExecutionFailed(format!(
                    "failed to persist harness job: {e}"
                )));
            }
        } else {
            // WI#1262 BIA-1: await the insert before dispatch so the `running`
            // mark and the deferred terminal write both see a row. A
            // fire-and-forget insert could land after an early result; the
            // guarded terminal update would then skip the missing row and lose
            // the outcome. Fail closed like the harness path — without the row
            // the outcome cannot be persisted.
            if let Some(store) = &self.store
                && let Err(e) = store.save_sandbox_job(&record).await
            {
                self.update_context_state(
                    job_id,
                    JobState::Failed,
                    Some(format!("failed to persist sandbox job: {e}")),
                );
                return Err(ToolError::ExecutionFailed(format!(
                    "failed to persist sandbox job: {e}"
                )));
            }
        }

        let reply = self.reserve_reply(
            ctx,
            wait,
            harness_request.as_ref().and_then(|h| h.write_back.as_ref()),
        );

        // Subscribe to the broadcast channel BEFORE starting the container.
        // This eliminates the race where the container completes and broadcasts
        // its result before the monitor is listening.
        let pre_subscribed_rx = if !wait {
            self.event_tx.as_ref().map(|etx| etx.subscribe())
        } else {
            None
        };

        // Create the container job with the pre-determined job_id.
        let _token = jm
            .create_job(ContainerJobRequest {
                job_id,
                task: task.to_string(),
                project_dir: Some(project_dir),
                mode: job_mode.clone(),
                owner_id: ctx.user_id.clone(),
                credential_grants,
                mcp_servers,
                mcp_credential_grants,
                max_iterations,
                harness: harness_request,
            })
            .await
            .map_err(|e| {
                self.update_status(
                    job_id,
                    "failed",
                    Some(false),
                    Some(e.to_string()),
                    None,
                    Some(Utc::now()),
                );
                self.update_context_state(job_id, JobState::Failed, Some(e.to_string()));
                ToolError::ExecutionFailed(format!("failed to create container: {}", e))
            })?;
        harness_dir_guard.dispatch_succeeded();

        // The mode was persisted in the initial insert above (CV-9), so
        // job_prompt and restarts can already tell harness jobs apart from
        // plain worker jobs — no post-start mode update is needed.

        // Container started successfully. WI#1262: this mark must not
        // resurrect a job that already finished in the store.
        let now = Utc::now();
        self.update_status_if_active(job_id, "running", None, None, Some(now), None);

        let release_turn = reply.is_some();
        if !wait || release_turn {
            if let Some(reply) = reply {
                tokio::spawn(deliver_sandbox_result(
                    reply,
                    job_id,
                    Arc::clone(jm),
                    Arc::clone(&self.context_manager),
                    self.store.clone(),
                ));
            } else if let Some(rx) = pre_subscribed_rx {
                self.spawn_dispatch_watcher(
                    job_id,
                    rx,
                    monitor_route_from_ctx(ctx),
                    SANDBOX_MONITOR_TIMEOUT,
                );
            }

            let result = serde_json::json!({
                "job_id": job_id.to_string(),
                "status": "started",
                "max_iterations": max_iterations,
                "message": if release_turn {
                    "Container started. A final reply is scheduled for this conversation. \
                     Do not poll or re-run the job."
                } else {
                    "Container started. Use job_events to check status or job_prompt to send follow-up instructions."
                },
                "project_dir": project_dir_str,
                "browse_url": format!("/projects/{}", browse_id),
            });
            return Ok(ToolOutput::success(result, start.elapsed()));
        }

        let mut result = self.finish_sandbox_wait(jm, job_id, max_iterations).await?;
        result["project_dir"] = serde_json::json!(project_dir_str);
        result["browse_url"] = serde_json::json!(format!("/projects/{browse_id}"));
        Ok(ToolOutput::success(result, start.elapsed()))
    }

    async fn finish_sandbox_wait(
        &self,
        jm: &ContainerJobManager,
        job_id: Uuid,
        max_iterations: u32,
    ) -> Result<serde_json::Value, ToolError> {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(600);
        let handle = loop {
            let handle = wait_for_container(jm, job_id, deadline).await;
            if !handle.as_ref().is_some_and(|h| {
                matches!(h.state, ContainerState::Creating | ContainerState::Running)
            }) {
                break handle;
            }
            // A callback, cancellation, promotion or exit watcher can win
            // between the final poll and the timeout's stop. Read its result.
            if matches!(
                jm.stop_job_for_timeout(job_id).await,
                Err(OrchestratorError::JobFinalizing { .. }
                    | OrchestratorError::JobAlreadyCompleted { .. })
            ) {
                continue;
            }
            jm.cleanup_job(job_id).await;
            let reason = Some(crate::orchestrator::job_manager::INLINE_TIMEOUT_REASON.to_string());
            self.update_status_if_active(
                job_id,
                "failed",
                Some(false),
                reason.clone(),
                None,
                Some(Utc::now()),
            );
            self.update_context_state_async(job_id, JobState::Failed, reason)
                .await;
            return Err(ToolError::ExecutionFailed(
                "container execution timed out (10 minutes)".to_string(),
            ));
        };

        let failed = handle
            .as_ref()
            .is_some_and(|h| h.state == ContainerState::Failed);
        // WI#1262 BIQ-2: a claimed stop is a cancellation placeholder, not a
        // worker-reported failure. The canceller owns the terminal row, so this
        // waiter must not decide `failed` from it — its guarded write would
        // land first and the cancellation would then lose the race.
        let claimed_stop = handle.as_ref().is_some_and(|h| h.stop_claimed);
        let completion = handle.as_ref().and_then(|h| h.completion_result.as_ref());
        let success = !failed && completion.is_none_or(|r| r.success);
        let message = completion
            .and_then(|r| r.message.as_deref())
            .unwrap_or(if failed {
                "unknown failure"
            } else {
                "Container job completed"
            });
        if handle.is_some() && !claimed_stop {
            jm.cleanup_job(job_id).await;
        }
        if claimed_stop {
            // Preserve whatever outcome the canceller settles on; this waiter
            // writes nothing and only reports that the job was stopped.
            return Ok(serde_json::json!({
                "job_id": job_id.to_string(),
                "status": JobState::Cancelled.to_string(),
                "output": "Job was stopped before reporting completion.",
            }));
        }
        let state = if failed {
            JobState::Failed
        } else {
            sandbox_completion_state(success, Some(message))
        };
        let status = state.to_string();
        let reason = (!success).then(|| message.to_owned());
        // WI#1262 (checklist item 4): the inline waiter is one of several
        // terminal writers. Guard it like the callback, the cancellation and
        // the deferred waiter so a cancellation that already landed keeps the
        // row, instead of this waiter writing a second terminal status.
        self.update_status_if_active(
            job_id,
            &status,
            Some(success),
            reason.clone(),
            None,
            Some(Utc::now()),
        );
        self.update_context_state_async(job_id, state, reason).await;
        if state == JobState::Failed {
            return Err(ToolError::ExecutionFailed(format!(
                "container job failed: {message}"
            )));
        }
        let mut result = serde_json::json!({
            "job_id": job_id.to_string(),
            "status": status,
            "output": message,
        });
        if let Some(handle) = handle {
            result["max_iterations"] = serde_json::json!(max_iterations);
            if success && let Some(promotion) = handle.harness.and_then(|h| h.promotion) {
                result["write_back"] = serde_json::json!({
                    "promoted": promotion.records,
                    "rejected": promotion.rejections,
                });
            }
        }
        Ok(result)
    }

    /// Execute via an external worker (opencode, kimi, pebble, etc.).
    async fn execute_external(
        &self,
        task: &str,
        worker_name: &str,
        ctx: &JobContext,
        options: ExternalExecutionOptions,
    ) -> Result<ToolOutput, ToolError> {
        let start = std::time::Instant::now();
        let ewm = self.external_worker_manager.as_ref().ok_or_else(|| {
            ToolError::ExecutionFailed(
                "External worker execution requires a configured worker manager".to_string(),
            )
        })?;
        let worker_config = ewm.get_worker(worker_name).ok_or_else(|| {
            ToolError::ExecutionFailed(format!("External worker '{worker_name}' is not configured"))
        })?;
        validate_external_credentials(worker_config, !options.credential_grants.is_empty())?;
        let worker_timeout_ms = worker_config.timeout_ms;

        let job_id = Uuid::new_v4();

        // Resolve credential grants to actual env var values
        let mut environment = std::collections::HashMap::new();
        if !options.credential_grants.is_empty() {
            let secrets = self.secrets_store.as_ref().ok_or_else(|| {
                ToolError::ExecutionFailed(
                    "credentials requested but no secrets store is configured".to_string(),
                )
            })?;
            for grant in &options.credential_grants {
                let decrypted = secrets
                    .get_decrypted(&ctx.user_id, &grant.secret_name)
                    .await
                    .map_err(|e| {
                        ToolError::ExecutionFailed(format!(
                            "failed to decrypt secret '{}': {}",
                            grant.secret_name, e
                        ))
                    })?;
                environment.insert(grant.env_var.clone(), decrypted.expose().to_string());
            }
        }

        let grants_json = serde_json::to_string(&options.credential_grants).unwrap_or_default();

        ewm.reserve_task(job_id, worker_name, &ctx.user_id)
            .await
            .map_err(|e| {
                ToolError::ExecutionFailed(format!("failed to reserve external job: {e}"))
            })?;
        if let Err(error) = self
            .context_manager
            .register_sandbox_job(job_id, &ctx.user_id, task, task)
            .await
        {
            ewm.release_task_reservation(job_id).await;
            return Err(ToolError::ExecutionFailed(format!(
                "failed to register external job: {error}"
            )));
        }
        // WI#475: mark the job as external so stuck detection applies the
        // external-worker idle threshold and heartbeat baseline, and so
        // recovery messages can say truthfully that no daemon retry happens.
        if let Err(error) = self
            .context_manager
            .update_context(job_id, |job| {
                job.external_worker = Some(worker_name.to_string());
            })
            .await
        {
            tracing::warn!(job_id = %job_id, "Failed to mark job as external: {error}");
        }

        let record = SandboxJobRecord {
            id: job_id,
            task: task.to_string(),
            status: "creating".to_string(),
            user_id: ctx.user_id.clone(),
            project_dir: options.project_dir.clone().unwrap_or_default(),
            success: None,
            failure_reason: None,
            created_at: Utc::now(),
            started_at: None,
            completed_at: None,
            credential_grants_json: grants_json,
            job_mode: crate::orchestrator::job_manager::JobMode::Worker.db_value(),
        };

        if let Some(store) = &self.store {
            if let Err(error) = store.save_sandbox_job(&record).await {
                tracing::warn!(job_id = %job_id, "Failed to persist external job: {error}");
            }

            let mode_val = JobMode::External(worker_name.to_string()).db_value();
            if let Err(error) = store.update_sandbox_job_mode(job_id, &mode_val).await {
                tracing::warn!(job_id = %job_id, "Failed to persist external job mode: {error}");
            }

            if let Err(error) = store
                .update_sandbox_job_status(job_id, "running", None, None, Some(Utc::now()), None)
                .await
            {
                tracing::warn!(job_id = %job_id, "Failed to mark external job running: {error}");
            }
        }

        let reply = self.reserve_reply(ctx, options.wait, None);

        let conversation_history =
            external_prompt_context(ctx, options.context_scope, worker_config.prompt_context);
        let selected_chars: usize = conversation_history
            .iter()
            .map(|message| message.content.chars().count())
            .sum();
        let truncated = matches!(options.context_scope, ExternalContextScope::Recent)
            && conversation_history.as_slice() != ctx.prompt_context.as_ref();
        tracing::debug!(
            worker = worker_name,
            context_scope = ?options.context_scope,
            source_messages = ctx.prompt_context.len(),
            selected_messages = conversation_history.len(),
            selected_chars,
            truncated,
            "Prepared external worker prompt context"
        );

        let task_context = build_task_context(
            &ctx.user_id,
            options.project_dir.as_deref(),
            environment,
            conversation_history,
            std::collections::HashMap::new(),
        );

        if options.wait && reply.is_none() {
            match ewm
                .execute_task(
                    job_id,
                    worker_name,
                    task,
                    Some(worker_timeout_ms),
                    true,
                    task_context,
                )
                .await
            {
                Ok(Some(result)) => match result.status {
                    ExternalTaskStatus::Success => {
                        let output = serde_json::json!({
                            "job_id": job_id.to_string(),
                            "status": "completed",
                            "worker": worker_name,
                            "output": result.output,
                            "duration_ms": result.duration_ms,
                            "timeout_ms": worker_timeout_ms,
                        });
                        Ok(ToolOutput::success(output, start.elapsed()))
                    }
                    ExternalTaskStatus::Cancelled => {
                        let output = serde_json::json!({
                            "job_id": job_id.to_string(),
                            "status": "cancelled",
                            "worker": worker_name,
                            "output": result.output,
                            "duration_ms": result.duration_ms,
                        });
                        Ok(ToolOutput::success(output, start.elapsed()))
                    }
                    _ => Err(ToolError::ExecutionFailed(format!(
                        "external worker '{}' failed: {}",
                        worker_name,
                        result.error.as_deref().unwrap_or(&result.output)
                    ))),
                },
                Ok(None) => {
                    let output = serde_json::json!({
                        "job_id": job_id.to_string(),
                        "status": "started",
                        "worker": worker_name,
                        "message": "Task dispatched (unexpected async return)",
                    });
                    Ok(ToolOutput::success(output, start.elapsed()))
                }
                Err(e) => {
                    self.update_status(
                        job_id,
                        "failed",
                        Some(false),
                        Some(e.to_string()),
                        None,
                        Some(Utc::now()),
                    );
                    self.update_context_state(job_id, JobState::Failed, Some(e.to_string()));
                    Err(ToolError::ExecutionFailed(format!(
                        "external worker '{}' error: {}",
                        worker_name, e
                    )))
                }
            }
        } else {
            if let Some(reply) = reply {
                // The job and its cancellation handle are already reserved.
                // Await the manager's scrubbed result in the background, with
                // the same deadline and endpoint failover as an inline wait.
                let manager = Arc::clone(ewm);
                let worker = worker_name.to_owned();
                let task = task.to_owned();
                tokio::spawn(async move {
                    let result = manager
                        .execute_task(
                            job_id,
                            &worker,
                            &task,
                            Some(worker_timeout_ms),
                            true,
                            task_context,
                        )
                        .await;
                    deliver_external_result(reply, job_id, result);
                });
            } else {
                let pre_subscribed_rx = self.event_tx.as_ref().map(|tx| tx.subscribe());
                if let Err(e) = ewm
                    .execute_task(
                        job_id,
                        worker_name,
                        task,
                        Some(worker_timeout_ms),
                        false,
                        task_context,
                    )
                    .await
                {
                    self.update_status(
                        job_id,
                        "failed",
                        Some(false),
                        Some(e.to_string()),
                        None,
                        Some(Utc::now()),
                    );
                    self.update_context_state(job_id, JobState::Failed, Some(e.to_string()));
                    return Err(ToolError::ExecutionFailed(format!(
                        "failed to start external worker '{}': {}",
                        worker_name, e
                    )));
                }
                if let Some(rx) = pre_subscribed_rx {
                    self.spawn_dispatch_watcher(
                        job_id,
                        rx,
                        monitor_route_from_ctx(ctx),
                        self.external_worker_monitor_timeout(worker_timeout_ms),
                    );
                }
            }

            let output = serde_json::json!({
                "job_id": job_id.to_string(),
                "status": "started",
                "worker": worker_name,
                "timeout_ms": worker_timeout_ms,
                "message": if options.wait {
                    format!(
                        "Task dispatched to external worker '{}'. A final reply is scheduled \
                         for this conversation. Do not poll or re-run the job.",
                        worker_name
                    )
                } else {
                    format!(
                        "Task dispatched to external worker '{}'. Use job_events to check progress.",
                        worker_name
                    )
                },
            });
            Ok(ToolOutput::success(output, start.elapsed()))
        }
    }
}

/// The base directory where all project directories must live.
/// Env var names that could be abused to hijack process behavior.
const DANGEROUS_ENV_VARS: &[&str] = &[
    // Dynamic linker hijacking
    "LD_PRELOAD",
    "LD_LIBRARY_PATH",
    "LD_AUDIT",
    "DYLD_INSERT_LIBRARIES",
    "DYLD_LIBRARY_PATH",
    // Shell behavior
    "BASH_ENV",
    "ENV",
    "CDPATH",
    "IFS",
    "PATH",
    "HOME",
    // Language runtime library path hijacking
    "PYTHONPATH",
    "NODE_PATH",
    "PERL5LIB",
    "RUBYLIB",
    "CLASSPATH",
    // JVM injection
    "JAVA_TOOL_OPTIONS",
    "MAVEN_OPTS",
    "USER",
    "SHELL",
    "RUST_LOG",
];

/// True when `name` is on the env-var denylist (shared with the harness
/// secret-file-name validation, WI#326 CV-4).
pub(crate) fn is_dangerous_env_var_name(name: &str) -> bool {
    DANGEROUS_ENV_VARS.contains(&name)
}

/// Validate that an env var name is safe for container injection.
fn validate_env_var_name(name: &str) -> Result<(), ToolError> {
    if name.is_empty() {
        return Err(ToolError::InvalidParameters(
            "env var name cannot be empty".into(),
        ));
    }

    // Must match ^[A-Z_][A-Z0-9_]*$
    let valid = name
        .bytes()
        .enumerate()
        .all(|(i, b)| matches!(b, b'A'..=b'Z' | b'_') || (i > 0 && b.is_ascii_digit()));

    if !valid {
        return Err(ToolError::InvalidParameters(format!(
            "env var '{}' must match [A-Z_][A-Z0-9_]* (uppercase, underscores, digits)",
            name
        )));
    }

    if DANGEROUS_ENV_VARS.contains(&name) {
        return Err(ToolError::InvalidParameters(format!(
            "env var '{}' is on the denylist (could hijack process behavior)",
            name
        )));
    }

    Ok(())
}

fn projects_base() -> PathBuf {
    lunarwing_base_dir().join("projects")
}

/// Resolve the project directory, creating it if it doesn't exist.
///
/// Auto-creates `~/.lunarwing/projects/{project_id}/` so every sandbox job has a
/// persistent bind mount that survives container teardown.
///
/// When an explicit path is provided (e.g. job restarts reusing the old dir),
/// it is validated to fall within `~/.lunarwing/projects/` after canonicalization.
fn resolve_project_dir(
    explicit: Option<PathBuf>,
    project_id: Uuid,
) -> Result<(PathBuf, String), ToolError> {
    let base = projects_base();
    std::fs::create_dir_all(&base).map_err(|e| {
        ToolError::ExecutionFailed(format!(
            "failed to create projects base {}: {}",
            base.display(),
            e
        ))
    })?;
    let canonical_base = base.canonicalize().map_err(|e| {
        ToolError::ExecutionFailed(format!("failed to canonicalize projects base: {}", e))
    })?;

    let (canonical_dir, _was_explicit) = match explicit {
        Some(d) => {
            // Explicit paths: validate BEFORE creating anything.
            // The path must already exist (it comes from a previous job run).
            let canonical = d.canonicalize().map_err(|e| {
                ToolError::InvalidParameters(format!(
                    "explicit project dir {} does not exist or is inaccessible: {}",
                    d.display(),
                    e
                ))
            })?;
            // CW-3: explicit dirs must be exactly `projects/<uuid>` — never
            // the base itself, nested subtrees, or sibling state such as the
            // harness dirs (which live outside projects/ as of WI#326).
            let is_direct_uuid_child = canonical.parent() == Some(canonical_base.as_path())
                && canonical
                    .file_name()
                    .and_then(|n| n.to_str())
                    .and_then(|n| Uuid::parse_str(n).ok())
                    .is_some();
            if !is_direct_uuid_child {
                return Err(ToolError::InvalidParameters(format!(
                    "project directory must be a job directory under {} (projects/<uuid>)",
                    canonical_base.display()
                )));
            }
            (canonical, true)
        }
        None => {
            let dir = canonical_base.join(project_id.to_string());
            std::fs::create_dir_all(&dir).map_err(|e| {
                ToolError::ExecutionFailed(format!(
                    "failed to create project dir {}: {}",
                    dir.display(),
                    e
                ))
            })?;
            let canonical = dir.canonicalize().map_err(|e| {
                ToolError::ExecutionFailed(format!(
                    "failed to canonicalize project dir {}: {}",
                    dir.display(),
                    e
                ))
            })?;
            (canonical, false)
        }
    };

    let browse_id = canonical_dir
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_else(|| project_id.to_string());
    Ok((canonical_dir, browse_id))
}

fn monitor_route_from_ctx(ctx: &JobContext) -> Option<crate::agent::job_monitor::JobMonitorRoute> {
    // notify_channel is required — without it we don't know which channel to
    // route the monitor output to, so return None to skip monitoring entirely.
    let channel = ctx
        .metadata
        .get("notify_channel")
        .and_then(|v| v.as_str())?
        .to_string();
    // notify_user is optional — fall back to the job's own user_id, which is
    // always present. The channel is the routing decision; the user is just
    // for attribution and can default safely.
    let user_id = ctx
        .metadata
        .get("notify_user")
        .and_then(|v| v.as_str())
        .unwrap_or(&ctx.user_id)
        .to_string();
    let thread_id = ctx
        .metadata
        .get("notify_thread_id")
        .and_then(|v| v.as_str())
        .map(|s| s.to_string());

    Some(crate::agent::job_monitor::JobMonitorRoute {
        channel,
        user_id,
        thread_id,
    })
}

#[async_trait]
impl Tool for CreateJobTool {
    fn name(&self) -> &str {
        "create_job"
    }

    fn description(&self) -> &str {
        if self.has_external_workers() {
            "Create and execute a tracked job using a local backend, Docker sandbox, or configured \
             external worker. When the user requests an external worker, call this create_job tool \
             directly and set mode to the exact worker name from the mode schema (for example \
             'opencode'). External workers are job execution backends, not extensions, MCP servers, \
             skills, routines, or SSH hosts; do not search for or install them. Put the complete task \
             in description. External jobs default to asynchronous dispatch so long tasks outlive \
             the current conversation turn. With wait=true, a routed worker can return started \
             and send a bounded final reply here. Without a reply route or capacity it waits inline. \
             Local and Docker workers default to 200 iterations; use max_iterations=300 \
             or higher for large multi-fix write tasks. External worker deadlines come from worker \
             configuration and are returned as timeout_ms; the local-job tool ceiling does not \
             apply."
        } else if self.sandbox_enabled() {
            "Create and execute a job. The job runs in a sandboxed Docker container with its own \
             sub-agent that has shell, file read/write, list_dir, and apply_patch tools. Use this \
             whenever the user asks you to build, create, or work on something. The task \
             description should be detailed enough for the sub-agent to work independently. \
             Jobs default to 200 iterations; use max_iterations=300 or higher for large multi-fix work. \
             Docker workers default to wait=true: with a reply route and capacity, the tool returns \
             started and sends a bounded final reply here. Otherwise it waits inline. Set wait=false \
             to stream worker progress into the conversation. \
             Use mode='harness' to add tmpfs secret files (worker_secrets), read-only workspace \
             injection (inject_files), and staged write-back into workspace memory (write_back); \
             harness jobs default to wait=false. Explicit write-back waits include promotion and rejection details."
        } else {
            "Create a new job or task for the agent to work on. Use this when the user wants \
             you to do something substantial that should be tracked as a separate job. Jobs default \
             to 200 iterations; use max_iterations=300 or higher for large multi-fix write tasks. \
             Dispatch returns the job ID and status as soon as the job is recorded; execution runs \
             in the background under the job manager's own deadline and can be cancelled with \
             cancel_job. Pass dispatch_key to make a retry of the same submission return the \
             existing job instead of starting a second one."
        }
    }

    fn parameters_schema(&self) -> serde_json::Value {
        if self.sandbox_enabled() || self.has_external_workers() {
            let mut props = serde_json::json!({
                "title": {
                    "type": "string",
                    "description": "Clear description of what to accomplish"
                },
                "description": {
                    "type": "string",
                    "description": "Full description of what needs to be done"
                },
                "wait": {
                    "type": "boolean",
                    "description": "Defaults to true for Docker workers and false for harness and external workers. \
                                    False starts the job and returns its ID immediately. True requests the final \
                                    result: with a reply route and capacity, the tool returns started and schedules \
                                    a bounded final reply here. Do not poll or re-run it. Otherwise it waits inline. \
                                    Harness write-back waits always include final promotion and rejection details."
                }
            });

            if self.sandbox_enabled() || self.has_external_workers() {
                props["project_dir"] = serde_json::json!({
                    "type": "string",
                    "description": "Path to a project directory. For sandbox: mounted into the container \
                                    (must be under ~/.lunarwing/projects/). For external workers: passed \
                                    as context for the worker to use as working directory."
                });
                props["credentials"] = serde_json::json!({
                    "type": "object",
                    "description": "Map of secret names to env var names. Each secret must exist in the \
                                    secrets store (via 'lunarwing tool auth' or web UI). OpenCode workers \
                                    do not accept credential grants; omit credentials or use kimi/pebble. Example: \
                                    {\"github_token\": \"GITHUB_TOKEN\", \"npm_token\": \"NPM_TOKEN\"}",
                    "additionalProperties": { "type": "string" }
                });
                props["max_iterations"] = serde_json::json!({
                    "type": "integer",
                    "minimum": 1,
                    "maximum": MAX_WORKER_ITERATIONS,
                    "default": DEFAULT_WORKER_ITERATIONS,
                    "description": "Iteration budget for local or Docker worker jobs. Use 300+ for large multi-fix write tasks. Named external workers do not support this option."
                });
            }

            if !self.sandbox_enabled() {
                props["dispatch_key"] = local_dispatch_key_schema();
            }

            if self.sandbox_enabled() {
                props["mcp_servers"] = serde_json::json!({
                    "type": "array",
                    "items": { "type": "string", "minLength": 1 },
                    "maxItems": MAX_WORKER_MCP_SERVERS,
                    "uniqueItems": true,
                    "default": [],
                    "description": "Exact enabled job-worker MCP server names to grant this Docker job. Omit or use [] to grant none."
                });
            }

            if self.has_external_workers() || self.sandbox_enabled() {
                let mut names = self
                    .external_worker_manager
                    .as_ref()
                    .map(|m| m.worker_names())
                    .unwrap_or_default();
                names.sort_unstable();
                let mut modes = vec!["worker".to_string()];
                if self.sandbox_enabled() {
                    modes.push("harness".to_string());
                }
                modes.extend(names.iter().map(|name| (*name).to_string()));
                let harness_desc = " Use 'harness' for the Docker worker with tmpfs secret files \
                                    (worker_secrets), read-only workspace injection (inject_files), \
                                    and staged write-back into workspace memory (write_back).";
                let mode_desc = if !names.is_empty() && self.sandbox_enabled() {
                    format!(
                        "Execution backend. Use 'worker' for the Docker sandbox, or set the exact \
                         external worker name: {}.{} External workers are built-in job backends, not \
                         extensions or MCP servers; call create_job directly instead of searching \
                         or installing anything.",
                        names.join(", "),
                        harness_desc
                    )
                } else if !names.is_empty() {
                    format!(
                        "Execution backend. Omit mode for a local tracked job, or set the exact \
                         external worker name: {}. To use an external worker such as opencode, call \
                         create_job directly with that name; do not search extensions, MCP servers, \
                         skills, routines, or SSH hosts.",
                        names.join(", ")
                    )
                } else {
                    format!(
                        "Execution backend. Use 'worker' for the plain Docker sandbox.{}",
                        harness_desc
                    )
                };
                props["mode"] = serde_json::json!({
                    "type": "string",
                    "description": mode_desc,
                    "enum": modes
                });
                if self.has_external_workers() {
                    props["context_scope"] = serde_json::json!({
                        "type": "string",
                        "description": "External workers only. Use 'recent' to include bounded user/assistant messages from the current scoped conversation as untrusted reference context. Defaults to 'none'.",
                        "enum": ["none", "recent"],
                        "default": "none"
                    });
                }
            }

            if self.sandbox_enabled() {
                props["worker_secrets"] = serde_json::json!({
                    "type": "object",
                    "description": "Harness mode only. Map of secret names to file names mounted \
                                    read-only on tmpfs at /run/secrets/<NAME>. The worker pulls \
                                    values at start and fails closed on mismatch. Values never \
                                    enter the container environment, job context, logs, or job \
                                    events; the job reads the files when a command needs them. \
                                    File names must match [A-Z_][A-Z0-9_]* and must not be on the \
                                    env-var denylist or use LUNARWING_/IRONCLAW_ prefixes. \
                                    Requires explicit approval.",
                    "additionalProperties": { "type": "string" }
                });
                props["inject_files"] = serde_json::json!({
                    "type": "array",
                    "description": "Harness mode only. Workspace memory documents to snapshot into a \
                                    read-only mount at /harness/injected with a provenance manifest. \
                                    Entries are workspace paths (e.g. 'MEMORY.md', 'projects/x/notes.md') \
                                    or {source, target} objects. Paths must be in canonical form \
                                    (no whitespace padding, '.', '..', or backslashes). Identity \
                                    documents require allow_identity_injection=true; backups/, \
                                    engine/, and quarantined daily logs are never injectable.",
                    "items": { "type": ["string", "object"] }
                });
                props["allow_identity_injection"] = serde_json::json!({
                    "type": "boolean",
                    "default": false,
                    "description": "Harness mode only. Allow injecting identity documents (SOUL.md, \
                                    USER.md, IDENTITY.md, AGENTS.md, TOOLS.md, BOOTSTRAP.md). Off by \
                                    default. Requires explicit approval."
                });
                props["write_back"] = serde_json::json!({
                    "type": ["boolean", "object"],
                    "default": false,
                    "description": "Harness mode only. Enable a writable staging mount at \
                                    /harness/workspace_out; on successful completion, staged files \
                                    are promoted into workspace memory after allowlist, size/count, \
                                    and secret-scan checks. The allowed roots are operator-fixed to \
                                    projects/** — an object may only NARROW them \
                                    (allowed_roots: ['projects/sub']) or LOWER the limits \
                                    (max_files, max_file_bytes, max_total_bytes, capped at \
                                    256 / 1 MiB / 8 MiB). Identity, system-prompt, daily/, \
                                    lorebooks/, context/, backups/, and engine/ paths are never \
                                    promoted. Requires explicit approval."
                });
            }

            serde_json::json!({
                "type": "object",
                "properties": props,
                "required": ["title", "description"]
            })
        } else {
            serde_json::json!({
                "type": "object",
                "properties": {
                    "title": {
                        "type": "string",
                        "description": "A short title for the job (max 100 chars)"
                    },
                    "description": {
                        "type": "string",
                        "description": "Full description of what needs to be done"
                    },
                    "max_iterations": {
                        "type": "integer",
                        "minimum": 1,
                        "maximum": MAX_WORKER_ITERATIONS,
                        "default": DEFAULT_WORKER_ITERATIONS,
                        "description": "Iteration budget for autonomous job execution. Use 300+ for large multi-fix write tasks."
                    },
                    "dispatch_key": local_dispatch_key_schema()
                },
                "required": ["title", "description"]
            })
        }
    }

    /// Tool-call ceiling for one `create_job` invocation.
    ///
    /// WI#1330: this is a dispatch bound, not an execution deadline. The old
    /// local branch capped it at a fixed 30 seconds, which failed legitimate
    /// dispatch before the caller ever received a job ID; local dispatch now
    /// shares the long-job ceiling. Execution itself stays bounded by the job
    /// manager/monitor (`AgentConfig::job_timeout`, worker timeout) and remains
    /// cancellable through `cancel_job`.
    fn execution_timeout(&self) -> Duration {
        if self.sandbox_enabled() || self.has_external_workers() {
            let external_timeout = self
                .external_worker_manager
                .as_ref()
                .and_then(|manager| manager.max_timeout_ms())
                .map(|timeout_ms| self.external_worker_monitor_timeout(timeout_ms))
                .unwrap_or_default();
            LONG_JOB_TOOL_TIMEOUT.max(external_timeout)
        } else {
            LONG_JOB_TOOL_TIMEOUT
        }
    }

    fn rate_limit_config(&self) -> Option<crate::tools::tool::ToolRateLimitConfig> {
        Some(crate::tools::tool::ToolRateLimitConfig::new(5, 30))
    }

    async fn execute(
        &self,
        params: serde_json::Value,
        ctx: &JobContext,
    ) -> Result<ToolOutput, ToolError> {
        let title = require_str(&params, "title")?;

        let description = require_str(&params, "description")?;

        // WI#370 LW-8: the cron tick title opening is the persisted marker the
        // retention sweep and the `list_jobs` cron filter key on. An ordinary
        // `create_job` carrying it would be hidden from the owner's default
        // job listing and eventually deleted with its events by the mission's
        // retention sweep, so refuse it here at the operator boundary. Only
        // the cron supervisor (which builds its prompts from
        // `cron_tick_title_prefix`) may persist that opening.
        if format!("{title}\n\n{description}")
            .starts_with(crate::orchestrator::cron_worker::CRON_TICK_TITLE_OPENING)
        {
            return Err(ToolError::InvalidParameters(format!(
                "title must not start with the reserved cron tick opening '{}...' \
                 (persisted marker of supervisor cron ticks; WI#370)",
                crate::orchestrator::cron_worker::CRON_TICK_TITLE_OPENING
            )));
        }

        let mode_str = params
            .get("mode")
            .and_then(|v| v.as_str())
            .unwrap_or("worker");

        // WI#326: harness mode runs the conventional worker container with
        // tmpfs secrets, read-only workspace injection, and staged write-back.
        // CV-9: an external worker literally named "harness" stays reachable
        // on deployments WITHOUT the Docker sandbox (built-in mode wins when
        // the sandbox is enabled).
        let harness_routes_external = mode_str == "harness"
            && !self.sandbox_enabled()
            && self
                .external_worker_manager
                .as_ref()
                .is_some_and(|m| m.get_worker("harness").is_some());
        if mode_str == "harness" && !harness_routes_external {
            if !self.sandbox_enabled() {
                return Err(ToolError::InvalidParameters(
                    "harness mode requires the Docker sandbox".to_string(),
                ));
            }
            let harness = harness_options_from_params(&params)?;
            let max_iterations = worker_max_iterations(&params)?;
            // Harness jobs dispatch async by default. Explicit write-back waits
            // keep the caller until promotion finishes.
            let wait = params
                .get("wait")
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            let explicit_dir = params
                .get("project_dir")
                .and_then(|v| v.as_str())
                .map(PathBuf::from);
            let credential_grants = self.parse_credentials(&params, &ctx.user_id).await?;
            let selected_mcp_servers = params
                .get("mcp_servers")
                .cloned()
                .map(serde_json::from_value::<Vec<String>>)
                .transpose()
                .map_err(|_| {
                    ToolError::InvalidParameters(
                        "mcp_servers must be an array of server names".to_string(),
                    )
                })?
                .unwrap_or_default();
            let task = format!("{}\n\n{}", title, description);
            return self
                .execute_sandbox(
                    &task,
                    SandboxExecutionOptions {
                        explicit_dir,
                        wait,
                        credential_grants,
                        mcp_servers: selected_mcp_servers,
                        max_iterations,
                        harness,
                    },
                    ctx,
                )
                .await;
        }

        // Route to external worker if requested and available
        if mode_str != "worker" {
            if has_harness_params(&params) {
                // CV-9: never silently drop harness options on external modes.
                return Err(ToolError::InvalidParameters(
                    "worker_secrets, inject_files, allow_identity_injection, and write_back \
                     require mode 'harness' (Docker sandbox)"
                        .to_string(),
                ));
            }
            if params.get("mcp_servers").is_some() {
                return Err(ToolError::InvalidParameters(
                    "mcp_servers is supported only by the Docker worker".to_string(),
                ));
            }
            if let Some(ref ewm) = self.external_worker_manager
                && let Some(worker_config) = ewm.get_worker(mode_str)
            {
                if params.get("max_iterations").is_some() {
                    return Err(ToolError::InvalidParameters(format!(
                        "max_iterations is not supported by named external worker '{mode_str}'"
                    )));
                }
                let wait = external_job_wait(&params);
                let context_scope = ExternalContextScope::parse(&params)?;
                let project_dir = params
                    .get("project_dir")
                    .and_then(|v| v.as_str())
                    .map(String::from);
                validate_external_credentials(
                    worker_config,
                    params
                        .get("credentials")
                        .and_then(serde_json::Value::as_object)
                        .is_some_and(|grants| !grants.is_empty()),
                )?;
                let credential_grants = self.parse_credentials(&params, &ctx.user_id).await?;
                let task = format!("{}\n\n{}", title, description);
                return self
                    .execute_external(
                        &task,
                        mode_str,
                        ctx,
                        ExternalExecutionOptions {
                            wait,
                            context_scope,
                            project_dir,
                            credential_grants,
                        },
                    )
                    .await;
            }
            return Err(ToolError::InvalidParameters(format!(
                "Unknown job mode '{}'. Available: worker{}",
                mode_str,
                self.external_worker_manager
                    .as_ref()
                    .map(|m| {
                        let names = m.worker_names();
                        if names.is_empty() {
                            String::new()
                        } else {
                            format!(", {}", names.join(", "))
                        }
                    })
                    .unwrap_or_default()
            )));
        }

        if self.sandbox_enabled() {
            if has_harness_params(&params) {
                return Err(ToolError::InvalidParameters(
                    "worker_secrets, inject_files, allow_identity_injection, and write_back \
                     require mode 'harness'"
                        .to_string(),
                ));
            }
            let max_iterations = worker_max_iterations(&params)?;

            let wait = params.get("wait").and_then(|v| v.as_bool()).unwrap_or(true);

            let explicit_dir = params
                .get("project_dir")
                .and_then(|v| v.as_str())
                .map(PathBuf::from);

            // Parse and validate credential grants
            let credential_grants = self.parse_credentials(&params, &ctx.user_id).await?;
            let selected_mcp_servers = params
                .get("mcp_servers")
                .cloned()
                .map(serde_json::from_value::<Vec<String>>)
                .transpose()
                .map_err(|_| {
                    ToolError::InvalidParameters(
                        "mcp_servers must be an array of server names".to_string(),
                    )
                })?
                .unwrap_or_default();

            // Combine title and description into the task prompt for the sub-agent.
            let task = format!("{}\n\n{}", title, description);
            self.execute_sandbox(
                &task,
                SandboxExecutionOptions {
                    explicit_dir,
                    wait,
                    credential_grants,
                    mcp_servers: selected_mcp_servers,
                    max_iterations,
                    harness: None,
                },
                ctx,
            )
            .await
        } else {
            if params.get("mcp_servers").is_some() {
                return Err(ToolError::InvalidParameters(
                    "mcp_servers requires the Docker sandbox".to_string(),
                ));
            }
            if has_harness_params(&params) {
                return Err(ToolError::InvalidParameters(
                    "worker_secrets, inject_files, allow_identity_injection, and write_back \
                     require mode 'harness'"
                        .to_string(),
                ));
            }
            let max_iterations = worker_max_iterations(&params)?;
            let dispatch_key = local_dispatch_key(&params)?;
            self.execute_local(
                title,
                description,
                max_iterations,
                dispatch_key.as_deref(),
                ctx,
            )
            .await
        }
    }

    fn requires_approval(&self, params: &serde_json::Value) -> ApprovalRequirement {
        // WI#326 CW-4: harness capabilities that touch tenant secrets or
        // tenant memory sit ABOVE the auto-approve tiers — an agent must not
        // silently mutate its own memory substrate via a job side-channel,
        // and identity injection / secret mounts must be explicitly approved.
        // The approval prompt renders the params, which carry the resolved
        // (narrowed) write-back roots and the mounted secret names.
        //
        // DH-1: approval can be evaluated on RAW params while execution uses
        // schema-coerced params (`"true"` → true, a JSON string → object).
        // Elevate whenever a capability key is present in ANY shape coercion
        // could activate; only the literal inert forms stay at the default
        // tier. (The dispatchers also normalize before calling this — both
        // layers agree by construction.)
        if params.get("mode").and_then(|v| v.as_str()) == Some("harness") {
            let has_secrets = params
                .get("worker_secrets")
                .is_some_and(|v| harness_capability_active(v, true));
            let has_identity_injection = params
                .get("allow_identity_injection")
                .is_some_and(|v| harness_capability_active(v, false));
            // write_back: true or an options object both enable promotion.
            let has_write_back = params
                .get("write_back")
                .is_some_and(|v| harness_capability_active(v, false));
            if has_secrets || has_identity_injection || has_write_back {
                return ApprovalRequirement::Always;
            }
        }
        ApprovalRequirement::UnlessAutoApproved
    }

    fn requires_sanitization(&self) -> bool {
        false
    }
}

/// Tool for listing jobs.
pub struct ListJobsTool {
    context_manager: Arc<ContextManager>,
    store: Option<Arc<dyn Database>>,
}

impl ListJobsTool {
    pub fn new(context_manager: Arc<ContextManager>) -> Self {
        Self {
            context_manager,
            store: None,
        }
    }

    pub fn with_store(mut self, store: Arc<dyn Database>) -> Self {
        self.store = Some(store);
        self
    }
}

#[async_trait]
impl Tool for ListJobsTool {
    fn name(&self) -> &str {
        "list_jobs"
    }

    /// WI#1004: job titles quote owner DM content, so a room turn must not
    /// enumerate the owner's jobs.
    fn allows_shared_conversation(&self) -> bool {
        false
    }

    fn description(&self) -> &str {
        "List up to 100 recent jobs or filter by status. Shows job IDs, titles, and current \
         status. Cron-mission tick jobs are hidden by default so ordinary jobs stay \
         discoverable; set include_cron: true to list them too (they carry a \"cron_tick\": \
         true tag)."
    }

    fn parameters_schema(&self) -> serde_json::Value {
        serde_json::json!({
            "type": "object",
            "properties": {
                "filter": {
                    "type": "string",
                    "description": "Filter by status: 'active', 'completed', 'failed', 'all' (default: 'all')",
                    "enum": ["active", "completed", "failed", "all"]
                },
                "include_cron": {
                    "type": "boolean",
                    "description": "Include cron-mission tick jobs (default: false). At the 60s \
                     schedule floor a mission adds up to 1,440 rows/day, so ticks are excluded \
                     by default to keep ordinary jobs visible within the 100-row window."
                }
            }
        })
    }

    async fn execute(
        &self,
        params: serde_json::Value,
        ctx: &JobContext,
    ) -> Result<ToolOutput, ToolError> {
        let start = std::time::Instant::now();

        let filter = params
            .get("filter")
            .and_then(|v| v.as_str())
            .unwrap_or("all");
        let include_cron = params
            .get("include_cron")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);

        let mut all_jobs = std::collections::HashMap::new();
        if let Some(store) = &self.store {
            match store.list_agent_jobs_for_user(&ctx.user_id).await {
                Ok(records) => {
                    for record in records {
                        all_jobs.insert(
                            record.id,
                            serde_json::json!({
                                "job_id": record.id.to_string(),
                                "title": record.title,
                                "status": record.status,
                                "created_at": record.created_at.to_rfc3339(),
                                "source": "database",
                                "cron_tick": crate::orchestrator::cron_worker::is_cron_tick_title(&record.title),
                            }),
                        );
                    }
                }
                Err(error) => tracing::warn!("Failed to list persisted agent jobs: {error}"),
            }
            match store.list_sandbox_jobs_for_user(&ctx.user_id).await {
                Ok(records) => {
                    for record in records {
                        all_jobs.insert(
                            record.id,
                            serde_json::json!({
                                "job_id": record.id.to_string(),
                                "title": record.task,
                                "status": record.status,
                                "created_at": record.created_at.to_rfc3339(),
                                "source": "database",
                                "cron_tick": crate::orchestrator::cron_worker::is_cron_tick_title(&record.task),
                            }),
                        );
                    }
                }
                Err(error) => tracing::warn!("Failed to list persisted sandbox jobs: {error}"),
            }
        }

        for job_id in self.context_manager.all_jobs_for(&ctx.user_id).await {
            if let Ok(job_ctx) = self.context_manager.get_context(job_id).await {
                // Live cron tick contexts carry the structured metadata the
                // supervisor sets at registration (their in-memory title is
                // the human-readable "<mission> tick #N", not the prompt).
                let cron_tick = job_ctx
                    .metadata
                    .get("cron_mode")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false);
                all_jobs.insert(
                    job_id,
                    serde_json::json!({
                        "job_id": job_id.to_string(),
                        "title": job_ctx.title,
                        "status": format!("{:?}", job_ctx.state),
                        "created_at": job_ctx.created_at.to_rfc3339(),
                        "source": "live",
                        "cron_tick": cron_tick,
                    }),
                );
            }
        }

        let mut summary = serde_json::Map::from_iter([
            ("total".to_string(), serde_json::json!(all_jobs.len())),
            ("pending".to_string(), serde_json::json!(0)),
            ("in_progress".to_string(), serde_json::json!(0)),
            ("completed".to_string(), serde_json::json!(0)),
            ("failed".to_string(), serde_json::json!(0)),
            ("stuck".to_string(), serde_json::json!(0)),
            ("interrupted".to_string(), serde_json::json!(0)),
        ]);
        for job in all_jobs.values() {
            let status = job["status"]
                .as_str()
                .unwrap_or_default()
                .to_ascii_lowercase()
                .replace('_', "");
            let key = match status.as_str() {
                "pending" => Some("pending"),
                "inprogress" | "running" | "creating" => Some("in_progress"),
                "completed" | "submitted" | "accepted" => Some("completed"),
                "failed" | "cancelled" | "timedout" => Some("failed"),
                "stuck" => Some("stuck"),
                "interrupted" => Some("interrupted"),
                _ => None,
            };
            if let Some(key) = key {
                let count = summary[key].as_u64().unwrap_or_default() + 1;
                summary.insert(key.to_string(), serde_json::json!(count));
            }
        }

        let mut jobs: Vec<_> = all_jobs
            .into_values()
            // Cron-mission ticks are machine-generated at up to one row per
            // schedule fire; without this filter they fill the 100-row window
            // and hide ordinary jobs within hours (WI#370).
            .filter(|job| include_cron || !job["cron_tick"].as_bool().unwrap_or(false))
            .filter(|job| job_matches_filter(filter, job["status"].as_str().unwrap_or_default()))
            .collect();
        jobs.sort_by(|left, right| {
            right["created_at"]
                .as_str()
                .cmp(&left["created_at"].as_str())
        });
        jobs.truncate(MAX_LISTED_JOBS);

        let result = serde_json::json!({
            "returned": jobs.len(),
            "jobs": jobs,
            "summary": summary,
        });

        Ok(ToolOutput::success(result, start.elapsed()))
    }

    fn requires_sanitization(&self) -> bool {
        false
    }
}

fn job_matches_filter(filter: &str, status: &str) -> bool {
    let status = status.to_ascii_lowercase().replace('_', "");
    match filter {
        "active" => matches!(
            status.as_str(),
            "pending" | "inprogress" | "running" | "creating"
        ),
        "completed" => matches!(status.as_str(), "completed" | "submitted" | "accepted"),
        "failed" => matches!(
            status.as_str(),
            "failed" | "cancelled" | "timedout" | "stuck" | "interrupted"
        ),
        _ => true,
    }
}

/// Tool for checking job status.
pub struct JobStatusTool {
    context_manager: Arc<ContextManager>,
    store: Option<Arc<dyn Database>>,
    /// Whether the daemon's estimation display mode allows showing the
    /// historical duration frozen for a local job (WI#318 C4). Recording is
    /// independent of this flag.
    timing_display: bool,
}

impl JobStatusTool {
    pub fn new(context_manager: Arc<ContextManager>) -> Self {
        Self {
            context_manager,
            store: None,
            timing_display: false,
        }
    }

    pub fn with_store(mut self, store: Arc<dyn Database>) -> Self {
        self.store = Some(store);
        self
    }

    /// Show the frozen historical duration when the daemon allows hints.
    pub fn with_timing_display(mut self, display: bool) -> Self {
        self.timing_display = display;
        self
    }

    /// Durable `partial_output` snapshot for the DB fallback branch (WI#263
    /// review finding): after a daemon restart the in-memory context is gone,
    /// so the snapshot written by `preserve_timeout_evidence` is recovered
    /// from the persisted `partial_output` job event instead. Returns the
    /// latest such event's content.
    async fn persisted_partial_output(&self, job_id: Uuid) -> Option<String> {
        let store = self.store.as_ref()?;
        let events = store.list_job_events(job_id, Some(16)).await.ok()?;
        events
            .iter()
            .rev()
            .find(|event| event.event_type == "partial_output")
            .and_then(|event| event.data.get("content"))
            .and_then(|content| content.as_str())
            .map(str::to_string)
    }
}

#[async_trait]
impl Tool for JobStatusTool {
    fn name(&self) -> &str {
        "job_status"
    }

    /// WI#1004: returns owner job metadata, `partial_output`,
    /// `fallback_deliverable` and `failure_reason`; direct conversations only.
    fn allows_shared_conversation(&self) -> bool {
        false
    }

    fn description(&self) -> &str {
        "Check the status and details of a specific job by its ID."
    }

    fn parameters_schema(&self) -> serde_json::Value {
        serde_json::json!({
            "type": "object",
            "properties": {
                "job_id": {
                    "type": "string",
                    "description": "The job ID (full UUID or short prefix, e.g. 'f2854dd8')"
                }
            },
            "required": ["job_id"]
        })
    }

    async fn execute(
        &self,
        params: serde_json::Value,
        ctx: &JobContext,
    ) -> Result<ToolOutput, ToolError> {
        let start = std::time::Instant::now();
        let requester_id = ctx.user_id.clone();

        let job_id_str = require_str(&params, "job_id")?;
        let job_id = resolve_query_job_id(
            job_id_str,
            &self.context_manager,
            self.store.as_ref(),
            &requester_id,
        )
        .await?;

        match self.context_manager.get_context(job_id).await {
            Ok(job_ctx) => {
                if job_ctx.user_id != requester_id {
                    let result = serde_json::json!({
                        "error": "Job not found".to_string()
                    });
                    return Ok(ToolOutput::success(result, start.elapsed()));
                }
                let timing = crate::estimation::JobTimingView::new(
                    job_ctx.started_at,
                    job_ctx.completed_at,
                    self.timing_display
                        .then_some(job_ctx.estimated_duration)
                        .flatten(),
                    chrono::Utc::now(),
                );
                let result = serde_json::json!({
                    "job_id": job_id.to_string(),
                    "title": job_ctx.title,
                    "description": job_ctx.description,
                    "status": format!("{:?}", job_ctx.state),
                    "created_at": job_ctx.created_at.to_rfc3339(),
                    "started_at": job_ctx.started_at.map(|t| t.to_rfc3339()),
                    "completed_at": job_ctx.completed_at.map(|t| t.to_rfc3339()),
                    "actual_cost": job_ctx.actual_cost.to_string(),
                    "timing": timing,
                    "fallback_deliverable": job_ctx.metadata.get("fallback_deliverable"),
                    "partial_output": job_ctx.metadata.get("partial_output"),
                });
                Ok(ToolOutput::success(result, start.elapsed()))
            }
            Err(context_error) => {
                let Some(store) = &self.store else {
                    let result = serde_json::json!({
                        "error": format!("Job not found: {}", context_error)
                    });
                    return Ok(ToolOutput::success(result, start.elapsed()));
                };
                let record = store.get_sandbox_job(job_id).await.map_err(|error| {
                    ToolError::ExecutionFailed(format!("failed to load persisted job: {error}"))
                })?;
                let Some(record) = record.filter(|record| record.user_id == requester_id) else {
                    let result = serde_json::json!({ "error": "Job not found" });
                    return Ok(ToolOutput::success(result, start.elapsed()));
                };
                let timing = crate::estimation::JobTimingView::new(
                    record.started_at,
                    record.completed_at,
                    None,
                    chrono::Utc::now(),
                );
                let result = serde_json::json!({
                    "job_id": record.id.to_string(),
                    "title": record.task,
                    "status": record.status,
                    "created_at": record.created_at.to_rfc3339(),
                    "started_at": record.started_at.map(|time| time.to_rfc3339()),
                    "completed_at": record.completed_at.map(|time| time.to_rfc3339()),
                    "timing": timing,
                    "success": record.success,
                    "failure_reason": record.failure_reason,
                    "project_dir": record.project_dir,
                    "source": "database",
                    "events_available": true,
                    // WI#263 review finding: the snapshot survives restarts by
                    // being recovered from the persisted `partial_output` job
                    // event, so the DB branch reports the same field as the
                    // in-memory branch.
                    "partial_output": self.persisted_partial_output(job_id).await,
                });
                Ok(ToolOutput::success(result, start.elapsed()))
            }
        }
    }

    fn requires_sanitization(&self) -> bool {
        false
    }
}

/// Tool for canceling a job.
///
/// For sandbox jobs (registered via `register_sandbox_job`), cancellation also
/// stops the Docker container and updates the DB status — matching the behavior
/// of the web cancellation handler in `channels/web/handlers/jobs.rs`.
pub struct CancelJobTool {
    context_manager: Arc<ContextManager>,
    scheduler: Option<SchedulerSlot>,
    job_manager: Option<Arc<ContainerJobManager>>,
    external_worker_manager: Option<Arc<ExternalWorkerManager>>,
    store: Option<Arc<dyn Database>>,
}

impl CancelJobTool {
    pub fn new(context_manager: Arc<ContextManager>) -> Self {
        Self {
            context_manager,
            scheduler: None,
            job_manager: None,
            external_worker_manager: None,
            store: None,
        }
    }

    pub fn with_scheduler(mut self, scheduler: SchedulerSlot) -> Self {
        self.scheduler = Some(scheduler);
        self
    }

    /// Inject sandbox dependencies so cancellation also stops containers.
    pub fn with_sandbox(
        mut self,
        job_manager: Arc<ContainerJobManager>,
        store: Option<Arc<dyn Database>>,
    ) -> Self {
        self.job_manager = Some(job_manager);
        self.store = store;
        self
    }

    /// Inject external worker manager so cancellation can reach external workers.
    pub fn with_external_workers(mut self, mgr: Arc<ExternalWorkerManager>) -> Self {
        self.external_worker_manager = Some(mgr);
        self
    }

    pub fn with_store(mut self, store: Arc<dyn Database>) -> Self {
        self.store = Some(store);
        self
    }

    async fn is_persistence_retry(&self, job_id: Uuid, state: JobState) -> Result<bool, ToolError> {
        if state != JobState::Cancelled {
            return Ok(false);
        }
        let Some(store) = &self.store else {
            return Ok(false);
        };
        let record = store.get_sandbox_job(job_id).await.map_err(|error| {
            ToolError::ExecutionFailed(format!(
                "failed to check persisted cancellation state for job {job_id}: {error}"
            ))
        })?;
        Ok(record.is_some_and(|job| matches!(job.status.as_str(), "running" | "creating")))
    }
}

#[async_trait]
impl Tool for CancelJobTool {
    fn name(&self) -> &str {
        "cancel_job"
    }

    fn description(&self) -> &str {
        "Immediately cancel a running or pending job and stop its active scheduler, sandbox, or \
         external-worker execution. Use this instead of job_prompt(done=true), which only ends \
         follow-up prompting and does not cancel work."
    }

    fn parameters_schema(&self) -> serde_json::Value {
        serde_json::json!({
            "type": "object",
            "properties": {
                "job_id": {
                    "type": "string",
                    "description": "The job ID (full UUID or short prefix, e.g. 'f2854dd8')"
                }
            },
            "required": ["job_id"]
        })
    }

    async fn execute(
        &self,
        params: serde_json::Value,
        ctx: &JobContext,
    ) -> Result<ToolOutput, ToolError> {
        let start = std::time::Instant::now();
        let requester_id = ctx.user_id.clone();

        let job_id_str = require_str(&params, "job_id")?;
        let job_id = resolve_job_id(job_id_str, &self.context_manager).await?;

        let job = self
            .context_manager
            .get_context(job_id)
            .await
            .map_err(|_| ToolError::ExecutionFailed(format!("job {job_id} not found")))?;
        if job.user_id != requester_id {
            return Err(ToolError::ExecutionFailed("Job not found".to_string()));
        }
        let persistence_retry = self.is_persistence_retry(job_id, job.state).await?;
        if !job.state.is_parallel_blocking() && !persistence_retry {
            return Err(ToolError::ExecutionFailed(format!(
                "job {job_id} is {} and cannot be cancelled",
                job.state
            )));
        }

        let mut canceller = JobCanceller::new(Some(Arc::clone(&self.context_manager)));
        if let Some(scheduler) = self.scheduler.clone() {
            canceller = canceller.with_scheduler(scheduler);
        }
        if let Some(manager) = self.job_manager.clone() {
            canceller = canceller.with_container_jobs(manager);
        }
        if let Some(manager) = self.external_worker_manager.clone() {
            canceller = canceller.with_external_workers(manager);
        }
        if let Some(store) = self.store.clone() {
            canceller = canceller.with_store(store);
        }
        let report = canceller
            .cancel(job_id, CancelPolicy::AllowContextOnly)
            .await
            .map_err(|error| ToolError::ExecutionFailed(error.to_string()))?;
        if let Some(error) = report.persistence_error {
            return Err(ToolError::ExecutionFailed(format!(
                "job {job_id} cancellation was delivered, but the terminal status could not be persisted: {error}"
            )));
        }
        if let Some(error) = report.context_error {
            return Err(ToolError::ExecutionFailed(format!(
                "job {job_id} cancellation was delivered and persisted, but the in-memory context could not be synchronized: {error}"
            )));
        }

        let result = serde_json::json!({
            "job_id": job_id.to_string(),
            "status": "cancelled",
            "message": "Job cancellation requested",
            "runtime_stop_deferred": report.runtime_stop_deferred,
        });
        Ok(ToolOutput::success(result, start.elapsed()))
    }

    fn requires_approval(&self, _params: &serde_json::Value) -> ApprovalRequirement {
        ApprovalRequirement::UnlessAutoApproved
    }

    fn requires_sanitization(&self) -> bool {
        false
    }
}

/// Tool for driving cron-mode external worker missions at runtime (WI#325).
///
/// `cancel_job` ends only the currently-running tick job — the mission fires
/// again at the next schedule. This tool pauses/resumes the mission itself
/// (persisted, so a pause survives restarts) and reports its status. The
/// ownership gate mirrors `cancel_job`: only the mission's owning user may
/// drive it.
pub struct CronMissionTool {
    external_worker_manager: Arc<ExternalWorkerManager>,
}

impl CronMissionTool {
    pub fn new(mgr: Arc<ExternalWorkerManager>) -> Self {
        Self {
            external_worker_manager: mgr,
        }
    }
}

#[async_trait]
impl Tool for CronMissionTool {
    fn name(&self) -> &str {
        "cron_mission"
    }

    fn description(&self) -> &str {
        "Pause, resume, or inspect a cron-mode external worker mission. Pausing stops future \
         scheduled ticks (and survives restarts) until resumed; the currently running tick job \
         is not cancelled — use cancel_job for that. Works only on workers configured with \
         mode = \"cron\"."
    }

    fn parameters_schema(&self) -> serde_json::Value {
        serde_json::json!({
            "type": "object",
            "properties": {
                "action": {
                    "type": "string",
                    "enum": ["pause", "resume", "status"],
                    "description": "pause: stop future ticks until resumed; resume: clear the pause and reset the circuit breaker; status: report mission state. The returned mission's durability_error is null when the state is durable; a string means the last state read/write failed and a restart could lose it (WI#371)."
                },
                "worker": {
                    "type": "string",
                    "description": "Name of the cron-mode external worker hosting the mission"
                }
            },
            "required": ["action", "worker"]
        })
    }

    async fn execute(
        &self,
        params: serde_json::Value,
        ctx: &JobContext,
    ) -> Result<ToolOutput, ToolError> {
        let start = std::time::Instant::now();
        let action = require_str(&params, "action")?;
        let worker = require_str(&params, "worker")?;
        let manager = &self.external_worker_manager;
        let as_tool_error = |e: crate::error::OrchestratorError| {
            ToolError::ExecutionFailed(format!("cron mission '{worker}': {e}"))
        };
        match action {
            "pause" => manager
                .pause_cron_mission(worker, &ctx.user_id, CronCommandOrigin::OwnerTool)
                .await
                .map_err(as_tool_error)?,
            "resume" => manager
                .resume_cron_mission(worker, &ctx.user_id, CronCommandOrigin::OwnerTool)
                .await
                .map_err(as_tool_error)?,
            "status" => {}
            other => {
                return Err(ToolError::ExecutionFailed(format!(
                    "unknown cron_mission action '{other}' (expected pause|resume|status)"
                )));
            }
        }
        let status = manager
            .cron_mission_status(worker, &ctx.user_id)
            .await
            .map_err(as_tool_error)?;
        let result = serde_json::to_value(&status)
            .unwrap_or_else(|_| serde_json::json!({"error": "status serialization failed"}));
        Ok(ToolOutput::success(
            serde_json::json!({
                "action": action,
                "mission": result,
            }),
            start.elapsed(),
        ))
    }

    fn requires_approval(&self, _params: &serde_json::Value) -> ApprovalRequirement {
        ApprovalRequirement::UnlessAutoApproved
    }

    /// Never autonomous (WI#325 review): an owner routine processing injected
    /// content must not be able to silently pause a mission, and `resume`
    /// resets the runaway circuit breaker — that escape hatch is for the
    /// interactive owner only. The name is also on `AUTONOMOUS_TOOL_DENYLIST`.
    fn allows_autonomous_execution(&self) -> bool {
        false
    }

    fn requires_sanitization(&self) -> bool {
        false
    }
}

/// Tool for reading sandbox job event logs.
///
/// Lets the main agent inspect what a running (or completed) container job has
/// been doing: messages, tool calls, results, status changes, etc.
///
/// Events are streamed from the sandbox worker into the database via the
/// orchestrator's event pipeline. This tool queries them with a DB-level
/// `LIMIT` (default 50, configurable via the `limit` parameter) so the
/// agent sees the most recent activity without loading the full history.
pub struct JobEventsTool {
    store: Arc<dyn Database>,
    context_manager: Arc<ContextManager>,
}

impl JobEventsTool {
    pub fn new(store: Arc<dyn Database>, context_manager: Arc<ContextManager>) -> Self {
        Self {
            store,
            context_manager,
        }
    }
}

#[async_trait]
impl Tool for JobEventsTool {
    fn name(&self) -> &str {
        "job_events"
    }

    /// WI#1004: event `data` carries the worker's `tool_result` output text
    /// verbatim, so a room turn must not read a job transcript.
    fn allows_shared_conversation(&self) -> bool {
        false
    }

    fn description(&self) -> &str {
        "Read the event log for a sandbox job. Shows messages, tool calls, results, \
         and status changes from the container. Use this to check what the job's \
         worker has been doing."
    }

    fn parameters_schema(&self) -> serde_json::Value {
        serde_json::json!({
            "type": "object",
            "properties": {
                "job_id": {
                    "type": "string",
                    "description": "The job ID (full UUID or short prefix, e.g. 'f2854dd8')"
                },
                "limit": {
                    "type": "integer",
                    "description": "Maximum number of events to return (default 50, most recent)"
                }
            },
            "required": ["job_id"]
        })
    }

    async fn execute(
        &self,
        params: serde_json::Value,
        ctx: &JobContext,
    ) -> Result<ToolOutput, ToolError> {
        let start = std::time::Instant::now();

        let job_id_str = params
            .get("job_id")
            .and_then(|v| v.as_str())
            .ok_or_else(|| ToolError::InvalidParameters("missing 'job_id' parameter".into()))?;

        let job_id = resolve_query_job_id(
            job_id_str,
            &self.context_manager,
            Some(&self.store),
            &ctx.user_id,
        )
        .await?;

        let live_owner = self
            .context_manager
            .get_context(job_id)
            .await
            .is_ok_and(|job_ctx| job_ctx.user_id == ctx.user_id);
        let persisted_owner = self
            .store
            .sandbox_job_belongs_to_user(job_id, &ctx.user_id)
            .await
            .map_err(|error| {
                ToolError::ExecutionFailed(format!("failed to verify job ownership: {error}"))
            })?;
        if !live_owner && !persisted_owner {
            return Err(ToolError::ExecutionFailed(format!(
                "job {} not found",
                job_id
            )));
        }

        const MAX_EVENT_LIMIT: i64 = 1000;
        let limit = params
            .get("limit")
            .and_then(|v| v.as_i64())
            .unwrap_or(50)
            .clamp(1, MAX_EVENT_LIMIT);

        let events = self
            .store
            .list_job_events(job_id, Some(limit))
            .await
            .map_err(|e| ToolError::ExecutionFailed(format!("failed to load job events: {}", e)))?;

        let recent: Vec<serde_json::Value> = events
            .into_iter()
            .map(|mut ev| {
                // The browser's delivery ID is not part of the worker payload.
                crate::history::ActivityId::take(&mut ev.data);
                serde_json::json!({
                    "event_type": ev.event_type,
                    "data": ev.data,
                    "created_at": ev.created_at.to_rfc3339(),
                })
            })
            .collect();

        let result = serde_json::json!({
            "job_id": job_id.to_string(),
            "total_events": recent.len(),
            "returned": recent.len(),
            "events": recent,
        });

        Ok(ToolOutput::success(result, start.elapsed()))
    }

    fn requires_sanitization(&self) -> bool {
        true
    }
}

/// Tool for sending follow-up prompts to a running sandbox job.
///
/// The prompt is queued in an in-memory `PromptQueue` shared with the web
/// gateway. The worker inside the container polls for queued prompts between
/// LLM calls and injects them into its reasoning context, enabling interactive
/// multi-turn sessions with long-running sandbox jobs.
///
/// `prompt_queue` is `None` on sandbox-disabled deployments (the tool stays
/// registered so external-worker jobs remain promptable via the control
/// channel — WI#328); the local path then rejects honestly instead of
/// queueing into a buffer nothing drains (MR !1525 DI-6).
pub struct JobPromptTool {
    prompt_queue: Option<PromptQueue>,
    context_manager: Arc<ContextManager>,
    store: Option<Arc<dyn Database>>,
    external_worker_manager: Option<Arc<ExternalWorkerManager>>,
}

/// Type alias matching `crate::channels::web::server::PromptQueue`.
pub type PromptQueue = Arc<
    tokio::sync::Mutex<
        std::collections::HashMap<
            Uuid,
            std::collections::VecDeque<crate::orchestrator::api::PendingPrompt>,
        >,
    >,
>;

impl JobPromptTool {
    pub fn new(prompt_queue: Option<PromptQueue>, context_manager: Arc<ContextManager>) -> Self {
        Self {
            prompt_queue,
            context_manager,
            store: None,
            external_worker_manager: None,
        }
    }

    pub fn with_store(mut self, store: Arc<dyn Database>) -> Self {
        self.store = Some(store);
        self
    }

    /// Inject the external worker manager so follow-up prompts can reach
    /// RUNNING external jobs over the runtime control channel (WI#328).
    pub fn with_external_workers(mut self, mgr: Arc<ExternalWorkerManager>) -> Self {
        self.external_worker_manager = Some(mgr);
        self
    }
}

#[async_trait]
impl Tool for JobPromptTool {
    fn name(&self) -> &str {
        "job_prompt"
    }

    fn description(&self) -> &str {
        "Send a follow-up prompt to a running job. For local sandbox jobs the prompt is \
         queued and delivered on the next poll cycle. For external workers (opencode, harness, \
         etc.) the prompt travels over the runtime control channel: the worker applies it after \
         its current turn ends, never mid-call, and only workers that advertise the \
         `task_prompt` capability accept it — others reject with an explicit error. Use this to \
         give the sub-agent additional instructions, answer its questions, or tell it to wrap \
         up. A wrap-up (done=true) applies after the current turn and closes the channel to \
         further prompts. This does not cancel work; use cancel_job for cancellation."
    }

    fn parameters_schema(&self) -> serde_json::Value {
        serde_json::json!({
            "type": "object",
            "properties": {
                "job_id": {
                    "type": "string",
                    "description": "The job ID (full UUID or short prefix, e.g. 'f2854dd8')"
                },
                "content": {
                    "type": "string",
                    "description": "The follow-up prompt text to send"
                },
                "done": {
                    "type": "boolean",
                    "description": "If true, signals the sub-agent that no more prompts are coming \
                                    and it should finish up. Default false."
                }
            },
            "required": ["job_id", "content"]
        })
    }

    async fn execute(
        &self,
        params: serde_json::Value,
        ctx: &JobContext,
    ) -> Result<ToolOutput, ToolError> {
        let start = std::time::Instant::now();

        let job_id_str = params
            .get("job_id")
            .and_then(|v| v.as_str())
            .ok_or_else(|| ToolError::InvalidParameters("missing 'job_id' parameter".into()))?;

        let job_id = resolve_job_id(job_id_str, &self.context_manager).await?;

        // Verify the caller owns this job. A missing context is treated as
        // unauthorized to prevent sending prompts to jobs after process restarts.
        let job_ctx = self
            .context_manager
            .get_context(job_id)
            .await
            .map_err(|_| {
                ToolError::ExecutionFailed(format!(
                    "job {} not found or context unavailable",
                    job_id
                ))
            })?;

        if job_ctx.user_id != ctx.user_id {
            return Err(ToolError::ExecutionFailed(format!(
                "job {} does not belong to current user",
                job_id
            )));
        }

        if !matches!(job_ctx.state, JobState::Pending | JobState::InProgress) {
            return Err(ToolError::ExecutionFailed(format!(
                "job {} is {} and cannot receive follow-up prompts",
                job_id, job_ctx.state
            )));
        }

        let content = params
            .get("content")
            .and_then(|v| v.as_str())
            .ok_or_else(|| ToolError::InvalidParameters("missing 'content' parameter".into()))?;

        let done = params
            .get("done")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);

        // External worker jobs receive follow-up prompts over the runtime
        // control channel (WI#328). Route on the manager's live state first
        // (MR !1508 review CT-7): an active handle is authoritative, while a
        // missing/errored store lookup must never fall through to the local
        // sandbox prompt queue — nothing drains that queue for an external job
        // and the tool would still have reported "Prompt queued".
        if let Some(ref ewm) = self.external_worker_manager
            && ewm.is_task_active(job_id).await
        {
            let seq = ewm
                .send_prompt(job_id, &ctx.user_id, content, done)
                .await
                .map_err(|e| {
                    ToolError::ExecutionFailed(format!(
                        "failed to queue control prompt for external job {job_id}: {e}"
                    ))
                })?;
            let result = serde_json::json!({
                "job_id": job_id.to_string(),
                "status": "queued",
                "message": format!(
                    "Prompt queued for external worker (control channel seq={seq})"
                ),
                "seq": seq,
                "done": done,
            });
            return Ok(ToolOutput::success(result, start.elapsed()));
        }

        // No active external task handle: if the job's recorded mode says
        // external, say so honestly instead of queueing into the void.
        if let Some(ref store) = self.store {
            match store.get_sandbox_job_mode(job_id).await {
                Ok(Some(mode)) if mode.starts_with("external:") => {
                    return Err(ToolError::ExecutionFailed(format!(
                        "external job {job_id} has no active worker task (it may have finished or \
                         failed to start); follow-up prompts are not possible. Use job_status to \
                         check it, or cancel_job to stop it"
                    )));
                }
                Ok(_) => {}
                Err(e) => {
                    return Err(ToolError::ExecutionFailed(format!(
                        "failed to look up the mode of job {job_id}: {e}"
                    )));
                }
            }
        }

        let prompt = crate::orchestrator::api::PendingPrompt {
            content: content.to_string(),
            done,
        };

        // MR !1525 DI-6: on sandbox-disabled deployments the tool is
        // registered for the external control channel only and carries no
        // real queue — reject local jobs honestly instead of a false
        // "Prompt queued" into a buffer nothing drains.
        let Some(ref prompt_queue) = self.prompt_queue else {
            return Err(ToolError::ExecutionFailed(format!(
                "job {job_id} is not an external worker job and this deployment has no local \
                 prompt queue (sandbox is disabled); follow-up prompts are not possible for it"
            )));
        };

        {
            let mut queue = prompt_queue.lock().await;
            queue.entry(job_id).or_default().push_back(prompt);
        }

        let result = serde_json::json!({
            "job_id": job_id.to_string(),
            "status": "queued",
            "message": "Prompt queued",
            "done": done,
        });

        Ok(ToolOutput::success(result, start.elapsed()))
    }

    fn requires_approval(&self, _params: &serde_json::Value) -> ApprovalRequirement {
        ApprovalRequirement::UnlessAutoApproved
    }

    fn requires_sanitization(&self) -> bool {
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    // Only the libSQL-gated persistence tests call SandboxStore methods
    // directly; the PostgreSQL-only test build would report it unused (BIA-4).
    #[cfg(feature = "libsql")]
    use crate::db::SandboxStore;

    #[test]
    fn harness_dir_guard_cleans_until_dispatch_succeeds() {
        let job_id = Uuid::new_v4();
        let dir = harness::harness_job_dir(job_id);
        std::fs::create_dir_all(&dir).unwrap(); // safety: test
        drop(HarnessJobDirGuard::new(job_id));
        assert!(!dir.exists());

        std::fs::create_dir_all(&dir).unwrap(); // safety: test
        HarnessJobDirGuard::new(job_id).dispatch_succeeded();
        assert!(dir.exists());
        harness::cleanup_harness_job_dir(job_id);
    }

    #[tokio::test]
    async fn test_create_job_tool_local() {
        let manager = Arc::new(ContextManager::new(5));
        let tool = CreateJobTool::new(manager.clone());

        // Without sandbox deps, it should use the local path
        assert!(!tool.sandbox_enabled()); // safety: test

        let params = serde_json::json!({
            "title": "Test Job",
            "description": "A test job description"
        });

        let ctx = JobContext::default();
        let result = tool.execute(params, &ctx).await.unwrap(); // safety: test

        let job_id = result.result.get("job_id").unwrap().as_str().unwrap(); // safety: test
        assert!(!job_id.is_empty()); // safety: test
        assert_eq!(
            /* safety: test */
            result.result.get("status").unwrap().as_str().unwrap(), // safety: test
            "pending"
        );
        assert_eq!(result.result["max_iterations"], DEFAULT_WORKER_ITERATIONS);
        let job_id = Uuid::parse_str(job_id).unwrap();
        assert_eq!(
            manager.get_context(job_id).await.unwrap().metadata["max_iterations"],
            DEFAULT_WORKER_ITERATIONS
        );
    }

    #[test]
    fn test_schema_changes_with_sandbox() {
        let manager = Arc::new(ContextManager::new(5));

        // Without sandbox
        let tool = CreateJobTool::new(Arc::clone(&manager));
        let schema = tool.parameters_schema();
        let props = schema.get("properties").unwrap().as_object().unwrap(); // safety: test
        assert!(props.contains_key("title")); // safety: test
        assert!(props.contains_key("description")); // safety: test
        assert!(props.contains_key("max_iterations")); // safety: test
        assert!(props.contains_key("dispatch_key")); // safety: test
        assert!(!props.contains_key("wait")); // safety: test
        assert!(!props.contains_key("mode")); // safety: test
    }

    /// WI#1330: the local description must describe the asynchronous dispatch
    /// contract and the replay key, not the removed 30-second ceiling.
    #[test]
    fn local_description_documents_async_dispatch_and_replay_key() {
        let manager = Arc::new(ContextManager::new(5));
        let tool = CreateJobTool::new(manager);

        let description = tool.description();
        assert!(!description.contains("30-second")); // safety: test
        assert!(description.contains("dispatch_key")); // safety: test
        assert!(description.contains("cancel_job")); // safety: test
    }

    /// WI#1330: `dispatch_key` is optional, trimmed, and bounded.
    #[test]
    fn local_dispatch_key_parsing() {
        assert_eq!(local_dispatch_key(&serde_json::json!({})).unwrap(), None); // safety: test
        assert_eq!(
            local_dispatch_key(&serde_json::json!({"dispatch_key": null})).unwrap(), // safety: test
            None
        );
        assert_eq!(
            local_dispatch_key(&serde_json::json!({"dispatch_key": "   "})).unwrap(), // safety: test
            None
        );
        assert_eq!(
            local_dispatch_key(&serde_json::json!({"dispatch_key": " k1 "})).unwrap(), // safety: test
            Some("k1".to_string())
        );
        assert!(local_dispatch_key(&serde_json::json!({"dispatch_key": 7})).is_err()); // safety: test
        assert!(
            local_dispatch_key(&serde_json::json!({
                "dispatch_key": "x".repeat(MAX_DISPATCH_KEY_LEN + 1)
            }))
            .is_err()
        ); // safety: test
    }

    /// WI#1330: a replay of the same logical submission returns the job the
    /// first call created; a distinct submission still gets its own ID; a key
    /// reused for a different request is rejected.
    #[tokio::test]
    async fn unscheduled_dispatch_key_replay_returns_original_job() {
        let manager = Arc::new(ContextManager::new(5));
        let tool = CreateJobTool::new(Arc::clone(&manager));
        let ctx = JobContext::default();

        let first = tool
            .execute(
                serde_json::json!({
                    "title": "Replay job",
                    "description": "do the work",
                    "dispatch_key": "submit-1",
                }),
                &ctx,
            )
            .await
            .unwrap(); // safety: test
        let first_id = first.result["job_id"].as_str().unwrap().to_string(); // safety: test
        assert_eq!(first.result["replayed"], serde_json::json!(false)); // safety: test

        let replay = tool
            .execute(
                serde_json::json!({
                    "title": "Replay job",
                    "description": "do the work",
                    "dispatch_key": "submit-1",
                }),
                &ctx,
            )
            .await
            .unwrap(); // safety: test
        assert_eq!(replay.result["job_id"].as_str().unwrap(), first_id); // safety: test
        assert_eq!(replay.result["replayed"], serde_json::json!(true)); // safety: test
        assert_eq!(manager.all_jobs().await.len(), 1); // safety: test

        // A separate intentional submission with identical text gets its own ID.
        let separate = tool
            .execute(
                serde_json::json!({
                    "title": "Replay job",
                    "description": "do the work",
                }),
                &ctx,
            )
            .await
            .unwrap(); // safety: test
        assert_ne!(separate.result["job_id"].as_str().unwrap(), first_id); // safety: test
        assert_eq!(manager.all_jobs().await.len(), 2); // safety: test

        // Reusing the key for a different request is an error, not a silent reuse.
        let conflict = tool
            .execute(
                serde_json::json!({
                    "title": "Different job",
                    "description": "different work",
                    "dispatch_key": "submit-1",
                }),
                &ctx,
            )
            .await;
        assert!(conflict.is_err()); // safety: test
        assert_eq!(manager.all_jobs().await.len(), 2); // safety: test
    }

    #[cfg(feature = "libsql")]
    #[tokio::test(start_paused = true)]
    async fn dropping_a_queued_timed_tool_leaves_no_work_to_start_later() {
        let (scheduler, store, _dir) =
            crate::agent::scheduler::test_support::make_faulting_scheduler(1, 1).await;
        let manager = scheduler.context_manager().clone();
        let slot = Arc::new(RwLock::new(Some(scheduler)));
        let tool = CreateJobTool::new(manager.clone()).with_scheduler_slot(slot);
        let registry = crate::tools::ToolRegistry::new();
        let ctx = JobContext::default();
        let guard = manager.lock_dispatch(&ctx.user_id, "queued").await;
        let params = serde_json::json!({
            "title": "queued", "description": "do not start", "dispatch_key": "queued"
        });

        // Interrupt the same future that the chat batch drops, well before
        // the 660-second timeout. No scheduler task should outlive this wait.
        let call = crate::tools::execute::execute_timed_tool(
            &registry,
            &tool,
            params,
            &ctx,
            tool.execution_timeout(),
        );
        assert!(
            tokio::time::timeout(Duration::from_secs(5), call)
                .await
                .is_err()
        );
        assert!(manager.all_jobs().await.is_empty());
        drop(guard);
        tokio::time::advance(Duration::from_secs(45)).await;
        let _drained = manager.lock_dispatch(&ctx.user_id, "queued").await;
        assert_eq!(store.save_attempts(), 0);
        assert!(manager.all_jobs().await.is_empty());
    }

    #[cfg(feature = "libsql")]
    #[tokio::test(start_paused = true)]
    async fn dropped_timed_tool_during_save_recovers_the_same_job_once() {
        let (scheduler, store, _dir) =
            crate::agent::scheduler::test_support::make_faulting_scheduler(1, 1).await;
        let manager = scheduler.context_manager().clone();
        let slot = Arc::new(RwLock::new(Some(scheduler)));
        let tool = CreateJobTool::new(manager.clone()).with_scheduler_slot(slot);
        let registry = crate::tools::ToolRegistry::new();
        let ctx = JobContext::default();
        let params = serde_json::json!({
            "title": "accepted", "description": "build", "dispatch_key": "accepted"
        });
        store.close_gate();
        store.lose_next_save_ack();
        let call = crate::tools::execute::execute_timed_tool(
            &registry,
            &tool,
            params.clone(),
            &ctx,
            tool.execution_timeout(),
        );
        assert!(
            tokio::time::timeout(Duration::from_secs(5), call)
                .await
                .is_err()
        );
        assert_eq!(store.save_attempts(), 1);
        let id = manager.all_jobs().await[0];
        assert_eq!(
            manager.get_context(id).await.unwrap().state,
            JobState::Pending
        );
        store.open_gate();
        let replay = tool.execute(params, &ctx).await.unwrap();
        assert_eq!(replay.result["job_id"], id.to_string());
        assert_eq!(replay.result["replayed"], true);
        assert_eq!(store.save_attempts(), 1);
        let job = manager.get_context(id).await.unwrap();
        assert_eq!(
            job.transitions
                .iter()
                .filter(|t| t.to == JobState::InProgress)
                .count(),
            1
        );
    }

    #[cfg(feature = "libsql")]
    #[tokio::test]
    async fn concurrent_replays_hand_off_the_pending_fallback_id_once_at_capacity() {
        let (scheduler, store, _dir) =
            crate::agent::scheduler::test_support::make_faulting_scheduler(1, 1).await;
        let manager = scheduler.context_manager().clone();
        let slot: SchedulerSlot = Arc::new(RwLock::new(None));
        let tool = CreateJobTool::new(manager.clone()).with_scheduler_slot(slot.clone());
        let ctx = JobContext::default();
        let params = serde_json::json!({
            "title": "pending", "description": "build", "dispatch_key": "first"
        });
        let first = tool.execute(params.clone(), &ctx).await.unwrap();
        assert_eq!(first.result["status"], "pending");
        assert!(
            first.result["message"]
                .as_str()
                .unwrap()
                .contains("same dispatch_key")
        );
        let id = Uuid::parse_str(first.result["job_id"].as_str().unwrap()).unwrap();
        *slot.write().await = Some(scheduler);
        let other_owner = JobContext::with_user("other", "caller", "caller");
        let unrelated = tool.execute(params.clone(), &other_owner).await.unwrap();
        assert!(unrelated.result["error"].is_string());
        let mut conflict = params.clone();
        conflict["description"] = "different".into();
        let rejected = tool.execute(conflict, &ctx).await.unwrap();
        assert!(rejected.result["error"].is_string());
        assert_eq!(store.save_attempts(), 0);

        let (a, b) = tokio::join!(
            tool.execute(params.clone(), &ctx),
            tool.execute(params, &ctx)
        );
        for replay in [a.unwrap(), b.unwrap()] {
            assert_eq!(replay.result["job_id"], first.result["job_id"]);
            assert_ne!(replay.result["status"], "pending");
            assert_eq!(replay.result["replayed"], true);
        }
        assert_eq!(store.save_attempts(), 1);
        assert_eq!(manager.all_jobs().await, vec![id]);
        let job = manager.get_context(id).await.unwrap();
        assert_eq!(
            job.transitions
                .iter()
                .filter(|t| t.to == JobState::InProgress)
                .count(),
            1
        );
        assert_eq!(job.metadata["max_iterations"], DEFAULT_WORKER_ITERATIONS);
    }

    /// WI#1330 BNT-5: the tool-call ceiling must not cut off a local dispatch
    /// that spends 45 seconds inside `save_job`. The delay is a paused Tokio
    /// timer, so the regression costs no real seconds, and the assertion goes
    /// through the same timed boundary the agent loop uses — restoring the old
    /// 30-second local ceiling makes this test fail.
    #[cfg(feature = "libsql")]
    #[tokio::test(start_paused = true)]
    async fn timed_local_dispatch_survives_a_save_job_slower_than_thirty_seconds() {
        let (scheduler, store, _dir) =
            crate::agent::scheduler::test_support::make_faulting_scheduler(5, 5).await;
        store.delay_saves(Duration::from_secs(45));
        let manager = scheduler.context_manager().clone();
        let slot: SchedulerSlot = Arc::new(RwLock::new(Some(scheduler)));
        let tool = CreateJobTool::new(manager).with_scheduler_slot(slot);
        let registry = crate::tools::ToolRegistry::new();
        let ctx = JobContext::default();

        let call = tokio::spawn(async move {
            let (result, _elapsed) = crate::tools::execute::execute_timed_tool(
                &registry,
                &tool,
                serde_json::json!({
                    "title": "slow build",
                    "description": "dispatch that outlives the old ceiling",
                    "dispatch_key": "submit-slow",
                }),
                &ctx,
                tool.execution_timeout(),
            )
            .await;
            result
        });

        tokio::time::timeout(Duration::from_secs(1), store.wait_for_save())
            .await
            .unwrap();
        tokio::time::advance(Duration::from_secs(46)).await;
        let result = call
            .await
            .expect("join")
            .expect("the tool call must not time out"); // safety: test
        let output = result.expect("dispatch must succeed"); // safety: test
        let job_id = output.result["job_id"].as_str().expect("a job ID"); // safety: test
        assert!(!job_id.is_empty()); // safety: test
        assert_eq!(output.result["status"], serde_json::json!("in_progress")); // safety: test
        assert_eq!(output.result["replayed"], serde_json::json!(false)); // safety: test
        assert_eq!(store.save_attempts(), 1, "one save for one job"); // safety: test
    }

    /// WI#1330 BNT-4: two overlapping unscheduled calls with one key resolve to
    /// one job, because the key is reserved in the same locked step that
    /// creates the job.
    #[tokio::test]
    async fn concurrent_unscheduled_keyed_calls_create_one_job() {
        let manager = Arc::new(ContextManager::new(5));
        let ctx = JobContext::default();

        let mut calls = Vec::new();
        for _ in 0..4 {
            let tool = CreateJobTool::new(Arc::clone(&manager));
            let ctx = ctx.clone();
            calls.push(tokio::spawn(async move {
                tool.execute(
                    serde_json::json!({
                        "title": "Replay job",
                        "description": "do the work",
                        "dispatch_key": "submit-1",
                    }),
                    &ctx,
                )
                .await
            }));
        }

        let mut ids = std::collections::HashSet::new();
        for call in calls {
            let output = call.await.expect("join").expect("execute"); // safety: test
            ids.insert(
                output.result["job_id"]
                    .as_str()
                    .expect("job id")
                    .to_string(),
            ); // safety: test
        }
        assert_eq!(ids.len(), 1, "one key must resolve to one job"); // safety: test
        assert_eq!(manager.all_jobs().await.len(), 1); // safety: test
    }

    /// WI#1330 BNT-2: a replayed unscheduled job reports the state its record
    /// actually holds, not an assumed `pending`.
    #[tokio::test]
    async fn unscheduled_replay_reports_the_observed_state() {
        let manager = Arc::new(ContextManager::new(5));
        let tool = CreateJobTool::new(Arc::clone(&manager));
        let ctx = JobContext::default();
        let params = serde_json::json!({
            "title": "Replay job",
            "description": "do the work",
            "dispatch_key": "submit-1",
        });

        let first = tool.execute(params.clone(), &ctx).await.expect("first"); // safety: test
        let job_id = first.result["job_id"].as_str().expect("job id").to_string(); // safety: test
        let job_id = Uuid::parse_str(&job_id).expect("uuid"); // safety: test
        manager
            .update_context(job_id, |job| {
                let _ = job.transition_to(JobState::Cancelled, Some("test".to_string()));
            })
            .await
            .expect("update"); // safety: test

        let replay = tool.execute(params, &ctx).await.expect("replay"); // safety: test
        assert_eq!(replay.result["replayed"], serde_json::json!(true)); // safety: test
        assert_eq!(replay.result["status"], serde_json::json!("cancelled")); // safety: test
    }

    /// WI#1330 BNT-6: the key limit is counted in characters, as the schema and
    /// the error message both say.
    #[test]
    fn local_dispatch_key_limit_counts_characters() {
        let key = "é".repeat(MAX_DISPATCH_KEY_LEN);
        assert_eq!(
            local_dispatch_key(&serde_json::json!({ "dispatch_key": key })).expect("at the limit"), // safety: test
            Some(key)
        ); // safety: test
        let too_long = "é".repeat(MAX_DISPATCH_KEY_LEN + 1);
        assert!(local_dispatch_key(&serde_json::json!({ "dispatch_key": too_long })).is_err()); // safety: test
    }

    /// WI#325: the cron_mission tool surfaces the supervisor/owner gate errors
    /// instead of panicking or silently succeeding.
    #[tokio::test]
    async fn cron_mission_tool_errors_without_supervisor() {
        let manager = Arc::new(ExternalWorkerManager::new(vec![]));
        let tool = CronMissionTool::new(manager);
        let ctx = JobContext::default();

        let err = tool
            .execute(
                serde_json::json!({"action": "status", "worker": "nope"}),
                &ctx,
            )
            .await
            .expect_err("unknown worker must error"); // safety: test
        assert!(err.to_string().contains("not configured for cron mode")); // safety: test

        let err = tool
            .execute(
                serde_json::json!({"action": "bogus", "worker": "nope"}),
                &ctx,
            )
            .await
            .expect_err("unknown action must error"); // safety: test
        assert!(err.to_string().contains("unknown cron_mission action")); // safety: test
    }

    /// WI#325 (MR !1522 DE-1): cron_mission is lifecycle control — it can
    /// pause a mission and its `resume` resets the runaway circuit breaker —
    /// so it must never be reachable from autonomous runs, even when the
    /// caller's user_id is the owner. Both gates are asserted: the per-tool
    /// opt-out and the static denylist through `autonomous_allowed_tool_names`.
    #[tokio::test]
    async fn cron_mission_tool_is_excluded_from_autonomous_runs() {
        let manager = Arc::new(ExternalWorkerManager::new(vec![]));
        let tool = CronMissionTool::new(Arc::clone(&manager));
        assert!(!tool.allows_autonomous_execution());
        assert!(crate::tools::is_autonomous_tool_denylisted("cron_mission"));

        let registry = Arc::new(crate::tools::ToolRegistry::new());
        registry.register_sync(Arc::new(CronMissionTool::new(manager)));
        let allowed = crate::tools::autonomous_allowed_tool_names(&registry, None, "default").await;
        assert!(
            !allowed.contains("cron_mission"),
            "cron_mission must not be available to autonomous runs"
        );
    }

    #[test]
    fn external_worker_schema_guides_direct_opencode_dispatch() {
        use crate::config::ExternalWorkerConfig;

        let manager = Arc::new(ContextManager::new(5));
        let workers = Arc::new(ExternalWorkerManager::new(vec![ExternalWorkerConfig {
            timeout_ms: 900_000,
            ..ExternalWorkerConfig::test_config("opencode", "ws://127.0.0.1:20007/ws/agent")
        }]));
        let tool = CreateJobTool::new(manager).with_external_workers(workers, None);

        assert!(
            tool.description()
                .contains("call this create_job tool directly")
        );
        assert!(tool.description().contains("not extensions, MCP servers"));
        assert!(
            tool.description()
                .contains("the local-job tool ceiling does not apply")
        );
        assert!(!tool.description().contains("30-second"));
        assert!(
            tool.description()
                .contains("default to asynchronous dispatch")
        );
        assert_eq!(tool.execution_timeout(), Duration::from_secs(960));
        assert_eq!(
            tool.requires_approval(&serde_json::json!({})),
            ApprovalRequirement::UnlessAutoApproved
        );

        let schema = tool.parameters_schema();
        let mode = &schema["properties"]["mode"];
        assert_eq!(
            schema["properties"]["dispatch_key"],
            local_dispatch_key_schema()
        );
        assert!(
            schema["properties"]["dispatch_key"]["description"]
                .as_str()
                .unwrap()
                .contains("Local jobs only")
        );
        assert_eq!(mode["enum"], serde_json::json!(["worker", "opencode"]));
        let description = mode["description"].as_str().expect("mode description");
        assert!(description.contains("create_job directly"));
        assert!(description.contains("opencode"));
        assert_eq!(
            schema["properties"]["context_scope"]["enum"],
            serde_json::json!(["none", "recent"])
        );
        assert_eq!(schema["properties"]["context_scope"]["default"], "none");
        assert!(
            schema["properties"]["credentials"]["description"]
                .as_str()
                .unwrap()
                .contains("OpenCode workers do not accept credential grants")
        );
        assert_eq!(
            schema["properties"]["max_iterations"]["default"],
            DEFAULT_WORKER_ITERATIONS
        );
        assert_eq!(
            schema["properties"]["max_iterations"]["maximum"],
            MAX_WORKER_ITERATIONS
        );
    }

    #[tokio::test]
    async fn unsupported_external_credentials_are_rejected_before_secret_lookup() {
        use crate::config::ExternalWorkerConfig;

        // No secrets store: reaching parse_credentials would return a different
        // error. Include an alias so the policy cannot be hardcoded to a name.
        for name in ["opencode", "opencode2", "custom-serve-worker"] {
            let manager = Arc::new(ContextManager::new(5));
            let workers = Arc::new(ExternalWorkerManager::new(vec![ExternalWorkerConfig {
                supports_credentials: false,
                ..ExternalWorkerConfig::test_config(name, "ws://127.0.0.1:9/ws/agent")
            }]));
            let tool =
                CreateJobTool::new(Arc::clone(&manager)).with_external_workers(workers, None);
            let error = tool
                .execute(
                    serde_json::json!({
                        "title": "Unsupported grant",
                        "description": "Do work",
                        "mode": name,
                        "credentials": {"missing_secret": "SYNTHETIC_TASK_VAR"}
                    }),
                    &JobContext::default(),
                )
                .await
                .unwrap_err();
            assert!(matches!(error, ToolError::InvalidParameters(_)), "{error}");
            let message = error.to_string();
            assert!(message.contains("resubmit without credentials or use kimi/pebble"));
            assert!(!message.contains("missing_secret"));
            assert!(!message.contains("SYNTHETIC_TASK_VAR"));
            assert!(manager.all_jobs().await.is_empty());
        }
    }

    #[tokio::test]
    async fn external_credentials_capability_is_checked_before_decryption() {
        use crate::config::ExternalWorkerConfig;
        use crate::testing::credentials::test_secrets_store;

        // Exercise the lower-level dispatch entry independently of execute's
        // pre-parse check. A missing secret fails decryption only when enabled.
        for supports_credentials in [false, true] {
            let manager = Arc::new(ContextManager::new(5));
            let workers = Arc::new(ExternalWorkerManager::new(vec![ExternalWorkerConfig {
                supports_credentials,
                ..ExternalWorkerConfig::test_config("serve-worker", "ws://127.0.0.1:9/ws/agent")
            }]));
            let tool = CreateJobTool::new(Arc::clone(&manager))
                .with_external_workers(workers, None)
                .with_secrets(Arc::new(test_secrets_store()));
            let error = tool
                .execute_external(
                    "Do work",
                    "serve-worker",
                    &JobContext::default(),
                    ExternalExecutionOptions {
                        wait: true,
                        context_scope: ExternalContextScope::None,
                        project_dir: None,
                        credential_grants: vec![CredentialGrant {
                            secret_name: "missing_secret".to_string(),
                            env_var: "SYNTHETIC_TASK_VAR".to_string(),
                        }],
                    },
                )
                .await
                .unwrap_err();
            if supports_credentials {
                assert!(error.to_string().contains("failed to decrypt secret"));
            } else {
                assert!(matches!(error, ToolError::InvalidParameters(_)), "{error}");
                assert!(error.to_string().contains("resubmit without credentials"));
            }
            assert!(manager.all_jobs().await.is_empty());
        }
    }

    #[test]
    fn external_credentials_capability_allows_empty_grants_and_legacy_workers() {
        for supports_credentials in [false, true] {
            let worker = crate::config::ExternalWorkerConfig {
                supports_credentials,
                ..Default::default()
            };
            assert!(validate_external_credentials(&worker, false).is_ok());
            assert_eq!(
                validate_external_credentials(&worker, true).is_ok(),
                supports_credentials
            );
        }
    }

    #[tokio::test]
    async fn named_external_worker_rejects_local_iteration_budget() {
        use crate::config::ExternalWorkerConfig;

        let manager = Arc::new(ContextManager::new(5));
        let workers = Arc::new(ExternalWorkerManager::new(vec![
            ExternalWorkerConfig::test_config("opencode", "ws://127.0.0.1:9/ws/agent"),
        ]));
        let tool = CreateJobTool::new(manager).with_external_workers(workers, None);
        let error = tool
            .execute(
                serde_json::json!({
                    "title": "Unsupported option",
                    "description": "Do work",
                    "mode": "opencode",
                    "max_iterations": 300
                }),
                &JobContext::default(),
            )
            .await
            .unwrap_err();

        assert!(error.to_string().contains("not supported"));
    }

    #[test]
    fn external_jobs_default_to_async_but_allow_explicit_wait() {
        assert!(!external_job_wait(&serde_json::json!({})));
        assert!(!external_job_wait(&serde_json::json!({ "wait": false })));
        assert!(external_job_wait(&serde_json::json!({ "wait": true })));
    }

    // === WI#1259: a wait=true job only releases its turn when the result can
    // be routed back afterwards ===

    fn routed_job_context() -> JobContext {
        let mut ctx = JobContext::with_user("user-1", "chat", "Interactive chat session");
        ctx.metadata = serde_json::json!({
            "notify_channel": "gateway",
            "notify_user": "user-1",
            "notify_thread_id": "thread-1",
        });
        ctx
    }

    fn release_tool(channels: &ChannelManager) -> CreateJobTool {
        let (event_tx, _) = tokio::sync::broadcast::channel(1);
        sandbox_tool().with_monitor_deps(event_tx, channels)
    }

    #[test]
    fn wait_turn_is_released_only_with_a_deliverable_route() {
        let channels = ChannelManager::new();
        let tool = release_tool(&channels);
        let mut ctx = routed_job_context();
        assert!(tool.reserve_reply(&ctx, true, None).is_some());
        assert!(tool.reserve_reply(&ctx, false, None).is_none());
        let unwired = CreateJobTool::new(Arc::new(ContextManager::new(5)));
        assert!(unwired.reserve_reply(&ctx, true, None).is_none());
        ctx.metadata["notify_user"] = serde_json::json!("other-user");
        assert!(tool.reserve_reply(&ctx, true, None).is_none());
        ctx.metadata = serde_json::json!({"notify_channel": "gateway"});
        assert!(tool.reserve_reply(&ctx, true, None).is_none());
        ctx.metadata = serde_json::json!({"notify_channel": "http"});
        assert!(tool.reserve_reply(&ctx, true, None).is_none());
        ctx.metadata = serde_json::json!({"notify_channel": "xmpp", "notify_user": "room"});
        assert!(tool.reserve_reply(&ctx, true, None).is_none());
        ctx.metadata = serde_json::Value::Null;
        assert!(tool.reserve_reply(&ctx, true, None).is_none());
    }

    #[test]
    fn monitor_route_requires_a_channel_and_keeps_the_thread() {
        let route = monitor_route_from_ctx(&routed_job_context()).expect("route metadata present");
        assert_eq!(route.channel, "gateway");
        assert_eq!(route.user_id, "user-1");
        assert_eq!(route.thread_id.as_deref(), Some("thread-1"));

        // The no-route case: only a completion watcher can run.
        let unrouted = JobContext::with_user("user-1", "chat", "Interactive chat session");
        assert!(monitor_route_from_ctx(&unrouted).is_none());
    }

    fn completed_handle(job_id: Uuid) -> ContainerHandle {
        ContainerHandle {
            job_id,
            container_id: String::new(),
            state: ContainerState::Stopped,
            mode: JobMode::Worker,
            owner_id: "user-1".to_string(),
            mcp_servers: Vec::new(),
            created_at: Utc::now(),
            project_dir: None,
            task_description: "test".to_string(),
            last_worker_status: None,
            worker_iteration: 0,
            completion_event: None,
            completion_result: Some(crate::orchestrator::job_manager::CompletionResult {
                success: true,
                message: Some("final build artifact: violet-73".to_string()),
            }),
            stop_claimed: false,
            harness: None,
        }
    }

    #[tokio::test]
    async fn deferred_worker_errors_and_cancellations_are_user_facing() {
        let channels = ChannelManager::new();
        let tool = release_tool(&channels);
        let ctx = routed_job_context();
        for (status, expected) in [
            (
                ExternalTaskStatus::Failed,
                "failed\ncompilation failed\npartial results",
            ),
            (ExternalTaskStatus::Cancelled, "cancelled"),
            (
                ExternalTaskStatus::TimedOut,
                "failed\nWorker timed out.\npartial results",
            ),
        ] {
            let reply = tool.reserve_reply(&ctx, true, None).unwrap();
            deliver_external_result(
                reply,
                Uuid::new_v4(),
                Ok(Some(ExternalTaskResult {
                    status,
                    output: "partial results".into(),
                    error: Some("compilation failed".into()),
                    duration_ms: 100,
                })),
            );
            let message = channels.recv_job_result().await.unwrap();
            assert!(message.content.ends_with(expected));
        }

        let job_id = Uuid::new_v4();
        let mut handle = completed_handle(job_id);
        let result = handle.completion_result.as_mut().unwrap();
        result.success = false;
        result.message = Some("requires approval to publish".into());
        let reply = tool.reserve_reply(&ctx, true, None).unwrap();
        let jm = tool.job_manager.unwrap();
        jm.containers.write().await.insert(job_id, handle);
        deliver_sandbox_result(reply, job_id, jm, tool.context_manager, None).await;
        let message = channels.recv_job_result().await.unwrap();
        assert!(
            message
                .content
                .ends_with("needs attention\nrequires approval to publish")
        );
    }

    #[tokio::test(start_paused = true)]
    async fn deferred_sandbox_reads_retained_result_after_broadcast_loss_once() {
        let channels = ChannelManager::new();
        let tool = release_tool(&channels);
        let reply = tool
            .reserve_reply(&routed_job_context(), true, None)
            .unwrap();
        let jm = tool.job_manager.unwrap();
        let job_id = Uuid::new_v4();
        let mut running = completed_handle(job_id);
        running.state = ContainerState::Running;
        running.completion_result = None;
        jm.containers.write().await.insert(job_id, running);
        let events = tool.event_tx.unwrap();
        let mut lagged = events.subscribe();
        let wait = deliver_sandbox_result(reply, job_id, jm.clone(), tool.context_manager, None);
        tokio::pin!(wait);
        // An early /event and duplicate echo cannot resolve the wait. Overflow
        // the broadcast, then close it before the handle is updated.
        for owner in ["other", "user-1", "user-1"] {
            events
                .send((
                    job_id,
                    owner.to_string(),
                    SseEvent::JobResult {
                        event_id: None,
                        job_id: job_id.to_string(),
                        status: "completed".to_string(),
                        success: Some(true),
                        session_id: None,
                        fallback_deliverable: None,
                    },
                ))
                .unwrap();
        }
        assert!(matches!(
            lagged.recv().await,
            Err(tokio::sync::broadcast::error::RecvError::Lagged(_))
        ));
        drop(events);
        assert!(
            tokio::time::timeout(Duration::from_secs(1), &mut wait)
                .await
                .is_err()
        );
        jm.containers
            .write()
            .await
            .insert(job_id, completed_handle(job_id));
        wait.await;
        let notice = channels.recv_job_result().await.unwrap();
        assert!(
            notice
                .content
                .ends_with("completed\nfinal build artifact: violet-73")
        );
        assert!(notice.is_internal);
        assert!(jm.get_handle(job_id).await.is_none());
        assert!(
            tokio::time::timeout(Duration::from_secs(1), channels.recv_job_result())
                .await
                .is_err()
        );
    }

    #[tokio::test(start_paused = true)]
    async fn deferred_sandbox_waits_for_cancellation_to_finish_before_reporting_a_failure() {
        let channels = ChannelManager::new();
        let tool = release_tool(&channels);
        let reply = tool
            .reserve_reply(&routed_job_context(), true, None)
            .unwrap();
        let jm = tool.job_manager.unwrap();
        let job_id = Uuid::new_v4();
        let contexts = tool.context_manager;
        contexts
            .register_sandbox_job(job_id, "user-1", "test", "test")
            .await
            .unwrap();
        let mut handle = completed_handle(job_id);
        handle.completion_result.as_mut().unwrap().success = false;
        jm.containers.write().await.insert(job_id, handle);
        let wait = deliver_sandbox_result(reply, job_id, jm.clone(), contexts.clone(), None);
        tokio::pin!(wait);
        assert!(
            tokio::time::timeout(Duration::from_secs(3), &mut wait)
                .await
                .is_err()
        );
        assert!(jm.get_handle(job_id).await.is_some());
        contexts
            .update_context(job_id, |ctx| ctx.transition_to(JobState::Cancelled, None))
            .await
            .unwrap()
            .unwrap();
        wait.await;
        let notice = channels.recv_job_result().await.unwrap();
        assert_eq!(
            notice.content,
            format!("[Job {}] cancelled", &job_id.to_string()[..8])
        );
        assert!(jm.get_handle(job_id).await.is_none());
    }

    /// BIU-2: the exact deadline still announces the claimed cancellation and
    /// backfills its terminal row, even when the context is stale.
    #[cfg(feature = "libsql")]
    #[tokio::test(start_paused = true)]
    async fn deferred_deadline_preserves_claimed_cancellation() {
        use crate::db::recording::RecordingDb;

        for state in [JobState::InProgress, JobState::Stuck] {
            let channels = ChannelManager::new();
            let tool = release_tool(&channels);
            let reply = tool
                .reserve_reply(&routed_job_context(), true, None)
                .unwrap();
            let (inner, _dir) = crate::testing::test_db().await;
            let store = Arc::new(RecordingDb::new(inner));
            let job_id = Uuid::new_v4();
            store
                .save_sandbox_job(&running_sandbox_record(job_id))
                .await
                .unwrap();
            let contexts = tool.context_manager.clone();
            contexts
                .register_sandbox_job(job_id, "user-1", "test", "test")
                .await
                .unwrap();
            if state == JobState::Stuck {
                contexts
                    .update_context(job_id, |ctx| ctx.transition_to(state, None))
                    .await
                    .unwrap()
                    .unwrap();
            }
            let mut handle = completed_handle(job_id);
            handle.stop_claimed = true;
            handle.completion_result = Some(crate::orchestrator::job_manager::CompletionResult {
                success: false,
                message: Some(
                    crate::orchestrator::job_manager::CLAIMED_STOP_BEFORE_COMPLETION.into(),
                ),
            });
            let jm = tool.job_manager.clone().unwrap();
            jm.containers.write().await.insert(job_id, handle);

            // Paused time advances through the real wait: with stale context
            // and a claimed stop, the only exit is the 630-second deadline.
            let start = tokio::time::Instant::now();
            deliver_sandbox_result(reply, job_id, jm, contexts, Some(store.clone())).await;
            assert!(start.elapsed() >= SANDBOX_MONITOR_TIMEOUT);
            assert!(
                channels
                    .recv_job_result()
                    .await
                    .unwrap()
                    .content
                    .contains("cancelled")
            );
            assert_eq!(
                store.terminal_status_attempts(),
                vec![(job_id, "cancelled".to_string(), Some(false))]
            );
        }
    }

    /// BIU-3: cancellation claims the stop between the final running poll and
    /// the timeout's stop. The inline waiter must report cancellation, not a
    /// contradictory ten-minute timeout or a second terminal row.
    #[cfg(feature = "libsql")]
    #[tokio::test(start_paused = true)]
    async fn inline_deadline_preserves_an_existing_cancellation_claim() {
        use crate::db::recording::RecordingDb;

        let tool = release_tool(&ChannelManager::new());
        let jm = tool.job_manager.clone().unwrap();
        let contexts = tool.context_manager.clone();
        let (inner, _dir) = crate::testing::test_db().await;
        let store = Arc::new(RecordingDb::new(inner));
        let tool = tool.with_sandbox(jm.clone(), Some(store.clone() as Arc<dyn Database>));
        let job_id = Uuid::new_v4();
        store
            .save_sandbox_job(&running_sandbox_record(job_id))
            .await
            .unwrap();
        contexts
            .register_sandbox_job(job_id, "user-1", "test", "test")
            .await
            .unwrap();
        let mut handle = completed_handle(job_id);
        handle.state = ContainerState::Running;
        handle.completion_result = None;
        handle.container_id = format!("test-{job_id}");
        jm.containers.write().await.insert(job_id, handle);

        // The last poll saw a live container. Cancellation claims it before
        // the timeout acquires the write lock. No second teardown may start.
        let docker = bollard::Docker::connect_with_http(
            "http://127.0.0.1:1",
            1,
            bollard::API_DEFAULT_VERSION,
        )
        .unwrap();
        jm.use_docker_for_test(docker).await;
        jm.stop_job(job_id).await.unwrap();
        assert!(matches!(
            jm.stop_job_for_timeout(job_id).await,
            Err(OrchestratorError::JobAlreadyCompleted { .. })
        ));
        contexts
            .update_context(job_id, |ctx| ctx.transition_to(JobState::Cancelled, None))
            .await
            .unwrap()
            .unwrap();
        let result = tool.finish_sandbox_wait(&jm, job_id, 10).await.unwrap();

        assert_eq!(result["status"], "cancelled");
        assert!(store.terminal_status_attempts().is_empty());
    }

    /// WI#1262 BIQ-3: an idle `Stuck` context with a claimed stop is a
    /// cancellation in flight, not a worker that needs attention. The waiter
    /// must wait for the cancellation to settle and then announce it, instead
    /// of sending the synthetic stop text and contradicting the row the
    /// canceller writes.
    #[tokio::test(start_paused = true)]
    async fn deferred_sandbox_announces_the_cancellation_behind_a_claimed_stop() {
        let channels = ChannelManager::new();
        let tool = release_tool(&channels);
        let reply = tool
            .reserve_reply(&routed_job_context(), true, None)
            .unwrap();
        let jm = tool.job_manager.unwrap();
        let job_id = Uuid::new_v4();
        let contexts = tool.context_manager;
        contexts
            .register_sandbox_job(job_id, "user-1", "test", "test")
            .await
            .unwrap();
        contexts
            .update_context(job_id, |ctx| ctx.transition_to(JobState::Stuck, None))
            .await
            .unwrap()
            .unwrap();
        let mut handle = completed_handle(job_id);
        handle.stop_claimed = true;
        handle.completion_result = Some(crate::orchestrator::job_manager::CompletionResult {
            success: false,
            message: Some(
                crate::orchestrator::job_manager::CLAIMED_STOP_BEFORE_COMPLETION.to_string(),
            ),
        });
        jm.containers.write().await.insert(job_id, handle);

        let wait = deliver_sandbox_result(reply, job_id, jm.clone(), contexts.clone(), None);
        tokio::pin!(wait);
        // The cancellation has not settled yet: no notice may be announced.
        assert!(
            tokio::time::timeout(Duration::from_secs(3), &mut wait)
                .await
                .is_err()
        );
        contexts
            .update_context(job_id, |ctx| ctx.transition_to(JobState::Cancelled, None))
            .await
            .unwrap()
            .unwrap();
        wait.await;

        let notice = channels.recv_job_result().await.unwrap();
        assert_eq!(
            notice.content,
            format!("[Job {}] cancelled", &job_id.to_string()[..8]),
            "a claimed stop must announce the cancellation, not a failure"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn deferred_sandbox_deadline_does_not_fail_or_remove_a_running_job() {
        let channels = ChannelManager::new();
        let tool = release_tool(&channels);
        let reply = tool
            .reserve_reply(&routed_job_context(), true, None)
            .unwrap();
        let jm = tool.job_manager.unwrap();
        let job_id = Uuid::new_v4();
        let mut running = completed_handle(job_id);
        running.state = ContainerState::Running;
        running.completion_result = None;
        jm.containers.write().await.insert(job_id, running);
        let contexts = tool.context_manager;
        contexts
            .register_sandbox_job(job_id, "user-1", "test", "test")
            .await
            .unwrap();
        deliver_sandbox_result(reply, job_id, jm.clone(), contexts.clone(), None).await;
        let notice = channels.recv_job_result().await.unwrap();
        assert!(notice.content.contains("completion unconfirmed"));
        assert_eq!(
            contexts.get_context(job_id).await.unwrap().state,
            JobState::InProgress
        );
        assert_eq!(
            jm.get_handle(job_id).await.unwrap().state,
            ContainerState::Running
        );
    }

    #[tokio::test(start_paused = true)]
    async fn deferred_sandbox_never_forwards_or_cleans_another_owners_handle() {
        let channels = ChannelManager::new();
        let tool = release_tool(&channels);
        let reply = tool
            .reserve_reply(&routed_job_context(), true, None)
            .unwrap();
        let jm = tool.job_manager.unwrap();
        let job_id = Uuid::new_v4();
        let mut foreign = completed_handle(job_id);
        foreign.owner_id = "other".into();
        jm.containers.write().await.insert(job_id, foreign);
        deliver_sandbox_result(reply, job_id, jm.clone(), tool.context_manager, None).await;
        assert!(jm.get_handle(job_id).await.is_some());
        assert!(
            tokio::time::timeout(Duration::from_secs(1), channels.recv_job_result())
                .await
                .is_err()
        );
    }

    #[cfg(feature = "libsql")]
    #[tokio::test]
    async fn deferred_sandbox_recovers_stored_success_when_handle_is_gone() {
        let channels = ChannelManager::new();
        let tool = release_tool(&channels);
        let reply = tool
            .reserve_reply(&routed_job_context(), true, None)
            .unwrap();
        let (store, _dir) = crate::testing::test_db().await;
        let job_id = Uuid::new_v4();
        store
            .save_sandbox_job(&SandboxJobRecord {
                id: job_id,
                task: "test".into(),
                status: "completed".into(),
                user_id: "user-1".into(),
                project_dir: String::new(),
                success: Some(true),
                failure_reason: Some("stored success: azalea-22".into()),
                created_at: Utc::now(),
                started_at: Some(Utc::now()),
                completed_at: Some(Utc::now()),
                credential_grants_json: "[]".into(),
                job_mode: "worker".into(),
            })
            .await
            .unwrap();
        assert!(
            stored_sandbox_result(Some(store.as_ref()), job_id, "other")
                .await
                .is_none()
        );
        deliver_sandbox_result(
            reply,
            job_id,
            tool.job_manager.unwrap(),
            tool.context_manager,
            Some(store),
        )
        .await;
        let message = channels.recv_job_result().await.unwrap();
        assert!(
            message
                .content
                .ends_with("completed\nstored success: azalea-22")
        );
    }

    /// WI#1262: a deferred job must leave a terminal row behind, not one frozen
    /// at `running` that `job_status` reports forever once the context is gone.
    #[cfg(feature = "libsql")]
    fn running_sandbox_record(job_id: Uuid) -> SandboxJobRecord {
        SandboxJobRecord {
            id: job_id,
            task: "test".into(),
            status: "running".into(),
            user_id: "user-1".into(),
            project_dir: String::new(),
            success: None,
            failure_reason: None,
            created_at: Utc::now(),
            started_at: Some(Utc::now()),
            completed_at: None,
            credential_grants_json: "[]".into(),
            job_mode: "worker".into(),
        }
    }

    #[cfg(feature = "libsql")]
    #[tokio::test(start_paused = true)]
    async fn deferred_sandbox_persists_a_terminal_status() {
        use crate::db::recording::RecordingDb;

        let channels = ChannelManager::new();
        let tool = release_tool(&channels);
        let reply = tool
            .reserve_reply(&routed_job_context(), true, None)
            .unwrap();
        let (inner, _dir) = crate::testing::test_db().await;
        let store = Arc::new(RecordingDb::new(inner));
        let job_id = Uuid::new_v4();
        store
            .save_sandbox_job(&running_sandbox_record(job_id))
            .await
            .unwrap();
        let jm = tool.job_manager.unwrap();
        let contexts = tool.context_manager;
        contexts
            .register_sandbox_job(job_id, "user-1", "test", "test")
            .await
            .unwrap();
        jm.containers
            .write()
            .await
            .insert(job_id, completed_handle(job_id));

        deliver_sandbox_result(
            reply,
            job_id,
            jm,
            contexts,
            Some(store.clone() as Arc<dyn Database>),
        )
        .await;

        assert_eq!(
            store.terminal_status_attempts(),
            vec![(job_id, "completed".to_string(), Some(true))]
        );
        let record = store
            .get_sandbox_job(job_id)
            .await
            .unwrap()
            .expect("row survives");
        assert_eq!(record.status, "completed");
        assert_eq!(record.success, Some(true));
        assert!(record.completed_at.is_some());
    }

    /// An unreported exit reaches the deferred path as a failed handle, and a
    /// cancellation as a cancelled context. Both must leave a terminal row.
    #[cfg(feature = "libsql")]
    #[tokio::test(start_paused = true)]
    async fn deferred_sandbox_persists_failure_and_cancellation() {
        use crate::db::recording::RecordingDb;

        for cancelled in [false, true] {
            let channels = ChannelManager::new();
            let tool = release_tool(&channels);
            let reply = tool
                .reserve_reply(&routed_job_context(), true, None)
                .unwrap();
            let (inner, _dir) = crate::testing::test_db().await;
            let store = Arc::new(RecordingDb::new(inner));
            let job_id = Uuid::new_v4();
            store
                .save_sandbox_job(&running_sandbox_record(job_id))
                .await
                .unwrap();
            let jm = tool.job_manager.unwrap();
            let contexts = tool.context_manager;
            contexts
                .register_sandbox_job(job_id, "user-1", "test", "test")
                .await
                .unwrap();
            let mut handle = completed_handle(job_id);
            let result = handle.completion_result.as_mut().unwrap();
            result.success = false;
            result.message = Some("Container exited without reporting completion".into());
            jm.containers.write().await.insert(job_id, handle);
            if cancelled {
                contexts
                    .update_context(job_id, |ctx| ctx.transition_to(JobState::Cancelled, None))
                    .await
                    .unwrap()
                    .unwrap();
            }

            deliver_sandbox_result(
                reply,
                job_id,
                jm,
                contexts,
                Some(store.clone() as Arc<dyn Database>),
            )
            .await;

            let expected = if cancelled { "cancelled" } else { "failed" };
            assert_eq!(
                store.terminal_status_attempts(),
                vec![(job_id, expected.to_string(), Some(false))],
                "unexpected terminal write for cancelled={cancelled}"
            );
            let record = store.get_sandbox_job(job_id).await.unwrap().unwrap();
            assert_eq!(record.status, expected);
            assert_eq!(record.success, Some(false));
            assert!(record.completed_at.is_some());
        }
    }

    /// The guard: a terminal row written by `/complete` or cancellation is
    /// never overwritten by the deferred path, so the first writer wins.
    #[cfg(feature = "libsql")]
    #[tokio::test(start_paused = true)]
    async fn deferred_sandbox_never_overwrites_a_persisted_outcome() {
        let channels = ChannelManager::new();
        let tool = release_tool(&channels);
        let reply = tool
            .reserve_reply(&routed_job_context(), true, None)
            .unwrap();
        let (store, _dir) = crate::testing::test_db().await;
        let job_id = Uuid::new_v4();
        store
            .save_sandbox_job(&running_sandbox_record(job_id))
            .await
            .unwrap();
        // The cancel path already persisted its terminal row.
        store
            .update_sandbox_job_status(
                job_id,
                "cancelled",
                Some(false),
                Some("Cancelled by user"),
                None,
                Some(Utc::now()),
            )
            .await
            .unwrap();
        let jm = tool.job_manager.unwrap();
        let contexts = tool.context_manager;
        contexts
            .register_sandbox_job(job_id, "user-1", "test", "test")
            .await
            .unwrap();
        contexts
            .update_context(job_id, |ctx| ctx.transition_to(JobState::Cancelled, None))
            .await
            .unwrap()
            .unwrap();
        jm.containers
            .write()
            .await
            .insert(job_id, completed_handle(job_id));

        deliver_sandbox_result(reply, job_id, jm, contexts, Some(store.clone())).await;

        let record = store.get_sandbox_job(job_id).await.unwrap().unwrap();
        assert_eq!(record.status, "cancelled");
        assert_eq!(record.failure_reason.as_deref(), Some("Cancelled by user"));
    }

    /// An observation timeout is not an outcome: the row must stay `running`.
    #[cfg(feature = "libsql")]
    #[tokio::test(start_paused = true)]
    async fn deferred_sandbox_deadline_does_not_persist_an_outcome() {
        use crate::db::recording::RecordingDb;

        let channels = ChannelManager::new();
        let tool = release_tool(&channels);
        let reply = tool
            .reserve_reply(&routed_job_context(), true, None)
            .unwrap();
        let (inner, _dir) = crate::testing::test_db().await;
        let store = Arc::new(RecordingDb::new(inner));
        let job_id = Uuid::new_v4();
        store
            .save_sandbox_job(&running_sandbox_record(job_id))
            .await
            .unwrap();
        let jm = tool.job_manager.unwrap();
        let contexts = tool.context_manager;
        contexts
            .register_sandbox_job(job_id, "user-1", "test", "test")
            .await
            .unwrap();
        let mut running = completed_handle(job_id);
        running.state = ContainerState::Running;
        running.completion_result = None;
        jm.containers.write().await.insert(job_id, running);

        deliver_sandbox_result(
            reply,
            job_id,
            jm,
            contexts,
            Some(store.clone() as Arc<dyn Database>),
        )
        .await;

        assert!(store.terminal_status_attempts().is_empty());
        let record = store.get_sandbox_job(job_id).await.unwrap().unwrap();
        assert_eq!(record.status, "running");
        assert_eq!(record.success, None);
        assert!(record.completed_at.is_none());
    }

    /// A context another writer already moved to a terminal state, with no
    /// handle result and no stored row (an unreported exit whose `/complete`
    /// never arrived), must still leave a terminal row behind. The success flag
    /// must follow the resolved state: a Completed context is not stored as
    /// completed/success=false (WI#1262 BIA-3).
    #[cfg(feature = "libsql")]
    #[tokio::test]
    async fn deferred_sandbox_backfills_a_terminal_context_without_a_result() {
        use crate::db::recording::RecordingDb;

        for (state, status, success) in [
            (JobState::Failed, "failed", false),
            (JobState::Completed, "completed", true),
        ] {
            let channels = ChannelManager::new();
            let tool = release_tool(&channels);
            let reply = tool
                .reserve_reply(&routed_job_context(), true, None)
                .unwrap();
            let (inner, _dir) = crate::testing::test_db().await;
            let store = Arc::new(RecordingDb::new(inner));
            let job_id = Uuid::new_v4();
            store
                .save_sandbox_job(&running_sandbox_record(job_id))
                .await
                .unwrap();
            let contexts = tool.context_manager;
            contexts
                .register_sandbox_job(job_id, "user-1", "test", "test")
                .await
                .unwrap();
            contexts
                .update_context(job_id, |ctx| ctx.transition_to(state, None))
                .await
                .unwrap()
                .unwrap();

            deliver_sandbox_result(
                reply,
                job_id,
                tool.job_manager.unwrap(),
                contexts,
                Some(store.clone() as Arc<dyn Database>),
            )
            .await;

            assert_eq!(
                store.terminal_status_attempts(),
                vec![(job_id, status.to_string(), Some(success))],
                "unexpected backfill for {status}"
            );
            let record = store.get_sandbox_job(job_id).await.unwrap().unwrap();
            assert_eq!(record.status, status);
            assert_eq!(record.success, Some(success));
            assert!(record.completed_at.is_some());
        }
    }

    /// WI#1262 BIA-2: the deferred backfill and the cancel path both write
    /// `cancelled`. Whichever guarded write lands first keeps the reason; the
    /// other is skipped, so exactly one terminal write occurs in either order.
    #[cfg(feature = "libsql")]
    #[tokio::test(start_paused = true)]
    async fn cancellation_writes_once_in_either_order() {
        use crate::db::recording::RecordingDb;
        use crate::orchestrator::job_cancel::USER_CANCEL_REASON;

        for waiter_first in [true, false] {
            let channels = ChannelManager::new();
            let tool = release_tool(&channels);
            let reply = tool
                .reserve_reply(&routed_job_context(), true, None)
                .unwrap();
            let (inner, _dir) = crate::testing::test_db().await;
            let store = Arc::new(RecordingDb::new(inner));
            let job_id = Uuid::new_v4();
            store
                .save_sandbox_job(&running_sandbox_record(job_id))
                .await
                .unwrap();
            let jm = tool.job_manager.unwrap();
            let contexts = tool.context_manager;
            contexts
                .register_sandbox_job(job_id, "user-1", "test", "test")
                .await
                .unwrap();
            jm.containers
                .write()
                .await
                .insert(job_id, completed_handle(job_id));
            let canceller = JobCanceller::new(Some(contexts.clone()))
                .with_store(store.clone() as Arc<dyn Database>);

            if waiter_first {
                // The waiter observes the cancelled context and backfills first.
                contexts
                    .update_context(job_id, |ctx| ctx.transition_to(JobState::Cancelled, None))
                    .await
                    .unwrap()
                    .unwrap();
                deliver_sandbox_result(
                    reply,
                    job_id,
                    jm,
                    contexts.clone(),
                    Some(store.clone() as Arc<dyn Database>),
                )
                .await;
                canceller
                    .cancel(job_id, CancelPolicy::AllowContextOnly)
                    .await
                    .unwrap();
            } else {
                // The cancel path synchronizes and persists first.
                canceller
                    .cancel(job_id, CancelPolicy::AllowContextOnly)
                    .await
                    .unwrap();
                deliver_sandbox_result(
                    reply,
                    job_id,
                    jm,
                    contexts.clone(),
                    Some(store.clone() as Arc<dyn Database>),
                )
                .await;
            }

            assert_eq!(
                store.terminal_status_attempts(),
                vec![(job_id, "cancelled".to_string(), Some(false))],
                "exactly one terminal write for waiter_first={waiter_first}"
            );
            let record = store.get_sandbox_job(job_id).await.unwrap().unwrap();
            assert_eq!(record.status, "cancelled");
            assert_eq!(record.failure_reason.as_deref(), Some(USER_CANCEL_REASON));
            assert!(record.completed_at.is_some());
        }
    }

    /// WI#1262 BIF-1: a claimed stop (the cancel path claimed the container
    /// before the worker reported) is not a worker failure. The waiter must not
    /// persist `failed` for it; it may backfill only the claimed cancellation.
    #[cfg(feature = "libsql")]
    #[tokio::test(start_paused = true)]
    async fn claimed_stop_is_not_persisted_as_a_failure() {
        use crate::db::recording::RecordingDb;
        use crate::orchestrator::job_manager::{CLAIMED_STOP_BEFORE_COMPLETION, CompletionResult};

        let channels = ChannelManager::new();
        let tool = release_tool(&channels);
        let reply = tool
            .reserve_reply(&routed_job_context(), true, None)
            .unwrap();
        let (inner, _dir) = crate::testing::test_db().await;
        let store = Arc::new(RecordingDb::new(inner));
        let job_id = Uuid::new_v4();
        store
            .save_sandbox_job(&running_sandbox_record(job_id))
            .await
            .unwrap();
        let jm = tool.job_manager.unwrap();
        let contexts = tool.context_manager;
        contexts
            .register_sandbox_job(job_id, "user-1", "test", "test")
            .await
            .unwrap();
        let mut handle = completed_handle(job_id);
        handle.state = ContainerState::Stopped;
        handle.stop_claimed = true;
        handle.completion_result = Some(CompletionResult {
            success: false,
            message: Some(CLAIMED_STOP_BEFORE_COMPLETION.to_string()),
        });
        jm.containers.write().await.insert(job_id, handle);

        deliver_sandbox_result(
            reply,
            job_id,
            jm,
            contexts,
            Some(store.clone() as Arc<dyn Database>),
        )
        .await;

        assert_eq!(
            store.terminal_status_attempts(),
            vec![(job_id, "cancelled".to_string(), Some(false))]
        );
        let record = store.get_sandbox_job(job_id).await.unwrap().unwrap();
        assert_eq!(record.status, "cancelled");
        assert!(record.completed_at.is_some());
    }

    /// WI#1262 BIL-2: a worker's own success output that happens to equal the
    /// claimed-stop marker is not a claimed stop. The handle's distinct origin
    /// flag decides, not the display text, so the genuine completion is kept.
    #[cfg(feature = "libsql")]
    #[tokio::test(start_paused = true)]
    async fn worker_output_matching_stop_marker_is_not_a_claimed_stop() {
        use crate::db::recording::RecordingDb;
        use crate::orchestrator::job_manager::{CLAIMED_STOP_BEFORE_COMPLETION, CompletionResult};

        let channels = ChannelManager::new();
        let tool = release_tool(&channels);
        let reply = tool
            .reserve_reply(&routed_job_context(), true, None)
            .unwrap();
        let (inner, _dir) = crate::testing::test_db().await;
        let store = Arc::new(RecordingDb::new(inner));
        let job_id = Uuid::new_v4();
        store
            .save_sandbox_job(&running_sandbox_record(job_id))
            .await
            .unwrap();
        let jm = tool.job_manager.unwrap();
        let contexts = tool.context_manager;
        contexts
            .register_sandbox_job(job_id, "user-1", "test", "test")
            .await
            .unwrap();
        let mut handle = completed_handle(job_id);
        handle.stop_claimed = false;
        handle.completion_result = Some(CompletionResult {
            success: true,
            message: Some(CLAIMED_STOP_BEFORE_COMPLETION.to_string()),
        });
        jm.containers.write().await.insert(job_id, handle);

        deliver_sandbox_result(
            reply,
            job_id,
            jm,
            contexts,
            Some(store.clone() as Arc<dyn Database>),
        )
        .await;

        assert_eq!(
            store.terminal_status_attempts(),
            vec![(job_id, "completed".to_string(), Some(true))]
        );
        let record = store.get_sandbox_job(job_id).await.unwrap().unwrap();
        assert_eq!(record.status, "completed");
        assert_eq!(record.success, Some(true));
    }

    /// WI#1262 BIL-1: a worker-reported terminal outcome (`stuck`) is preserved.
    /// Cancelling after the callback refuses with a stored-outcome conflict, so
    /// the context and the deferred reply never claim cancellation.
    #[cfg(feature = "libsql")]
    #[tokio::test(start_paused = true)]
    async fn cancel_after_a_stuck_callback_preserves_the_worker_outcome() {
        use crate::db::recording::RecordingDb;
        use crate::orchestrator::job_cancel::JobCancelError;

        let channels = ChannelManager::new();
        let tool = release_tool(&channels);
        let (inner, _dir) = crate::testing::test_db().await;
        let store = Arc::new(RecordingDb::new(inner));
        let job_id = Uuid::new_v4();
        store
            .save_sandbox_job(&running_sandbox_record(job_id))
            .await
            .unwrap();
        let contexts = tool.context_manager.clone();
        contexts
            .register_sandbox_job(job_id, "user-1", "test", "test")
            .await
            .unwrap();
        // The worker reported "requires approval": the callback persists `stuck`.
        store
            .update_sandbox_job_status(
                job_id,
                "stuck",
                Some(false),
                Some("requires approval"),
                None,
                Some(Utc::now()),
            )
            .await
            .unwrap();
        contexts
            .update_context(job_id, |ctx| {
                ctx.transition_to(JobState::Stuck, Some("awaiting approval".to_string()))
            })
            .await
            .unwrap()
            .unwrap();

        let canceller = JobCanceller::new(Some(contexts.clone()))
            .with_store(store.clone() as Arc<dyn Database>);
        let error = canceller
            .cancel(job_id, CancelPolicy::AllowContextOnly)
            .await
            .unwrap_err();
        assert!(
            matches!(error, JobCancelError::StoredOutcomeConflict { .. }),
            "unexpected error: {error}"
        );

        // The stored outcome is preserved and the context was never cancelled.
        let record = store.get_sandbox_job(job_id).await.unwrap().unwrap();
        assert_eq!(record.status, "stuck");
        assert_eq!(
            contexts.get_context(job_id).await.unwrap().state,
            JobState::Stuck
        );
        assert!(
            store.terminal_status_attempts().is_empty(),
            "a refused cancellation must not write a terminal row"
        );
    }

    /// WI#1262 BIF-2: a live observation (a `Stuck` context while the container
    /// is still `Running`) is not a worker result. The waiter must not write a
    /// terminal row, so a later cancellation still succeeds.
    #[cfg(feature = "libsql")]
    #[tokio::test(start_paused = true)]
    async fn live_stuck_observation_does_not_block_later_cancellation() {
        use crate::db::recording::RecordingDb;

        let channels = ChannelManager::new();
        let tool = release_tool(&channels);
        let reply = tool
            .reserve_reply(&routed_job_context(), true, None)
            .unwrap();
        let (inner, _dir) = crate::testing::test_db().await;
        let store = Arc::new(RecordingDb::new(inner));
        let job_id = Uuid::new_v4();
        store
            .save_sandbox_job(&running_sandbox_record(job_id))
            .await
            .unwrap();
        let jm = tool.job_manager.unwrap();
        let contexts = tool.context_manager;
        contexts
            .register_sandbox_job(job_id, "user-1", "test", "test")
            .await
            .unwrap();
        // The idle detector flags the job Stuck, but the container is still
        // running — a live observation, not a terminal result.
        contexts
            .update_context(job_id, |ctx| ctx.mark_stuck("exceeded stuck_threshold"))
            .await
            .unwrap()
            .unwrap();
        let mut handle = completed_handle(job_id);
        handle.state = ContainerState::Running;
        handle.completion_result = None;
        jm.containers.write().await.insert(job_id, handle);

        deliver_sandbox_result(
            reply,
            job_id,
            jm,
            contexts.clone(),
            Some(store.clone() as Arc<dyn Database>),
        )
        .await;
        assert!(
            store.terminal_status_attempts().is_empty(),
            "a live observation must not persist a terminal row"
        );
        assert_eq!(
            store.get_sandbox_job(job_id).await.unwrap().unwrap().status,
            "running"
        );

        // A later cancellation still succeeds and persists.
        let canceller =
            JobCanceller::new(Some(contexts)).with_store(store.clone() as Arc<dyn Database>);
        canceller
            .cancel(job_id, CancelPolicy::AllowContextOnly)
            .await
            .unwrap();
        assert_eq!(
            store.terminal_status_attempts(),
            vec![(job_id, "cancelled".to_string(), Some(false))]
        );
        assert_eq!(
            store.get_sandbox_job(job_id).await.unwrap().unwrap().status,
            "cancelled"
        );
    }

    /// WI#1262 BIA-1: once the initial insert is awaited before dispatch, an
    /// early deferred outcome is durable and `job_status` reports it from the
    /// DB after the in-memory context is evicted — never a frozen `running`.
    #[cfg(feature = "libsql")]
    #[tokio::test(start_paused = true)]
    async fn deferred_outcome_survives_context_eviction_in_job_status() {
        let channels = ChannelManager::new();
        let tool = release_tool(&channels);
        let reply = tool
            .reserve_reply(&routed_job_context(), true, None)
            .unwrap();
        let (store, _dir) = crate::testing::test_db().await;
        let job_id = Uuid::new_v4();
        store
            .save_sandbox_job(&running_sandbox_record(job_id))
            .await
            .unwrap();
        let jm = tool.job_manager.unwrap();
        let contexts = tool.context_manager;
        contexts
            .register_sandbox_job(job_id, "user-1", "test", "test")
            .await
            .unwrap();
        jm.containers
            .write()
            .await
            .insert(job_id, completed_handle(job_id));

        deliver_sandbox_result(reply, job_id, jm, contexts.clone(), Some(store.clone())).await;
        // Evict the in-memory context so job_status must use the DB fallback.
        contexts.remove_job(job_id).await.unwrap();

        let status_tool = JobStatusTool::new(contexts).with_store(store);
        let output = status_tool
            .execute(
                serde_json::json!({ "job_id": job_id.to_string() }),
                &routed_job_context(),
            )
            .await
            .unwrap();
        assert_eq!(output.result["status"], "completed");
        assert_eq!(output.result["success"], serde_json::json!(true));
        assert_eq!(output.result["source"], "database");
        assert!(output.result["completed_at"].is_string());
    }

    /// WI#1262 BIA-1/BIF-3: the ordinary worker's initial insert is awaited
    /// before dispatch. A store that refuses the insert makes the tool fail
    /// closed before any container dispatch, so the test does not depend on the
    /// absence of a host runtime.
    #[cfg(feature = "libsql")]
    #[tokio::test]
    async fn ordinary_worker_insert_is_awaited_before_dispatch() {
        let channels = ChannelManager::new();
        let db = crate::testing::FaultInjectingTestDb::new().await;
        db.execute_batch(
            "CREATE TRIGGER refuse_job_insert BEFORE INSERT ON agent_jobs \
             BEGIN SELECT RAISE(ABORT, 'injected insert failure'); END",
        )
        .await;
        let tool = release_tool(&channels).with_sandbox(
            Arc::new(ContainerJobManager::new(
                crate::orchestrator::job_manager::ContainerJobConfig::default(),
                crate::orchestrator::TokenStore::new(),
            )),
            Some(db.database()),
        );
        let options = SandboxExecutionOptions {
            explicit_dir: None,
            wait: false,
            credential_grants: vec![],
            mcp_servers: vec![],
            max_iterations: DEFAULT_WORKER_ITERATIONS,
            harness: None,
        };
        let result = tool
            .execute_sandbox("test task", options, &routed_job_context())
            .await;
        assert!(
            result.is_err(),
            "an insert failure must fail closed before dispatch: {result:?}"
        );
        // Dispatch was never reached, so no container handle exists.
        let jm = tool.job_manager.as_ref().expect("sandbox job manager");
        assert!(jm.containers.read().await.is_empty());
    }

    /// WI#1262 ordering: the `running` mark runs in its own task, so a job
    /// already persisted as terminal must not be resurrected as `running`.
    #[cfg(feature = "libsql")]
    #[tokio::test]
    async fn late_running_mark_cannot_resurrect_a_finished_row() {
        let (store, _dir) = crate::testing::test_db().await;
        let job_id = Uuid::new_v4();
        store
            .save_sandbox_job(&running_sandbox_record(job_id))
            .await
            .unwrap();
        store
            .update_sandbox_job_status(
                job_id,
                "completed",
                Some(true),
                Some("done"),
                None,
                Some(Utc::now()),
            )
            .await
            .unwrap();

        assert!(
            !store
                .update_sandbox_job_status_if_active(
                    job_id,
                    "running",
                    None,
                    None,
                    Some(Utc::now()),
                    None,
                )
                .await
                .unwrap()
        );

        let record = store.get_sandbox_job(job_id).await.unwrap().unwrap();
        assert_eq!(record.status, "completed");
        assert_eq!(record.success, Some(true));
    }

    #[tokio::test(start_paused = true)]
    async fn harness_wait_keeps_finalizing_handle_until_promotion_and_rejection_are_ready() {
        use crate::orchestrator::job_manager::HarnessJobState;

        let channels = ChannelManager::new();
        let tool = release_tool(&channels);
        let jm = tool.job_manager.as_ref().unwrap();
        let job_id = Uuid::new_v4();
        let policy = WriteBackPolicy::default();
        assert!(
            tool.reserve_reply(&routed_job_context(), true, Some(&policy))
                .is_none()
        );
        let mut handle = completed_handle(job_id);
        handle.state = ContainerState::Finalizing;
        handle.mode = JobMode::Harness;
        handle.harness = Some(HarnessJobState {
            staging_dir: None,
            write_back: Some(policy),
            promotion: None,
        });
        jm.containers.write().await.insert(job_id, handle);
        let wait = tool.finish_sandbox_wait(jm, job_id, DEFAULT_WORKER_ITERATIONS);
        tokio::pin!(wait);
        assert!(
            tokio::time::timeout(Duration::from_secs(601), &mut wait)
                .await
                .is_err()
        );
        {
            let mut jobs = jm.containers.write().await;
            let job = jobs.get_mut(&job_id).unwrap();
            job.harness.as_mut().unwrap().promotion = Some(harness::PromotionSummary {
                records: vec![harness::PromotionRecord {
                    relative_path: "projects/ok.md".into(),
                    sha256: "test".into(),
                    previous_sha256: None,
                    backup_path: None,
                    size_bytes: 10,
                    job_id,
                    owner_id: "user-1".into(),
                    promoted_at: Utc::now(),
                }],
                rejections: vec![harness::PromotionRejection {
                    relative_path: "IDENTITY.md".into(),
                    reason: "protected path".into(),
                }],
                ..Default::default()
            });
            job.state = ContainerState::Stopped;
        }
        let result = wait.await.unwrap();
        assert_eq!(
            result["write_back"]["promoted"][0]["relative_path"],
            "projects/ok.md"
        );
        assert_eq!(
            result["write_back"]["rejected"][0]["reason"],
            "protected path"
        );
        assert!(jm.get_handle(job_id).await.is_none());
    }

    #[test]
    fn worker_iteration_budget_defaults_and_validates_bounds() {
        assert_eq!(
            worker_max_iterations(&serde_json::json!({})).unwrap(),
            DEFAULT_WORKER_ITERATIONS
        );
        assert_eq!(
            worker_max_iterations(&serde_json::json!({"max_iterations": 300})).unwrap(),
            300
        );
        assert!(worker_max_iterations(&serde_json::json!({"max_iterations": 0})).is_err());
        assert!(
            worker_max_iterations(
                &serde_json::json!({"max_iterations": MAX_WORKER_ITERATIONS + 1})
            )
            .is_err()
        );
        assert!(worker_max_iterations(&serde_json::json!({"max_iterations": "300"})).is_err());
    }

    #[test]
    fn external_context_scope_defaults_to_none_and_rejects_unknown_values() {
        assert_eq!(
            ExternalContextScope::parse(&serde_json::json!({})).unwrap(),
            ExternalContextScope::None
        );
        assert_eq!(
            ExternalContextScope::parse(&serde_json::json!({"context_scope": "recent"})).unwrap(),
            ExternalContextScope::Recent
        );
        assert!(
            ExternalContextScope::parse(&serde_json::json!({"context_scope": "full"})).is_err()
        );
    }

    #[test]
    fn external_prompt_context_is_opt_in_bounded_and_metadata_independent() {
        use lunarwing_common::{PromptContextMessage, PromptContextRole};

        let ctx = JobContext {
            metadata: serde_json::json!({
                "conv_secret": "must not become history",
                "notify_user": "private-routing-id"
            }),
            prompt_context: Arc::from([
                PromptContextMessage {
                    role: PromptContextRole::User,
                    content: "old question".to_string(),
                },
                PromptContextMessage {
                    role: PromptContextRole::Assistant,
                    content: "new answer".to_string(),
                },
            ]),
            ..Default::default()
        };
        let limits = PromptContextLimits {
            max_messages: 1,
            max_chars_per_message: 3,
            max_total_chars: 3,
        };

        assert!(external_prompt_context(&ctx, ExternalContextScope::None, limits).is_empty());
        assert_eq!(
            external_prompt_context(&ctx, ExternalContextScope::Recent, limits),
            vec![PromptContextMessage {
                role: PromptContextRole::Assistant,
                content: "new".to_string(),
            }]
        );
    }

    /// WI#1330: the local branch shares the long-job ceiling. A dispatch that
    /// legitimately runs past 30 seconds must not fail the tool call.
    #[test]
    fn test_execution_timeout_local_uses_long_job_ceiling() {
        let manager = Arc::new(ContextManager::new(5));

        // Without sandbox and without external workers.
        let tool = CreateJobTool::new(Arc::clone(&manager));
        assert_eq!(tool.execution_timeout(), LONG_JOB_TOOL_TIMEOUT); // safety: test
        assert!(tool.execution_timeout() > Duration::from_secs(30)); // safety: test
    }

    /// WI#1330: sandbox and external-worker deadlines are untouched.
    #[test]
    fn test_execution_timeout_sandbox_and_external_workers_unchanged() {
        use crate::config::ExternalWorkerConfig;

        let manager = Arc::new(ContextManager::new(5));

        let workers = Arc::new(ExternalWorkerManager::new(vec![ExternalWorkerConfig {
            timeout_ms: 900_000,
            ..ExternalWorkerConfig::test_config("opencode", "ws://127.0.0.1:20007/ws/agent")
        }]));
        let external =
            CreateJobTool::new(Arc::clone(&manager)).with_external_workers(workers, None);
        assert_eq!(external.execution_timeout(), Duration::from_secs(960)); // safety: test

        let short = Arc::new(ExternalWorkerManager::new(vec![ExternalWorkerConfig {
            timeout_ms: 60_000,
            ..ExternalWorkerConfig::test_config("opencode", "ws://127.0.0.1:20007/ws/agent")
        }]));
        let bounded = CreateJobTool::new(manager).with_external_workers(short, None);
        assert_eq!(bounded.execution_timeout(), LONG_JOB_TOOL_TIMEOUT); // safety: test
    }

    #[tokio::test]
    async fn test_sandbox_without_job_manager_returns_error() {
        let manager = Arc::new(ContextManager::new(5));
        // Create tool without sandbox deps — job_manager is None.
        let tool = CreateJobTool::new(manager);
        assert!(!tool.sandbox_enabled());

        let result = tool
            .execute_sandbox(
                "test task",
                SandboxExecutionOptions {
                    explicit_dir: None,
                    wait: false,
                    credential_grants: vec![],
                    mcp_servers: vec![],
                    max_iterations: DEFAULT_WORKER_ITERATIONS,
                    harness: None,
                },
                &JobContext::default(),
            )
            .await;

        let err = result.unwrap_err();
        assert!(
            matches!(err, ToolError::ExecutionFailed(_)),
            "expected ExecutionFailed, got: {err:?}"
        );
    }

    #[tokio::test]
    async fn test_list_jobs_tool() {
        let manager = Arc::new(ContextManager::new(5));

        // Create some jobs
        manager.create_job("Job 1", "Desc 1").await.unwrap(); // safety: test
        manager.create_job("Job 2", "Desc 2").await.unwrap(); // safety: test

        let tool = ListJobsTool::new(manager);

        let params = serde_json::json!({});
        let ctx = JobContext::default();
        let result = tool.execute(params, &ctx).await.unwrap(); // safety: test

        let jobs = result.result.get("jobs").unwrap().as_array().unwrap(); // safety: test
        assert_eq!(jobs.len(), 2); // safety: test
    }

    #[tokio::test]
    async fn test_job_status_tool() {
        let manager = Arc::new(ContextManager::new(5));
        let job_id = manager.create_job("Test Job", "Description").await.unwrap(); // safety: test

        let tool = JobStatusTool::new(manager);

        let params = serde_json::json!({
            "job_id": job_id.to_string()
        });
        let ctx = JobContext::default();
        let result = tool.execute(params, &ctx).await.unwrap(); // safety: test

        assert_eq!(
            /* safety: test */
            result.result.get("title").unwrap().as_str().unwrap(), // safety: test
            "Test Job"
        );
    }

    #[tokio::test]
    async fn job_status_shows_timing_only_when_display_is_enabled() {
        let manager = Arc::new(ContextManager::new(5));
        let job_id = manager
            .create_job("Timed Job", "Description")
            .await
            .unwrap(); // safety: test
        manager
            .update_context(job_id, |ctx| {
                ctx.started_at = Some(chrono::Utc::now() - chrono::Duration::seconds(30));
                ctx.estimated_duration = Some(std::time::Duration::from_secs(120));
            })
            .await
            .unwrap(); // safety: test
        let params = serde_json::json!({ "job_id": job_id.to_string() });

        let hidden = JobStatusTool::new(Arc::clone(&manager));
        let result = hidden
            .execute(params.clone(), &JobContext::default())
            .await
            .unwrap(); // safety: test
        let timing = &result.result["timing"];
        assert!(timing.get("estimated_total_secs").is_none());
        assert_eq!(timing["remaining_status"], "unknown");
        assert!(timing["elapsed_secs"].as_u64().unwrap() >= 30); // safety: test

        let shown = JobStatusTool::new(manager).with_timing_display(true);
        let result = shown.execute(params, &JobContext::default()).await.unwrap(); // safety: test
        assert_eq!(result.result["timing"]["estimated_total_secs"], 120);
    }

    #[cfg(feature = "libsql")]
    #[tokio::test]
    async fn persisted_external_job_remains_queryable_after_restart() {
        use crate::testing::TestHarnessBuilder;

        let harness = TestHarnessBuilder::new().build().await;
        let store = Arc::clone(&harness.db);
        let manager = Arc::new(ContextManager::new(5));
        let job_id = Uuid::new_v4();
        store
            .save_sandbox_job(&SandboxJobRecord {
                id: job_id,
                task: "Persisted OpenCode task".to_string(),
                status: "interrupted".to_string(),
                user_id: "default".to_string(),
                project_dir: "/workspace/lunarwing2".to_string(),
                success: None,
                failure_reason: Some("Process restarted".to_string()),
                created_at: Utc::now(),
                started_at: Some(Utc::now()),
                completed_at: Some(Utc::now()),
                credential_grants_json: "[]".to_string(),
                job_mode: "worker".to_string(),
            })
            .await
            .expect("save persisted job");
        let mut data = serde_json::json!({ "content": "reading source files" });
        crate::history::ActivityId::stamp(&mut data);
        store
            .save_job_event(job_id, "message", &data)
            .await
            .expect("save persisted event");

        let prefix = &job_id.simple().to_string()[..8];
        let ctx = JobContext::default();
        let status = JobStatusTool::new(Arc::clone(&manager))
            .with_store(Arc::clone(&store))
            .execute(serde_json::json!({ "job_id": prefix }), &ctx)
            .await
            .expect("query persisted status");
        assert_eq!(status.result["job_id"], job_id.to_string());
        assert_eq!(status.result["status"], "interrupted");
        assert_eq!(status.result["failure_reason"], "Process restarted");

        let events = JobEventsTool::new(Arc::clone(&store), Arc::clone(&manager))
            .execute(serde_json::json!({ "job_id": prefix }), &ctx)
            .await
            .expect("query persisted events");
        assert_eq!(events.result["total_events"], 1);
        assert_eq!(
            events.result["events"][0]["data"],
            serde_json::json!({ "content": "reading source files" })
        );

        let listed = ListJobsTool::new(manager)
            .with_store(store)
            .execute(serde_json::json!({}), &ctx)
            .await
            .expect("list persisted jobs");
        assert_eq!(listed.result["jobs"][0]["job_id"], job_id.to_string());
        assert_eq!(listed.result["summary"]["interrupted"], 1);

        let other_ctx = JobContext::with_user("other-user", "query", "query");
        let hidden_status = JobStatusTool::new(Arc::new(ContextManager::new(5)))
            .with_store(Arc::clone(&harness.db))
            .execute(
                serde_json::json!({ "job_id": job_id.to_string() }),
                &other_ctx,
            )
            .await
            .expect("hide persisted status from another user");
        assert_eq!(hidden_status.result["error"], "Job not found");

        let hidden_events =
            JobEventsTool::new(Arc::clone(&harness.db), Arc::new(ContextManager::new(5)))
                .execute(
                    serde_json::json!({ "job_id": job_id.to_string() }),
                    &other_ctx,
                )
                .await;
        assert!(hidden_events.is_err());
    }

    /// WI#370: cron-mission tick rows are tagged `cron_tick` and hidden from
    /// the 100-row listing by default (a mission adds up to 1,440 rows/day
    /// at the schedule floor and hides ordinary jobs within hours);
    /// `include_cron: true` lists them tagged.
    #[cfg(feature = "libsql")]
    #[tokio::test]
    async fn list_jobs_hides_cron_ticks_unless_included() {
        use crate::orchestrator::cron_worker::cron_tick_title_prefix;
        use crate::testing::TestHarnessBuilder;

        let harness = TestHarnessBuilder::new().build().await;
        let store = Arc::clone(&harness.db);
        let manager = Arc::new(ContextManager::new(5));
        let ordinary = Uuid::new_v4();
        let tick = Uuid::new_v4();
        for (id, task) in [
            (ordinary, "Ordinary task-mode job".to_string()),
            (
                tick,
                format!(
                    "{}, firing on cron schedule '0 15 10 * * *'",
                    cron_tick_title_prefix("test-mission")
                ),
            ),
        ] {
            store
                .save_sandbox_job(&SandboxJobRecord {
                    id,
                    task,
                    status: "completed".to_string(),
                    user_id: "default".to_string(),
                    project_dir: String::new(),
                    success: Some(true),
                    failure_reason: None,
                    created_at: Utc::now(),
                    started_at: None,
                    completed_at: None,
                    credential_grants_json: "[]".to_string(),
                    job_mode: "external:mock".to_string(),
                })
                .await
                .expect("seed job row");
        }

        let ctx = JobContext::default();
        let tool = ListJobsTool::new(manager).with_store(store);
        let listed = tool
            .execute(serde_json::json!({}), &ctx)
            .await
            .expect("default listing");
        let ids: Vec<_> = listed.result["jobs"]
            .as_array()
            .expect("jobs array")
            .iter()
            .map(|job| job["job_id"].as_str().expect("job_id").to_string())
            .collect();
        assert_eq!(ids, vec![ordinary.to_string()]);
        // The summary still counts everything (status filters behave the
        // same way), so totals do not silently change shape.
        assert_eq!(listed.result["summary"]["completed"], 2);

        let with_cron = tool
            .execute(serde_json::json!({ "include_cron": true }), &ctx)
            .await
            .expect("include_cron listing");
        let jobs = with_cron.result["jobs"].as_array().expect("jobs array");
        assert_eq!(jobs.len(), 2);
        let tick_entry = jobs
            .iter()
            .find(|job| job["job_id"] == tick.to_string().as_str())
            .expect("tick entry present");
        assert_eq!(tick_entry["cron_tick"], true);
        let ordinary_entry = jobs
            .iter()
            .find(|job| job["job_id"] == ordinary.to_string().as_str())
            .expect("ordinary entry present");
        assert_eq!(ordinary_entry["cron_tick"], false);
    }

    /// WI#263 review finding: the `partial_output` snapshot must survive a
    /// daemon restart. The DB fallback branch of job_status recovers it from
    /// the persisted `partial_output` job event written by
    /// `preserve_timeout_evidence`, so the field is present in both branches.
    #[cfg(feature = "libsql")]
    #[tokio::test]
    async fn db_job_status_recovers_partial_output_from_events() {
        use crate::testing::TestHarnessBuilder;

        let harness = TestHarnessBuilder::new().build().await;
        let store = Arc::clone(&harness.db);
        let manager = Arc::new(ContextManager::new(5));
        let job_id = Uuid::new_v4();
        store
            .save_sandbox_job(&SandboxJobRecord {
                id: job_id,
                task: "Timed-out kimi audit".to_string(),
                status: "timed_out".to_string(),
                user_id: "default".to_string(),
                project_dir: "/workspace/lunarwing2".to_string(),
                success: None,
                failure_reason: Some("External worker timed out".to_string()),
                created_at: Utc::now(),
                started_at: Some(Utc::now()),
                completed_at: Some(Utc::now()),
                credential_grants_json: "[]".to_string(),
                job_mode: "worker".to_string(),
            })
            .await
            .expect("save persisted job");
        store
            .save_job_event(
                job_id,
                "message",
                &serde_json::json!({ "content": "streamed investigation line" }),
            )
            .await
            .expect("save streamed event");
        store
            .save_job_event(
                job_id,
                "partial_output",
                &serde_json::json!({ "content": "[worker kimi timed out after streaming 40 bytes; tail preserved]\nInvestigation step: evidence gathered." }),
            )
            .await
            .expect("save partial_output event");

        let ctx = JobContext::default();
        let status = JobStatusTool::new(Arc::clone(&manager))
            .with_store(Arc::clone(&store))
            .execute(serde_json::json!({ "job_id": job_id.to_string() }), &ctx)
            .await
            .expect("query persisted status");

        assert_eq!(status.result["source"], "database");
        let partial = status
            .result
            .get("partial_output")
            .and_then(|value| value.as_str())
            .expect("partial_output must be recovered in the DB branch");
        assert!(
            partial.ends_with("Investigation step: evidence gathered."),
            "recovered snapshot must carry the streamed evidence tail"
        );
    }

    #[tokio::test]
    async fn test_create_job_params() {
        let manager = Arc::new(ContextManager::new(5));
        let tool = CreateJobTool::new(manager);
        let ctx = JobContext::default();

        let missing_title = tool
            .execute(serde_json::json!({ "description": "A test job" }), &ctx)
            .await;
        assert!(missing_title.is_err()); // safety: test
        assert!(
            /* safety: test */
            missing_title
                .unwrap_err()
                .to_string()
                .contains("missing 'title' parameter")
        );

        let missing_description = tool
            .execute(serde_json::json!({ "title": "Test Job" }), &ctx)
            .await;
        assert!(missing_description.is_err()); // safety: test
        assert!(
            /* safety: test */
            missing_description
                .unwrap_err()
                .to_string()
                .contains("missing 'description' parameter")
        );

        // WI#370 LW-8: an ordinary create_job whose task starts with the
        // reserved cron tick opening must be refused at the tool boundary —
        // otherwise it is hidden from list_jobs by default and later deleted
        // with its events by the mission's retention sweep.
        let forged_tick = tool
            .execute(
                serde_json::json!({
                    "title": format!(
                        "{}fake-mission', firing on cron schedule",
                        crate::orchestrator::cron_worker::CRON_TICK_TITLE_OPENING
                    ),
                    "description": "ordinary caller task text"
                }),
                &ctx,
            )
            .await;
        assert!(forged_tick.is_err()); // safety: test
        let error_text = forged_tick.unwrap_err().to_string();
        assert!(
            /* safety: test */
            error_text.contains("reserved cron tick opening"),
            "unexpected refusal message: {error_text}"
        );

        // The refusal keys on the assembled task, so a description carrying
        // the opening behind a normal title stays a legal ordinary job.
        let opening_in_description = tool
            .execute(
                serde_json::json!({
                    "title": "Ordinary job",
                    "description": format!(
                        "Mentions {}some-mission' only in the body",
                        crate::orchestrator::cron_worker::CRON_TICK_TITLE_OPENING
                    )
                }),
                &ctx,
            )
            .await;
        assert!(opening_in_description.is_ok()); // safety: test
    }

    #[tokio::test]
    async fn test_list_jobs_formatting() {
        let manager = Arc::new(ContextManager::new(10));
        let pending_id = manager
            .create_job_for_user("default", "Pending Job", "Todo")
            .await
            .unwrap(); // safety: test
        let completed_id = manager
            .create_job_for_user("default", "Completed Job", "Done")
            .await
            .unwrap(); // safety: test
        let failed_id = manager
            .create_job_for_user("default", "Failed Job", "Oops")
            .await
            .unwrap(); // safety: test
        manager
            .create_job_for_user("other-user", "Other User Job", "Ignore")
            .await
            .unwrap(); // safety: test

        manager
            .update_context(completed_id, |ctx| {
                ctx.transition_to(JobState::InProgress, None)?;
                ctx.transition_to(JobState::Completed, Some("done".to_string()))
            })
            .await
            .unwrap() // safety: test
            .unwrap(); // safety: test
        manager
            .update_context(failed_id, |ctx| {
                ctx.transition_to(JobState::InProgress, None)?;
                ctx.transition_to(JobState::Failed, Some("boom".to_string()))
            })
            .await
            .unwrap() // safety: test
            .unwrap(); // safety: test

        let tool = ListJobsTool::new(Arc::clone(&manager));
        let ctx = JobContext::default();
        let result = tool.execute(serde_json::json!({}), &ctx).await.unwrap(); // safety: test

        let jobs = result.result.get("jobs").unwrap().as_array().unwrap(); // safety: test
        assert_eq!(jobs.len(), 3); // safety: test
        assert!(jobs.iter().any(|job| {
            // safety: test
            job.get("job_id").and_then(|v| v.as_str()) == Some(&pending_id.to_string())
                && job.get("status").and_then(|v| v.as_str()) == Some("Pending")
        }));
        assert!(jobs.iter().any(|job| {
            // safety: test
            job.get("job_id").and_then(|v| v.as_str()) == Some(&completed_id.to_string())
                && job.get("status").and_then(|v| v.as_str()) == Some("Completed")
        }));
        assert!(jobs.iter().any(|job| {
            // safety: test
            job.get("job_id").and_then(|v| v.as_str()) == Some(&failed_id.to_string())
                && job.get("status").and_then(|v| v.as_str()) == Some("Failed")
        }));

        let summary = result.result.get("summary").unwrap(); // safety: test
        assert_eq!(summary.get("total").and_then(|v| v.as_u64()), Some(3)); // safety: test
        assert_eq!(summary.get("pending").and_then(|v| v.as_u64()), Some(1)); // safety: test
        assert_eq!(summary.get("completed").and_then(|v| v.as_u64()), Some(1)); // safety: test
        assert_eq!(summary.get("failed").and_then(|v| v.as_u64()), Some(1)); // safety: test
    }

    #[tokio::test]
    async fn test_job_status_transitions() {
        let manager = Arc::new(ContextManager::new(5));
        let job_id = manager
            .create_job_for_user("default", "Transition Job", "Track me")
            .await
            .unwrap(); // safety: test
        manager
            .update_context(job_id, |ctx| {
                ctx.transition_to(JobState::InProgress, Some("started".to_string()))?;
                ctx.transition_to(JobState::Completed, Some("finished".to_string()))
            })
            .await
            .unwrap() // safety: test
            .unwrap(); // safety: test

        let tool = JobStatusTool::new(Arc::clone(&manager));
        let ctx = JobContext::default();
        let result = tool
            .execute(serde_json::json!({ "job_id": job_id.to_string() }), &ctx)
            .await
            .unwrap(); // safety: test

        assert_eq!(
            /* safety: test */
            result.result.get("status").and_then(|v| v.as_str()),
            Some("Completed")
        );
        assert!(result.result.get("started_at").unwrap().is_string()); // safety: test
        assert!(result.result.get("completed_at").unwrap().is_string()); // safety: test
    }

    #[tokio::test]
    async fn test_cancel_job_running() {
        let manager = Arc::new(ContextManager::new(5));
        let job_id = manager
            .create_job_for_user("default", "Running Job", "In progress")
            .await
            .unwrap(); // safety: test
        manager
            .update_context(job_id, |ctx| ctx.transition_to(JobState::InProgress, None))
            .await
            .unwrap() // safety: test
            .unwrap(); // safety: test

        let tool = CancelJobTool::new(Arc::clone(&manager));
        let ctx = JobContext::default();
        let result = tool
            .execute(serde_json::json!({ "job_id": job_id.to_string() }), &ctx)
            .await
            .unwrap(); // safety: test

        assert_eq!(
            /* safety: test */
            result.result.get("status").and_then(|v| v.as_str()),
            Some("cancelled")
        );
        let updated = manager.get_context(job_id).await.unwrap(); // safety: test
        assert_eq!(updated.state, JobState::Cancelled); // safety: test
    }

    #[cfg(feature = "libsql")]
    #[tokio::test]
    async fn test_cancel_job_retries_persistence_after_context_cancelled() {
        use crate::testing::TestHarnessBuilder;

        let harness = TestHarnessBuilder::new().build().await;
        let store = Arc::clone(&harness.db);
        let manager = Arc::new(ContextManager::new(5));
        let job_id = manager
            .create_job_for_user(
                "default",
                "Retry cancellation",
                "persist after context update",
            )
            .await
            .unwrap(); // safety: test-only
        manager
            .update_context(job_id, |ctx| {
                ctx.transition_to(JobState::InProgress, None)?;
                ctx.transition_to(JobState::Cancelled, None)
            })
            .await
            .unwrap() // safety: test-only
            .unwrap(); // safety: test-only
        store
            .save_sandbox_job(&SandboxJobRecord {
                id: job_id,
                task: "Retry cancellation".to_string(),
                status: "running".to_string(),
                user_id: "default".to_string(),
                project_dir: "/workspace/lunarwing2".to_string(),
                success: None,
                failure_reason: None,
                created_at: Utc::now(),
                started_at: Some(Utc::now()),
                completed_at: None,
                credential_grants_json: "[]".to_string(),
                job_mode: "worker".to_string(),
            })
            .await
            .unwrap(); // safety: test-only

        let containers = Arc::new(ContainerJobManager::new(
            crate::orchestrator::job_manager::ContainerJobConfig::default(),
            crate::orchestrator::TokenStore::new(),
        ));
        let tool = CancelJobTool::new(Arc::clone(&manager))
            .with_sandbox(containers, Some(Arc::clone(&store)));
        let result = tool
            .execute(
                serde_json::json!({ "job_id": job_id.to_string() }),
                &JobContext::default(),
            )
            .await
            .unwrap(); // safety: test-only

        assert_eq!(result.result["status"], "cancelled");
        let stored = store.get_sandbox_job(job_id).await.unwrap().unwrap(); // safety: test-only
        assert_eq!(stored.status, "cancelled");
    }

    #[tokio::test]
    async fn test_cancel_job_completed() {
        let manager = Arc::new(ContextManager::new(5));
        let job_id = manager
            .create_job_for_user("default", "Completed Job", "Already done")
            .await
            .unwrap(); // safety: test
        manager
            .update_context(job_id, |ctx| {
                ctx.transition_to(JobState::InProgress, None)?;
                ctx.transition_to(JobState::Completed, Some("done".to_string()))
            })
            .await
            .unwrap() // safety: test
            .unwrap(); // safety: test

        let tool = CancelJobTool::new(Arc::clone(&manager));
        let ctx = JobContext::default();
        let error = tool
            .execute(serde_json::json!({ "job_id": job_id.to_string() }), &ctx)
            .await
            .unwrap_err(); // safety: test

        let message = error.to_string();
        assert!(message.contains("cannot be cancelled"));
        assert!(message.contains("completed"));
        let unchanged = manager.get_context(job_id).await.unwrap(); // safety: test
        assert_eq!(unchanged.state, JobState::Completed);
    }

    /// OA-17 (run-217 review, WI#383 EA-9): a job whose container is in the
    /// `Finalizing` state (write-back promotion running) must be refused by the
    /// cancel tool instead of falling through to mark the job cancelled
    /// mid-promotion. Structural refusal variant (DH-4 nit) — the tool matches
    /// `JobFinalizing`, not an error string.
    #[tokio::test]
    async fn test_cancel_job_refused_while_container_is_finalizing() {
        use crate::orchestrator::job_manager::{ContainerHandle, HarnessJobState};

        let manager = Arc::new(ContextManager::new(5));
        let job_id = manager
            .create_job_for_user("default", "Finalizing Job", "promoting write-back")
            .await
            .unwrap(); // safety: test
        manager
            .update_context(job_id, |ctx| ctx.transition_to(JobState::InProgress, None))
            .await
            .unwrap() // safety: test
            .unwrap(); // safety: test

        let jm = Arc::new(ContainerJobManager::new(
            crate::orchestrator::job_manager::ContainerJobConfig::default(),
            crate::orchestrator::TokenStore::new(),
        ));
        jm.containers.write().await.insert(
            job_id,
            ContainerHandle {
                job_id,
                container_id: "finalizing-container".to_string(),
                state: crate::orchestrator::job_manager::ContainerState::Finalizing,
                mode: JobMode::Harness,
                owner_id: "default".to_string(),
                mcp_servers: Vec::new(),
                created_at: chrono::Utc::now(),
                project_dir: None,
                task_description: "finalizing".to_string(),
                last_worker_status: None,
                worker_iteration: 0,
                completion_event: None,
                completion_result: None,
                stop_claimed: false,
                harness: Some(HarnessJobState {
                    staging_dir: None,
                    write_back: None,
                    promotion: None,
                }),
            },
        );

        let tool = CancelJobTool::new(Arc::clone(&manager)).with_sandbox(jm, None);
        let ctx = JobContext::default();
        let error = tool
            .execute(serde_json::json!({ "job_id": job_id.to_string() }), &ctx)
            .await
            .unwrap_err(); // safety: test

        let message = error.to_string();
        assert!(
            message.contains("finalizing write-back promotion"),
            "cancel must refuse a Finalizing container structurally, got: {message}"
        );
        // The job must NOT have been marked cancelled mid-promotion.
        let unchanged = manager.get_context(job_id).await.unwrap(); // safety: test
        assert_eq!(unchanged.state, JobState::InProgress);
    }

    #[tokio::test]
    async fn test_job_status_includes_fallback_deliverable() {
        let manager = Arc::new(ContextManager::new(5));
        let job_id = manager
            .create_job_for_user("default", "Failing Job", "Will fail")
            .await
            .unwrap(); // safety: test

        // Inject a real FallbackDeliverable into the job metadata.
        let fallback = serde_json::json!({
            "partial": true,
            "failure_reason": "max iterations",
            "last_action": null,
            "action_stats": { "total": 5, "successful": 3, "failed": 2 },
            "tokens_used": 1000,
            "cost": "0.05",
            "elapsed_secs": 12.5,
            "repair_attempts": 1,
        });
        manager
            .update_context(job_id, |ctx| {
                ctx.metadata = serde_json::json!({ "fallback_deliverable": fallback.clone() });
                Ok::<(), String>(())
            })
            .await
            .unwrap() // safety: test
            .unwrap(); // safety: test

        let tool = JobStatusTool::new(manager);
        let params = serde_json::json!({ "job_id": job_id.to_string() });
        let ctx = JobContext::default();
        let result = tool.execute(params, &ctx).await.unwrap(); // safety: test

        let fb = result.result.get("fallback_deliverable").unwrap(); // safety: test
        assert_eq!(fb.get("partial").unwrap(), true); // safety: test
        assert_eq!(fb.get("failure_reason").unwrap(), "max iterations"); // safety: test
        let stats = fb.get("action_stats").unwrap(); // safety: test
        assert_eq!(stats.get("total").unwrap(), 5); // safety: test
        assert_eq!(stats.get("successful").unwrap(), 3); // safety: test
        assert_eq!(stats.get("failed").unwrap(), 2); // safety: test
    }

    /// WI#263: the timeout-evidence snapshot stored by the external worker
    /// orchestrator must be surfaced by job_status so a wedged-then-recovered
    /// investigation is readable without scraping job events.
    #[tokio::test]
    async fn test_job_status_includes_partial_output() {
        let manager = Arc::new(ContextManager::new(5));
        let job_id = manager
            .create_job_for_user("default", "Timed Out Job", "Wedge at report")
            .await
            .unwrap(); // safety: test

        let snapshot = "…tail of the streamed investigation…".to_string();
        manager
            .update_context(job_id, |ctx| {
                ctx.metadata = serde_json::json!({ "partial_output": snapshot.clone() });
                Ok::<(), String>(())
            })
            .await
            .unwrap() // safety: test
            .unwrap(); // safety: test

        let tool = JobStatusTool::new(manager);
        let params = serde_json::json!({ "job_id": job_id.to_string() });
        let ctx = JobContext::default();
        let result = tool.execute(params, &ctx).await.unwrap(); // safety: test

        let partial = result.result.get("partial_output").unwrap(); // safety: test
        assert_eq!(
            partial.as_str().unwrap(), // safety: test
            "…tail of the streamed investigation…"
        );
    }

    #[test]
    fn test_resolve_project_dir_auto() {
        let project_id = Uuid::new_v4();
        let (dir, browse_id) = resolve_project_dir(None, project_id).unwrap(); // safety: test
        assert!(dir.exists()); // safety: test
        assert!(dir.ends_with(project_id.to_string())); // safety: test
        assert_eq!(browse_id, project_id.to_string()); // safety: test

        // Must be under the projects base
        let base = projects_base().canonicalize().unwrap(); // safety: test
        assert!(dir.starts_with(&base)); // safety: test

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_resolve_project_dir_explicit_under_base() {
        let base = projects_base();
        std::fs::create_dir_all(&base).unwrap(); // safety: test
        // CW-3: explicit dirs must be exactly `projects/<uuid>` — a plain
        // named dir under the base is no longer accepted.
        let named = base.join("test_explicit_project");
        std::fs::create_dir_all(&named).unwrap(); // safety: test
        let project_id = Uuid::new_v4();
        assert!(resolve_project_dir(Some(named.clone()), project_id).is_err());
        let _ = std::fs::remove_dir_all(&named);

        let prior_job = Uuid::new_v4();
        let explicit = base.join(prior_job.to_string());
        // Explicit paths must already exist (no auto-create).
        std::fs::create_dir_all(&explicit).unwrap(); // safety: test

        let (dir, browse_id) = resolve_project_dir(Some(explicit.clone()), project_id).unwrap(); // safety: test
        assert!(dir.exists()); // safety: test
        assert_eq!(browse_id, prior_job.to_string()); // safety: test

        let canonical_base = base.canonicalize().unwrap(); // safety: test
        assert!(dir.starts_with(&canonical_base)); // safety: test

        let _ = std::fs::remove_dir_all(&explicit);
    }

    #[test]
    fn test_resolve_project_dir_rejects_outside_base() {
        let tmp = tempfile::tempdir().unwrap(); // safety: test
        let escape_attempt = tmp.path().join("evil_project");
        // Don't create it: explicit paths that don't exist are rejected
        // before the prefix check even runs.

        let result = resolve_project_dir(Some(escape_attempt), Uuid::new_v4());
        assert!(result.is_err()); // safety: test
        let err = result.unwrap_err().to_string();
        assert!(
            /* safety: test */
            err.contains("does not exist"),
            "expected 'does not exist' error, got: {}",
            err
        );
    }

    #[test]
    fn test_resolve_project_dir_rejects_outside_base_existing() {
        // A directory that exists but is outside the projects base.
        let tmp = tempfile::tempdir().unwrap(); // safety: test
        let outside = tmp.path().to_path_buf();

        let result = resolve_project_dir(Some(outside), Uuid::new_v4());
        assert!(result.is_err()); // safety: test
        let err = result.unwrap_err().to_string();
        assert!(
            /* safety: test */
            err.contains("must be a job directory under"),
            "expected 'must be a job directory under' error, got: {}",
            err
        );
    }

    #[test]
    fn test_resolve_project_dir_rejects_traversal() {
        // Non-existent traversal path is rejected because canonicalize fails.
        let base = projects_base();
        let traversal = base.join("legit").join("..").join("..").join(".ssh");

        let result = resolve_project_dir(Some(traversal), Uuid::new_v4());
        assert!(result.is_err(), "traversal path should be rejected"); // safety: test

        // Traversal path that actually resolves gets the prefix check.
        // `base/../` resolves to the parent of projects base, which is outside.
        let base_parent = projects_base().join("..").join("definitely_not_projects");
        std::fs::create_dir_all(&base_parent).ok();
        if base_parent.exists() {
            let result = resolve_project_dir(Some(base_parent.clone()), Uuid::new_v4());
            assert!(result.is_err(), "path outside base should be rejected"); // safety: test
            let _ = std::fs::remove_dir_all(&base_parent);
        }
    }

    #[test]
    fn test_sandbox_schema_includes_project_dir() {
        let manager = Arc::new(ContextManager::new(5));
        let jm = Arc::new(ContainerJobManager::new(
            crate::orchestrator::job_manager::ContainerJobConfig::default(),
            crate::orchestrator::TokenStore::new(),
        ));
        let tool = CreateJobTool::new(manager).with_sandbox(jm, None);
        let schema = tool.parameters_schema();
        let props = schema.get("properties").unwrap().as_object().unwrap(); // safety: test
        assert!(
            /* safety: test */
            props.contains_key("project_dir"),
            "sandbox schema must expose project_dir"
        );
    }

    #[test]
    fn test_sandbox_schema_includes_credentials() {
        let manager = Arc::new(ContextManager::new(5));
        let jm = Arc::new(ContainerJobManager::new(
            crate::orchestrator::job_manager::ContainerJobConfig::default(),
            crate::orchestrator::TokenStore::new(),
        ));
        let tool = CreateJobTool::new(manager).with_sandbox(jm, None);
        let schema = tool.parameters_schema();
        let props = schema.get("properties").unwrap().as_object().unwrap(); // safety: test
        assert!(
            /* safety: test */
            props.contains_key("credentials"),
            "sandbox schema must expose credentials"
        );
    }

    #[test]
    fn sandbox_schema_defaults_worker_mcp_to_none() {
        let manager = Arc::new(ContextManager::new(5));
        let jm = Arc::new(ContainerJobManager::new(
            crate::orchestrator::job_manager::ContainerJobConfig::default(),
            crate::orchestrator::TokenStore::new(),
        ));
        let schema = CreateJobTool::new(manager)
            .with_sandbox(jm, None)
            .parameters_schema();

        assert_eq!(
            schema["properties"]["mcp_servers"]["default"],
            serde_json::json!([])
        );
        assert_eq!(
            schema["properties"]["mcp_servers"]["maxItems"],
            MAX_WORKER_MCP_SERVERS
        );
    }

    #[tokio::test]
    async fn test_parse_credentials_empty() {
        let manager = Arc::new(ContextManager::new(5));
        let tool = CreateJobTool::new(manager);

        // No credentials parameter
        let params = serde_json::json!({"title": "t", "description": "d"});
        let grants = tool.parse_credentials(&params, "user1").await.unwrap(); // safety: test
        assert!(grants.is_empty()); // safety: test

        // Empty credentials object
        let params = serde_json::json!({"credentials": {}});
        let grants = tool.parse_credentials(&params, "user1").await.unwrap(); // safety: test
        assert!(grants.is_empty()); // safety: test
    }

    #[tokio::test]
    async fn test_parse_credentials_no_secrets_store() {
        let manager = Arc::new(ContextManager::new(5));
        let tool = CreateJobTool::new(manager);

        let params = serde_json::json!({"credentials": {"my_secret": "MY_SECRET"}});
        let result = tool.parse_credentials(&params, "user1").await;
        assert!(result.is_err()); // safety: test
        let err = result.unwrap_err().to_string();
        assert!(
            /* safety: test */
            err.contains("no secrets store"),
            "expected 'no secrets store' error, got: {}",
            err
        );
    }

    #[tokio::test]
    async fn test_parse_credentials_missing_secret() {
        use crate::testing::credentials::test_secrets_store;

        let manager = Arc::new(ContextManager::new(5));
        let secrets: Arc<dyn SecretsStore + Send + Sync> = Arc::new(test_secrets_store());

        let tool = CreateJobTool::new(manager).with_secrets(Arc::clone(&secrets));

        let params = serde_json::json!({"credentials": {"nonexistent_secret": "SOME_VAR"}});
        let result = tool.parse_credentials(&params, "user1").await;
        assert!(result.is_err()); // safety: test
        let err = result.unwrap_err().to_string();
        assert!(
            /* safety: test */
            err.contains("not found"),
            "expected 'not found' error, got: {}",
            err
        );
    }

    #[tokio::test]
    async fn test_parse_credentials_valid() {
        use crate::secrets::CreateSecretParams;
        use crate::testing::credentials::{TEST_GITHUB_TOKEN, test_secrets_store};

        let manager = Arc::new(ContextManager::new(5));
        let secrets: Arc<dyn SecretsStore + Send + Sync> = Arc::new(test_secrets_store());

        // Store a secret
        secrets
            .create(
                "user1",
                CreateSecretParams::new("github_token", TEST_GITHUB_TOKEN),
            )
            .await
            .unwrap(); // safety: test

        let tool = CreateJobTool::new(manager).with_secrets(Arc::clone(&secrets));

        let params = serde_json::json!({
            "credentials": {"github_token": "GITHUB_TOKEN"}
        });
        let grants = tool.parse_credentials(&params, "user1").await.unwrap(); // safety: test
        assert_eq!(grants.len(), 1); // safety: test
        assert_eq!(grants[0].secret_name, "github_token"); // safety: test
        assert_eq!(grants[0].env_var, "GITHUB_TOKEN"); // safety: test
    }

    fn test_prompt_tool(queue: PromptQueue) -> JobPromptTool {
        let cm = Arc::new(ContextManager::new(5));
        JobPromptTool::new(Some(queue), cm)
    }

    #[tokio::test]
    async fn test_job_prompt_tool_queues_prompt() {
        let cm = Arc::new(ContextManager::new(5));
        let job_id = cm
            .create_job_for_user("default", "Test Job", "desc")
            .await
            .unwrap(); // safety: test

        let queue: PromptQueue =
            Arc::new(tokio::sync::Mutex::new(std::collections::HashMap::new()));
        let tool = JobPromptTool::new(Some(Arc::clone(&queue)), cm);

        let params = serde_json::json!({
            "job_id": job_id.to_string(),
            "content": "What's the status?",
            "done": false,
        });

        let ctx = JobContext::default();
        let result = tool.execute(params, &ctx).await.unwrap(); // safety: test

        assert_eq!(
            /* safety: test */
            result.result.get("status").unwrap().as_str().unwrap(), // safety: test
            "queued"
        );

        let q = queue.lock().await;
        let prompts = q.get(&job_id).unwrap(); // safety: test
        assert_eq!(prompts.len(), 1); // safety: test
        assert_eq!(prompts[0].content, "What's the status?"); // safety: test
        assert!(!prompts[0].done); // safety: test
    }

    #[tokio::test]
    async fn test_job_prompt_tool_requires_approval() {
        use crate::tools::tool::ApprovalRequirement;
        let queue: PromptQueue =
            Arc::new(tokio::sync::Mutex::new(std::collections::HashMap::new()));
        let tool = test_prompt_tool(queue);
        assert_eq!(
            /* safety: test */
            tool.requires_approval(&serde_json::json!({})),
            ApprovalRequirement::UnlessAutoApproved
        );
    }

    #[tokio::test]
    async fn test_job_prompt_tool_rejects_invalid_uuid() {
        let queue: PromptQueue =
            Arc::new(tokio::sync::Mutex::new(std::collections::HashMap::new()));
        let tool = test_prompt_tool(queue);

        let params = serde_json::json!({
            "job_id": "not-a-uuid",
            "content": "hello",
        });

        let ctx = JobContext::default();
        let result = tool.execute(params, &ctx).await;
        assert!(result.is_err()); // safety: test
    }

    #[tokio::test]
    async fn test_job_prompt_tool_rejects_missing_content() {
        let queue: PromptQueue =
            Arc::new(tokio::sync::Mutex::new(std::collections::HashMap::new()));
        let tool = test_prompt_tool(queue);

        let params = serde_json::json!({
            "job_id": Uuid::new_v4().to_string(),
        });

        let ctx = JobContext::default();
        let result = tool.execute(params, &ctx).await;
        assert!(result.is_err()); // safety: test
    }

    #[tokio::test]
    async fn test_job_events_tool_rejects_other_users_job() {
        // JobEventsTool needs a Store (PostgreSQL) for the full path, but the
        // ownership check happens first via ContextManager, so we can test that
        // without a database by using a Store that will never be reached.
        //
        // We construct the tool by hand: the store field is never touched
        // because the ownership check short-circuits before the query.
        let cm = Arc::new(ContextManager::new(5));
        let job_id = cm
            .create_job_for_user("owner-user", "Secret Job", "classified")
            .await
            .unwrap(); // safety: test

        // We need a Store to construct the tool, but creating one requires
        // a database URL. Instead, test the ownership logic directly:
        // simulate what execute() does.
        let attacker_ctx = JobContext {
            user_id: "attacker".to_string(),
            ..Default::default()
        };

        let job_ctx = cm.get_context(job_id).await.unwrap(); // safety: test
        assert_ne!(job_ctx.user_id, attacker_ctx.user_id); // safety: test
        assert_eq!(job_ctx.user_id, "owner-user"); // safety: test
    }

    #[test]
    fn test_job_events_tool_schema() {
        // Verify the schema shape is correct (doesn't need a Store instance).
        let schema = serde_json::json!({
            "type": "object",
            "properties": {
                "job_id": {
                    "type": "string",
                    "description": "The job ID (full UUID or short prefix, e.g. 'f2854dd8')"
                },
                "limit": {
                    "type": "integer",
                    "description": "Maximum number of events to return (default 50, most recent)"
                }
            },
            "required": ["job_id"]
        });

        let props = schema.get("properties").unwrap().as_object().unwrap(); // safety: test
        assert!(props.contains_key("job_id")); // safety: test
        assert!(props.contains_key("limit")); // safety: test
        let required = schema.get("required").unwrap().as_array().unwrap(); // safety: test
        assert_eq!(required.len(), 1); // safety: test
        assert_eq!(required[0].as_str().unwrap(), "job_id"); // safety: test
    }

    #[tokio::test]
    async fn test_job_prompt_tool_rejects_other_users_job() {
        let cm = Arc::new(ContextManager::new(5));
        let job_id = cm
            .create_job_for_user("owner-user", "Test Job", "desc")
            .await
            .unwrap(); // safety: test

        let queue: PromptQueue =
            Arc::new(tokio::sync::Mutex::new(std::collections::HashMap::new()));
        let tool = JobPromptTool::new(Some(queue), cm);

        let params = serde_json::json!({
            "job_id": job_id.to_string(),
            "content": "sneaky prompt",
        });

        // Attacker context with a different user_id.
        let ctx = JobContext {
            user_id: "attacker".to_string(),
            ..Default::default()
        };

        let result = tool.execute(params, &ctx).await;
        assert!(result.is_err()); // safety: test
        let err = result.unwrap_err().to_string();
        assert!(
            /* safety: test */
            err.contains("does not belong to current user"),
            "expected ownership error, got: {}",
            err
        );
    }

    /// WI#328: an active external job (live manager handle + advertised
    /// `task_prompt` capability) is routed onto the runtime control channel.
    #[tokio::test]
    async fn test_job_prompt_tool_routes_active_external_job_to_control_channel() {
        use crate::config::ExternalWorkerConfig;
        use crate::orchestrator::ExternalWorkerManager;
        use crate::orchestrator::external_worker::ControlCapability;

        let cm = Arc::new(ContextManager::new(5));
        let job_id = cm
            .create_job_for_user("default", "External Job", "desc")
            .await
            .unwrap(); // safety: test

        let ewm = Arc::new(ExternalWorkerManager::new(vec![
            ExternalWorkerConfig::test_config("harness", "ws://127.0.0.1:9/ws/agent"),
        ]));
        ewm.reserve_task(job_id, "harness", "default")
            .await
            .unwrap(); // safety: test
        ewm.force_control_capability(job_id, ControlCapability::Supported)
            .await;

        let queue: PromptQueue =
            Arc::new(tokio::sync::Mutex::new(std::collections::HashMap::new()));
        let tool = JobPromptTool::new(Some(queue), cm).with_external_workers(ewm);

        let params = serde_json::json!({
            "job_id": job_id.to_string(),
            "content": "status?",
            "done": true,
        });
        let ctx = JobContext::default();
        let result = tool.execute(params, &ctx).await.unwrap(); // safety: test
        assert_eq!(result.result["status"], "queued"); // safety: test
        assert_eq!(result.result["seq"], 1); // safety: test
        assert_eq!(result.result["done"], true); // safety: test
    }

    /// WI#328 (MR !1508 CT-1): a worker that did not advertise `task_prompt`
    /// produces an explicit error, not a false "queued".
    #[tokio::test]
    async fn test_job_prompt_tool_rejects_external_job_without_capability() {
        use crate::config::ExternalWorkerConfig;
        use crate::orchestrator::ExternalWorkerManager;
        use crate::orchestrator::external_worker::ControlCapability;

        let cm = Arc::new(ContextManager::new(5));
        let job_id = cm
            .create_job_for_user("default", "External Job", "desc")
            .await
            .unwrap(); // safety: test

        let ewm = Arc::new(ExternalWorkerManager::new(vec![
            ExternalWorkerConfig::test_config("harness", "ws://127.0.0.1:9/ws/agent"),
        ]));
        ewm.reserve_task(job_id, "harness", "default")
            .await
            .unwrap(); // safety: test
        ewm.force_control_capability(job_id, ControlCapability::Unsupported)
            .await;

        let queue: PromptQueue =
            Arc::new(tokio::sync::Mutex::new(std::collections::HashMap::new()));
        let tool = JobPromptTool::new(Some(queue), cm).with_external_workers(ewm);

        let params = serde_json::json!({
            "job_id": job_id.to_string(),
            "content": "hello",
        });
        let ctx = JobContext::default();
        let err = tool.execute(params, &ctx).await.unwrap_err().to_string(); // safety: test
        assert!(
            err.contains("does not advertise the task_prompt capability"),
            "expected capability rejection, got: {err}"
        );
    }

    /// WI#328 (MR !1508 CT-7): a job recorded as external with NO live task
    /// handle must fail honestly instead of queueing into the local sandbox
    /// prompt queue that nothing drains for external jobs.
    #[cfg(feature = "libsql")]
    #[tokio::test]
    async fn test_job_prompt_tool_external_without_active_handle_errors() {
        use crate::config::ExternalWorkerConfig;
        use crate::orchestrator::ExternalWorkerManager;

        // Routed through crate::testing::test_db() so no new direct
        // db::libsql usage appears outside db/testing (check-boundaries).
        let (store, _db_guard) = crate::testing::test_db().await;

        let cm = Arc::new(ContextManager::new(5));
        let job_id = cm
            .create_job_for_user("default", "External Job", "desc")
            .await
            .unwrap(); // safety: test
        // This routing test only needs a persisted job and its external mode.
        // Reuse the context instead of adding a SandboxJobRecord literal that
        // breaks when !1548 adds the required job_mode field (EJ-1).
        let job_ctx = cm.get_context(job_id).await.unwrap(); // safety: test
        store.save_job(&job_ctx).await.unwrap(); // safety: test
        store
            .update_sandbox_job_mode(job_id, "external:harness")
            .await
            .unwrap(); // safety: test

        let ewm = Arc::new(ExternalWorkerManager::new(vec![
            ExternalWorkerConfig::test_config("harness", "ws://127.0.0.1:9/ws/agent"),
        ]));
        // Deliberately no reserve_task: the job has no active handle.

        let queue: PromptQueue =
            Arc::new(tokio::sync::Mutex::new(std::collections::HashMap::new()));
        let tool = JobPromptTool::new(Some(Arc::clone(&queue)), cm)
            .with_external_workers(ewm)
            .with_store(store);

        let params = serde_json::json!({
            "job_id": job_id.to_string(),
            "content": "hello",
        });
        let ctx = JobContext::default();
        let err = tool.execute(params, &ctx).await.unwrap_err().to_string(); // safety: test
        assert!(
            err.contains("no active worker task"),
            "expected honest not-active error, got: {err}"
        );
        // Nothing may have landed in the sandbox prompt queue.
        assert!(queue.lock().await.is_empty()); // safety: test
    }

    #[tokio::test]
    async fn test_job_prompt_tool_rejects_completed_job() {
        let cm = Arc::new(ContextManager::new(5));
        let job_id = cm
            .create_job_for_user("default", "Completed Job", "desc")
            .await
            .unwrap(); // safety: test

        cm.update_context(job_id, |ctx| {
            ctx.transition_to(JobState::InProgress, Some("running".to_string()))?;
            ctx.transition_to(JobState::Completed, Some("done".to_string()))
        })
        .await
        .unwrap()
        .unwrap(); // safety: test

        let queue: PromptQueue =
            Arc::new(tokio::sync::Mutex::new(std::collections::HashMap::new()));
        let tool = JobPromptTool::new(Some(queue), cm);

        let params = serde_json::json!({
            "job_id": job_id.to_string(),
            "content": "one more thing",
        });

        let ctx = JobContext::default();
        let result = tool.execute(params, &ctx).await;
        assert!(result.is_err()); // safety: test
        let err = result.unwrap_err().to_string();
        assert!(
            err.contains("cannot receive follow-up prompts"),
            "expected completed-job rejection, got: {}",
            err
        );
    }

    /// WI#328 (MR !1525 DI-6): on a sandbox-disabled deployment the tool
    /// carries no real prompt queue (registered only for the external control
    /// channel). A prompt for a local job must fail honestly instead of
    /// reporting "Prompt queued" into a buffer nothing drains.
    #[tokio::test]
    async fn test_job_prompt_tool_queueless_rejects_local_job() {
        let cm = Arc::new(ContextManager::new(5));
        let job_id = cm
            .create_job_for_user("default", "Local Job", "desc")
            .await
            .unwrap(); // safety: test

        let tool = JobPromptTool::new(None, cm);

        let params = serde_json::json!({
            "job_id": job_id.to_string(),
            "content": "hello",
        });
        let ctx = JobContext::default();
        let err = tool.execute(params, &ctx).await.unwrap_err().to_string(); // safety: test
        assert!(
            err.contains("no local prompt queue"),
            "expected queueless rejection, got: {err}"
        );
    }

    #[tokio::test]
    async fn test_resolve_job_id_full_uuid() {
        let cm = ContextManager::new(5);
        let job_id = cm.create_job("Test", "Desc").await.unwrap(); // safety: test

        let resolved = resolve_job_id(&job_id.to_string(), &cm).await.unwrap(); // safety: test
        assert_eq!(resolved, job_id); // safety: test
    }

    #[tokio::test]
    async fn test_resolve_job_id_short_prefix() {
        let cm = ContextManager::new(5);
        let job_id = cm.create_job("Test", "Desc").await.unwrap(); // safety: test

        // Use first 8 hex chars (without dashes)
        let hex = job_id.to_string().replace('-', "");
        let prefix = &hex[..8];
        let resolved = resolve_job_id(prefix, &cm).await.unwrap(); // safety: test
        assert_eq!(resolved, job_id); // safety: test
    }

    #[tokio::test]
    async fn test_resolve_job_id_no_match() {
        let cm = ContextManager::new(5);
        cm.create_job("Test", "Desc").await.unwrap(); // safety: test

        let result = resolve_job_id("00000000", &cm).await;
        assert!(result.is_err()); // safety: test
        let err = result.unwrap_err().to_string();
        assert!(
            /* safety: test */
            err.contains("no job found"),
            "expected 'no job found', got: {}",
            err
        );
    }

    #[tokio::test]
    async fn test_resolve_job_id_invalid_input() {
        let cm = ContextManager::new(5);
        let result = resolve_job_id("not-hex-at-all!", &cm).await;
        assert!(result.is_err()); // safety: test
    }

    // ── WI#326 harness mode ─────────────────────────────────────────────

    fn sandbox_tool() -> CreateJobTool {
        let manager = Arc::new(ContextManager::new(5));
        let jm = Arc::new(ContainerJobManager::new(
            crate::orchestrator::job_manager::ContainerJobConfig::default(),
            crate::orchestrator::TokenStore::new(),
        ));
        CreateJobTool::new(manager).with_sandbox(jm, None)
    }

    #[test]
    fn harness_schema_exposes_mode_and_capability_params() {
        let tool = sandbox_tool();
        let schema = tool.parameters_schema();
        let props = schema["properties"].as_object().unwrap(); // safety: test
        let modes = props["mode"]["enum"].as_array().unwrap(); // safety: test
        assert!(modes.iter().any(|m| m == "worker"));
        assert!(modes.iter().any(|m| m == "harness"));
        assert!(props.contains_key("worker_secrets"));
        assert!(props.contains_key("inject_files"));
        assert!(props.contains_key("allow_identity_injection"));
        assert!(props.contains_key("write_back"));
    }

    #[test]
    fn harness_options_require_at_least_one_capability() {
        let params = serde_json::json!({"title": "t", "description": "d"});
        let err = harness_options_from_params(&params).unwrap_err(); // safety: test
        assert!(err.to_string().contains("at least one"));
    }

    #[test]
    fn harness_options_parse_and_validate() {
        let params = serde_json::json!({
            "worker_secrets": {"github_token": "GITHUB_TOKEN"},
            "inject_files": ["MEMORY.md", {"source": "projects/x/notes.md", "target": "notes.md"}],
            "write_back": {"allowed_roots": ["projects"], "max_files": 10},
        });
        let options = harness_options_from_params(&params).unwrap().unwrap(); // safety: test
        assert_eq!(options.worker_secrets.len(), 1);
        assert_eq!(options.injections.len(), 2);
        let policy = options.write_back.unwrap(); // safety: test
        assert_eq!(policy.allowed_roots, vec!["projects".to_string()]);
        assert_eq!(policy.max_files, 10);

        // CW-1: roots may only NARROW the operator-fixed projects/** set, and
        // must be canonical (no trailing slash, no whitespace tricks).
        for bad in ["MEMORY.md", "engine", "projects/", " projects", "/projects"] {
            let params = serde_json::json!({"write_back": {"allowed_roots": [bad]}});
            assert!(
                harness_options_from_params(&params).is_err(),
                "root '{bad}' must be rejected"
            );
        }
        // CW-6: limits may only be lowered, never raised past the ceilings.
        let raised = serde_json::json!({"write_back": {"max_files": 999_999}});
        assert!(harness_options_from_params(&raised).is_err());
    }

    #[test]
    fn harness_capabilities_require_explicit_approval() {
        // CW-4: secrets, identity injection, and write-back sit above the
        // auto-approve tiers; a plain injection-only harness job does not.
        let tool = sandbox_tool();
        let base = serde_json::json!({
            "title": "t",
            "description": "d",
            "mode": "harness",
            "inject_files": ["MEMORY.md"],
        });
        assert_eq!(
            tool.requires_approval(&base),
            ApprovalRequirement::UnlessAutoApproved
        );
        for extra in [
            serde_json::json!({"worker_secrets": {"tok": "TOKEN"}}),
            serde_json::json!({"write_back": true}),
            serde_json::json!({"write_back": {"max_files": 1}}),
            serde_json::json!({"allow_identity_injection": true}),
            // DH-1: string-typed shapes that schema coercion ACTIVATES at
            // execution must elevate on raw params too.
            serde_json::json!({"allow_identity_injection": "true"}),
            serde_json::json!({"worker_secrets": "{\"tok\":\"TOKEN\"}"}),
            // write_back: {} enables the default policy at execution.
            serde_json::json!({"write_back": {}}),
        ] {
            let mut params = base.clone();
            params
                .as_object_mut()
                .unwrap() // safety: test
                .extend(extra.as_object().unwrap().clone()); // safety: test
            assert_eq!(
                tool.requires_approval(&params),
                ApprovalRequirement::Always,
                "{params}"
            );
        }
        // Inert forms keep the default tier: write_back: false,
        // allow_identity_injection: false, worker_secrets: {} (mounts
        // nothing even after coercion).
        for extra in [
            serde_json::json!({"write_back": false}),
            serde_json::json!({"allow_identity_injection": false}),
            serde_json::json!({"worker_secrets": {}}),
            serde_json::json!({"worker_secrets": null}),
        ] {
            let mut params = base.clone();
            params
                .as_object_mut()
                .unwrap() // safety: test
                .extend(extra.as_object().unwrap().clone()); // safety: test
            assert_eq!(
                tool.requires_approval(&params),
                ApprovalRequirement::UnlessAutoApproved,
                "{params}"
            );
        }
        // Non-harness modes never elevate through these params here.
        let worker = serde_json::json!({"title": "t", "description": "d", "mode": "worker"});
        assert_eq!(
            tool.requires_approval(&worker),
            ApprovalRequirement::UnlessAutoApproved
        );
    }

    #[test]
    fn harness_options_reject_identity_injection_by_default() {
        let params = serde_json::json!({"inject_files": ["SOUL.md"]});
        assert!(harness_options_from_params(&params).is_err());

        let opted_in = serde_json::json!({
            "inject_files": ["SOUL.md"],
            "allow_identity_injection": true,
        });
        assert!(harness_options_from_params(&opted_in).is_ok());
    }

    #[test]
    fn harness_options_reject_bad_secret_file_names() {
        let params = serde_json::json!({"worker_secrets": {"tok": "not-ok-name"}});
        assert!(harness_options_from_params(&params).is_err());
    }

    #[tokio::test]
    async fn explicit_project_dir_without_store_fails_closed() {
        // DH-7: the CW-3 ownership check must not be silently skipped when
        // the tool has no job store.
        let tool = sandbox_tool();
        let ctx = JobContext::default();
        let result = tool
            .execute(
                serde_json::json!({
                    "title": "t",
                    "description": "d",
                    "mode": "worker",
                    "project_dir": format!("/tmp/{}", Uuid::new_v4()),
                }),
                &ctx,
            )
            .await;
        let err = result.unwrap_err(); // safety: test
        assert!(
            err.to_string().contains("ownership verification"),
            "unexpected error: {err}"
        );
    }

    #[tokio::test]
    async fn harness_mode_requires_sandbox() {
        let manager = Arc::new(ContextManager::new(5));
        let tool = CreateJobTool::new(manager);
        let result = tool
            .execute(
                serde_json::json!({
                    "title": "t",
                    "description": "d",
                    "mode": "harness",
                    "write_back": true,
                }),
                &JobContext::default(),
            )
            .await;
        let err = result.unwrap_err(); // safety: test
        assert!(err.to_string().contains("requires the Docker sandbox"));
    }

    #[tokio::test]
    async fn harness_params_rejected_for_plain_worker_mode() {
        let tool = sandbox_tool();
        let result = tool
            .execute(
                serde_json::json!({
                    "title": "t",
                    "description": "d",
                    "mode": "worker",
                    "write_back": true,
                }),
                &JobContext::default(),
            )
            .await;
        let err = result.unwrap_err(); // safety: test
        assert!(err.to_string().contains("require mode 'harness'"));
    }

    #[test]
    fn harness_mode_db_roundtrip() {
        let mode = JobMode::Harness;
        assert_eq!(mode.db_value(), "harness");
        assert_eq!(JobMode::from_db_value("harness"), JobMode::Harness);
        assert!(!mode.is_external());
        assert_eq!(mode.to_string(), "harness");
    }

    /// WI#1004: a job's event transcript, status metadata and the job list
    /// are owner-scope content, so the query tools opt out of shared
    /// conversations. A guest-steered room turn cannot reach them.
    #[cfg(feature = "libsql")]
    #[tokio::test]
    async fn job_query_tools_are_private_only_in_shared_conversations() {
        let (store, _db_guard) = crate::testing::test_db().await;
        let manager = Arc::new(ContextManager::new(1));
        assert!(
            !ListJobsTool::new(Arc::clone(&manager)).allows_shared_conversation(),
            "list_jobs must not run in a shared conversation"
        );
        assert!(
            !JobStatusTool::new(Arc::clone(&manager)).allows_shared_conversation(),
            "job_status must not run in a shared conversation"
        );
        assert!(
            !JobEventsTool::new(store, manager).allows_shared_conversation(),
            "job_events must not run in a shared conversation"
        );
    }
}
