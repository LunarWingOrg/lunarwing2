//! Self-repair for stuck jobs and broken tools.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use uuid::Uuid;

use crate::context::{ContextManager, JobState};
use crate::db::Database;
use crate::error::RepairError;
use crate::tools::{BuildRequirement, Language, SoftwareBuilder, SoftwareType, ToolRegistry};

/// A job that has been detected as stuck.
#[derive(Debug, Clone)]
pub struct StuckJob {
    pub job_id: Uuid,
    pub last_activity: DateTime<Utc>,
    pub stuck_duration: Duration,
    pub last_error: Option<String>,
    pub repair_attempts: u32,
    /// External worker running this job, when it is an `external:*` job
    /// (WI#475). Recovery never retries those, so messages must not claim it.
    pub external_worker: Option<String>,
}

/// A tool that has been detected as broken.
#[derive(Debug, Clone)]
pub struct BrokenTool {
    pub name: String,
    pub failure_count: u32,
    pub last_error: Option<String>,
    pub first_failure: DateTime<Utc>,
    pub last_failure: DateTime<Utc>,
    pub last_build_result: Option<serde_json::Value>,
    pub repair_attempts: u32,
}

/// Suppressed sweeps between terminal reminders for a broken tool (WI#1043).
///
/// A terminal tool alerts on its first sighting and then once every this many
/// suppressed sweeps (60 s default interval ≈ hourly) instead of going quiet
/// for the rest of the boot.
const TERMINAL_REMINDER_SWEEPS: u32 = 60;

/// Per-boot state for a broken tool whose repair is terminal (WI#1043).
#[derive(Debug, Clone, Copy)]
struct TerminalToolState {
    first_seen: DateTime<Utc>,
    /// Suppressed sweeps since the last alert.
    sweeps: u32,
}

/// Label a recorded tool-failure message for the terminal warnings, so an
/// operator can tell "repair me" from "don't bother" (WI#1266).
fn classify_last_error(tool_name: &str, last_error: Option<&str>) -> &'static str {
    match last_error {
        None => "unknown",
        Some(message) if crate::tools::is_autonomous_refusal_message(message, tool_name) => {
            "policy_refusal"
        }
        Some(_) => "execution_error",
    }
}

/// Outcome of splitting a broken-tool sweep into terminal and repairable sets.
struct TerminalSplit {
    /// Tools that still need a repair attempt.
    repairable: Vec<BrokenTool>,
    /// Every terminal tool on this sweep (used for the per-sweep summary).
    terminal: Vec<BrokenTool>,
    /// Terminal tools that must still reach `repair_broken_tool` once so the
    /// caller emits its single `ManualRequired` warning and owner broadcast.
    /// Empty for tools already announced earlier this boot.
    announce: Vec<BrokenTool>,
}

/// Result of a repair attempt.
#[derive(Debug)]
pub enum RepairResult {
    /// Repair was successful.
    Success { message: String },
    /// Repair failed but can be retried.
    Retry { message: String },
    /// Repair failed permanently.
    Failed { message: String },
    /// Manual intervention required.
    ManualRequired { message: String },
}

/// Trait for self-repair implementations.
#[async_trait]
pub trait SelfRepair: Send + Sync {
    /// Detect stuck jobs.
    async fn detect_stuck_jobs(&self) -> Vec<StuckJob>;

    /// Attempt to repair a stuck job.
    async fn repair_stuck_job(&self, job: &StuckJob) -> Result<RepairResult, RepairError>;

    /// Detect broken tools.
    async fn detect_broken_tools(&self) -> Vec<BrokenTool>;

    /// Attempt to repair a broken tool.
    async fn repair_broken_tool(&self, tool: &BrokenTool) -> Result<RepairResult, RepairError>;
}

/// Default self-repair implementation.
pub struct DefaultSelfRepair {
    context_manager: Arc<ContextManager>,
    /// Jobs in `InProgress` longer than this are treated as stuck.
    stuck_threshold: Duration,
    /// Idle threshold for jobs dispatched to an external worker (WI#475).
    ///
    /// External workers block on their own LLM calls (a kimi request observed
    /// at 508 s to first token) while their executor heartbeats. The worker
    /// owns a native per-attempt deadline (WI#477), so self-repair must not
    /// reuse the local-chat threshold for these jobs. `None` falls back to
    /// `stuck_threshold` (the pre-WI#475 behavior).
    external_stuck_threshold: Option<Duration>,
    max_repair_attempts: u32,
    store: Option<Arc<dyn Database>>,
    builder: Option<Arc<dyn SoftwareBuilder>>,
    tools: Option<Arc<ToolRegistry>>,
    /// Tools that already surfaced a terminal `ManualRequired` alert this
    /// boot. ManualRequired is terminal (work items #73/#76): log/alert once,
    /// then stop retrying instead of retrying every check interval. This
    /// covers both exhaustion (`repair_attempts >= max`) and outcomes that
    /// do not consume an attempt (e.g. builder disabled), which would
    /// otherwise loop forever (work item #76).
    /// Terminal tools seen this boot (WI#1043). WI#76 used a plain set that
    /// alerted exactly once, so after the single warning scrolled out of the
    /// log rotation nothing showed the tool was still wedged. Tracking a
    /// first-seen time and a suppressed-sweep count keeps the tool out of
    /// repair while re-escalating it periodically.
    manual_alerts: std::sync::Mutex<std::collections::HashSet<String>>,
    /// Terminal tool state for the current boot. `None` when terminal
    /// suppression has not been triggered yet (WI#1043).
    terminal_tools: std::sync::Mutex<Option<HashMap<String, TerminalToolState>>>,
    /// Jobs that already surfaced a terminal `ManualRequired` alert this boot
    /// (WI#475). Without this a job past the repair limit produced
    /// `Manual intervention needed: …` on every sweep forever.
    job_manual_alerts: std::sync::Mutex<std::collections::HashSet<Uuid>>,
}

impl DefaultSelfRepair {
    /// Create a new self-repair instance.
    pub fn new(
        context_manager: Arc<ContextManager>,
        stuck_threshold: Duration,
        max_repair_attempts: u32,
    ) -> Self {
        Self {
            context_manager,
            stuck_threshold,
            external_stuck_threshold: None,
            max_repair_attempts,
            store: None,
            builder: None,
            tools: None,
            manual_alerts: std::sync::Mutex::new(std::collections::HashSet::new()),
            terminal_tools: std::sync::Mutex::new(None),
            job_manual_alerts: std::sync::Mutex::new(std::collections::HashSet::new()),
        }
    }

    /// Set the idle threshold applied to `external:*` jobs (WI#475).
    pub fn with_external_stuck_threshold(mut self, threshold: Duration) -> Self {
        self.external_stuck_threshold = Some(threshold);
        self
    }

    /// Add a Store for tool failure tracking.
    pub fn with_store(mut self, store: Arc<dyn Database>) -> Self {
        self.store = Some(store);
        self
    }

    /// Add a Builder and ToolRegistry for automatic tool repair.
    pub fn with_builder(
        mut self,
        builder: Arc<dyn SoftwareBuilder>,
        tools: Arc<ToolRegistry>,
    ) -> Self {
        self.builder = Some(builder);
        self.tools = Some(tools);
        self
    }

    /// Split out tools in a terminal repair state.
    ///
    /// ManualRequired is terminal (work items #73/#76): a terminal tool is
    /// kept out of the repair loop so it is not rebuilt every check interval.
    /// A tool is terminal when its attempts are exhausted OR when a repair
    /// already returned `ManualRequired` this boot without consuming an
    /// attempt (e.g. builder disabled — see `note_manual_required`).
    ///
    /// Returns the tools the caller should still hand to `repair_broken_tool`,
    /// plus the terminal tools suppressed on this sweep. A terminal tool that
    /// is seen for the first time this boot is announced once so the owner
    /// gets a notification (WI#76). Suppression must not then go silent
    /// (WI#1043): every suppressed sweep is logged at `debug!` by the caller
    /// and a reminder fires at `warn!` every `TERMINAL_REMINDER_SWEEPS`.
    ///
    /// A tool absent from the sweep is no longer broken (a successful
    /// execution re-armed its counters), so both layers of per-boot
    /// bookkeeping are forgotten for it: the next threshold crossing is a
    /// new incident that is announced and repaired afresh (WI#1063).
    fn filter_terminal_tools(&self, tools: Vec<BrokenTool>) -> TerminalSplit {
        let mut repairable = Vec::with_capacity(tools.len());
        let mut terminal = Vec::new();
        let mut announce = Vec::new();
        let broken: HashSet<String> = tools.iter().map(|tool| tool.name.clone()).collect();
        let mut rearmed = HashSet::new();

        {
            let mut alerts = self
                .manual_alerts
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            for tool in tools {
                let exhausted = tool.repair_attempts >= self.max_repair_attempts;
                if alerts.contains(&tool.name) {
                    // A suppressed short-circuit tool always has the attempt
                    // it charged recorded, so a still-alerted tool back at
                    // zero was re-armed by a successful execution: new
                    // incident (WI#1063). Treat it exactly like a fresh tool
                    // — no suppression entry, so a later cap crossing
                    // announces afresh.
                    if !exhausted && tool.repair_attempts == 0 {
                        alerts.remove(&tool.name);
                        rearmed.insert(tool.name.clone());
                        repairable.push(tool);
                        continue;
                    }
                    // Same incident as the earlier alert: stay suppressed.
                    terminal.push(tool);
                    continue;
                }
                if !exhausted {
                    repairable.push(tool);
                    continue;
                }
                alerts.insert(tool.name.clone());
                // Only a counter-terminal tool that never alerted this boot
                // still needs one dispatch: the caller warns and notifies the
                // owner on `ManualRequired`.
                announce.push(tool.clone());
                terminal.push(tool);
            }
            // Forget tools that stopped being broken: the re-armed tool is a
            // new incident, not this boot's suppressed one.
            alerts.retain(|name| broken.contains(name));
        }

        let split = TerminalSplit {
            repairable,
            terminal,
            announce,
        };

        let mut states = self
            .terminal_tools
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let now = Utc::now();
        // Same prune for the reminder state, BEFORE the empty-terminal early
        // return below: the recovery sweep is exactly the one where no tool
        // is terminal, so pruning after the return would never run (WI#1063).
        // A re-armed tool is dropped too, even when it is already broken
        // again, so its next incident warns as a first sighting.
        if let Some(states) = states.as_mut() {
            states.retain(|name, _| broken.contains(name) && !rearmed.contains(name));
        }
        if split.terminal.is_empty() {
            return split;
        }

        let states = states.get_or_insert_with(HashMap::new);

        let mut first_warnings = Vec::new();
        let mut reminders = Vec::new();
        for tool in &split.terminal {
            match states.get_mut(&tool.name) {
                // First sighting this boot always warns, with full context.
                None => {
                    states.insert(
                        tool.name.clone(),
                        TerminalToolState {
                            first_seen: now,
                            sweeps: 0,
                        },
                    );
                    first_warnings.push(tool.name.clone());
                }
                // Already warned: count suppressed sweeps, re-warn periodically.
                Some(state) => {
                    state.sweeps = state.sweeps.saturating_add(1);
                    if state.sweeps >= TERMINAL_REMINDER_SWEEPS {
                        state.sweeps = 0;
                        reminders.push(tool.name.clone());
                    }
                }
            }
        }

        self.warn_terminal(&split.terminal, states, &first_warnings, &reminders, now);

        split
    }

    /// Emit the terminal warnings gathered by `filter_terminal_tools`.
    ///
    /// `first_warnings` are tools seen for the first time this boot;
    /// `reminders` are tools whose quiet period elapsed. Both carry the tool
    /// name and enough context to act on without querying the DB.
    fn warn_terminal(
        &self,
        terminal: &[BrokenTool],
        states: &HashMap<String, TerminalToolState>,
        first_warnings: &[String],
        reminders: &[String],
        now: DateTime<Utc>,
    ) {
        for name in first_warnings {
            let Some(tool) = terminal.iter().find(|tool| &tool.name == name) else {
                continue;
            };
            let first_seen = states
                .get(name)
                .map(|state| state.first_seen)
                .unwrap_or(now);
            tracing::warn!(
                tool = %tool.name,
                repair_attempts = tool.repair_attempts,
                max_repair_attempts = self.max_repair_attempts,
                failure_count = tool.failure_count,
                terminal_for_secs = now.signed_duration_since(first_seen).num_seconds(),
                last_error_class = classify_last_error(&tool.name, tool.last_error.as_deref()),
                last_error = tool.last_error.as_deref().unwrap_or("unknown"),
                "Tool repair is terminal; manual intervention required \
                 (suppressing repair until operator action or restart)"
            );
        }

        for name in reminders {
            let Some(tool) = terminal.iter().find(|tool| &tool.name == name) else {
                continue;
            };
            let first_seen = states
                .get(name)
                .map(|state| state.first_seen)
                .unwrap_or(now);
            tracing::warn!(
                tool = %tool.name,
                repair_attempts = tool.repair_attempts,
                max_repair_attempts = self.max_repair_attempts,
                failure_count = tool.failure_count,
                suppressed_sweeps = TERMINAL_REMINDER_SWEEPS,
                terminal_for_secs = now.signed_duration_since(first_seen).num_seconds(),
                last_error_class = classify_last_error(&tool.name, tool.last_error.as_deref()),
                last_error = tool.last_error.as_deref().unwrap_or("unknown"),
                "Tool repair is still terminal after {TERMINAL_REMINDER_SWEEPS} \
                 suppressed sweeps; manual intervention required"
            );
        }
    }

    /// Keep rows whose latest recorded failure is a policy refusal for that
    /// same tool out of the repair sweep (WI#1266).
    ///
    /// A refusal is raised before the tool runs, so the row is not evidence
    /// that the tool is broken. Refusals are no longer recorded, but rows
    /// written before that fix would otherwise stay eligible for a WASM
    /// rebuild that can never succeed — and keep the hourly terminal warning
    /// naming a healthy tool.
    ///
    /// Recognition is anchored on the outer failure class *and* the tool name,
    /// so an execution error that merely quotes another tool's refusal is never
    /// skipped. The row itself is left untouched: `tool_failures` keeps only
    /// the last error and a count, so a refusal recorded last cannot be told
    /// apart from genuine failures recorded before it, and clearing the row
    /// would discard those. Skipping preserves every real incident; the next
    /// genuine failure makes the row eligible again.
    fn skip_policy_refusal_rows(&self, tools: Vec<BrokenTool>) -> Vec<BrokenTool> {
        tools
            .into_iter()
            .filter(|tool| {
                let refusal = tool.last_error.as_deref().is_some_and(|message| {
                    crate::tools::is_autonomous_refusal_message(message, &tool.name)
                });
                if refusal {
                    tracing::info!(
                        tool = %tool.name,
                        failure_count = tool.failure_count,
                        "Skipping repair: last recorded failure is a policy refusal, \
                         not an execution fault"
                    );
                }
                !refusal
            })
            .collect()
    }

    /// Record a terminal `ManualRequired` outcome for a tool this boot
    /// (work item #76). Outcomes that do not consume a repair attempt —
    /// builder/store unavailable — would otherwise be retried every check
    /// interval forever, because `filter_terminal_tools` keys terminal
    /// state on the attempt counter. Marking here makes every
    /// `ManualRequired` terminal per boot regardless of cause.
    fn note_manual_required(&self, tool_name: &str) {
        let mut alerts = self
            .manual_alerts
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        alerts.insert(tool_name.to_string());
    }

    /// Charge one repair attempt for a `ManualRequired` outcome that bailed
    /// before reaching the build (WI#1043).
    ///
    /// These paths used to leave `repair_attempts` at 0, so the counter never
    /// reached the cap, `reset_tool_repair_attempts` (which only touches rows
    /// above 0) could never clear it, and the fact a repair had been spent
    /// was lost on restart. The in-memory terminal set still governs
    /// suppression this boot; this only makes the persisted counter truthful.
    async fn consume_repair_attempt(&self, tool_name: &str) {
        let Some(ref store) = self.store else {
            return;
        };
        if let Err(e) = store.increment_repair_attempts(tool_name).await {
            tracing::warn!(
                tool = %tool_name,
                "Failed to record repair attempt for terminal tool: {}",
                e
            );
        }
    }

    /// Record a terminal `ManualRequired` outcome for a stuck job this boot
    /// (WI#475). Returns `true` only on the first call for a job, so the
    /// caller emits the manual-intervention warning once instead of every
    /// sweep.
    fn note_job_manual_required(&self, job_id: Uuid) -> bool {
        let mut alerts = self
            .job_manual_alerts
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        alerts.insert(job_id)
    }
}

#[async_trait]
impl SelfRepair for DefaultSelfRepair {
    async fn detect_stuck_jobs(&self) -> Vec<StuckJob> {
        let stuck_ids = self
            .context_manager
            .find_stuck_jobs_with_thresholds(
                Some(self.stuck_threshold),
                self.external_stuck_threshold,
            )
            .await;
        let already_alerted = {
            let alerts = self
                .job_manual_alerts
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            alerts.clone()
        };
        let mut stuck_jobs = Vec::new();

        for job_id in stuck_ids {
            // WI#475: a job whose terminal manual-intervention alert already
            // went out this boot is not re-detected, so the warning cannot
            // repeat every sweep.
            if already_alerted.contains(&job_id) {
                continue;
            }
            if let Ok(ctx) = self.context_manager.get_context(job_id).await
                && matches!(ctx.state, JobState::Stuck | JobState::InProgress)
            {
                // WI#325: cron tick jobs carry their own heartbeat watchdog in
                // the cron supervisor (default 900s, well above the self-repair
                // stuck threshold). Repairing them here would double-cancel the
                // tick and spam the owner with "Job ... was stuck" notices for a
                // recovery the supervisor is already performing.
                if ctx.metadata.get("cron_mode") == Some(&serde_json::Value::Bool(true)) {
                    continue;
                }
                // InProgress jobs detected by threshold need to be transitioned
                // to Stuck before they can be repaired (attempt_recovery requires
                // Stuck state). These jobs already passed the threshold check in
                // find_stuck_jobs_with_threshold, so skip the duration filter below.
                let just_transitioned = ctx.state == JobState::InProgress;
                if just_transitioned {
                    let reason = "exceeded stuck_threshold";
                    let transition = self
                        .context_manager
                        .update_context(job_id, |ctx| ctx.mark_stuck(reason))
                        .await;
                    match transition {
                        Ok(Ok(())) => {}
                        Ok(Err(e)) => {
                            tracing::warn!(
                                job = %job_id,
                                "Failed to mark InProgress job as Stuck: {}",
                                e
                            );
                            continue;
                        }
                        Err(e) => {
                            tracing::warn!(
                                job = %job_id,
                                "Failed to transition InProgress job to Stuck: {}",
                                e
                            );
                            continue;
                        }
                    }
                }

                // Re-fetch context after potential InProgress->Stuck transition
                // so that stuck_since picks up the new transition timestamp.
                let ctx = match self.context_manager.get_context(job_id).await {
                    Ok(c) => c,
                    Err(_) => continue,
                };

                // Use the timestamp of the most recent Stuck transition, not started_at.
                // A job that ran for hours before becoming stuck should not immediately
                // exceed the threshold — we measure from when it actually became stuck.
                let stuck_since = ctx
                    .transitions
                    .iter()
                    .rev()
                    .find(|t| t.to == JobState::Stuck)
                    .map(|t| t.timestamp);

                let stuck_duration = stuck_since
                    .map(|ts| {
                        let duration = Utc::now().signed_duration_since(ts);
                        Duration::from_secs(duration.num_seconds().max(0) as u64)
                    })
                    .unwrap_or_default();

                // Only report already-Stuck jobs that have been stuck long enough.
                // Jobs just transitioned from InProgress skip this check — they
                // were already vetted by find_stuck_jobs_with_thresholds.
                let threshold = if ctx.is_external_worker_job() {
                    self.external_stuck_threshold
                        .unwrap_or(self.stuck_threshold)
                } else {
                    self.stuck_threshold
                };
                if !just_transitioned && stuck_duration < threshold {
                    continue;
                }

                stuck_jobs.push(StuckJob {
                    job_id,
                    last_activity: stuck_since.unwrap_or(ctx.created_at),
                    stuck_duration,
                    last_error: None,
                    repair_attempts: ctx.repair_attempts,
                    external_worker: ctx.external_worker.clone(),
                });
            }
        }

        stuck_jobs
    }

    async fn repair_stuck_job(&self, job: &StuckJob) -> Result<RepairResult, RepairError> {
        // WI#475: the daemon cannot retry or restart an external task. Leave
        // the job Stuck and ask for intervention once instead of performing a
        // no-op Stuck -> InProgress flip that is detected again next sweep.
        if let Some(worker) = job.external_worker.as_deref() {
            if !self.note_job_manual_required(job.job_id) {
                return Ok(RepairResult::Retry {
                    message: format!(
                        "Job {} remains stuck; manual alert already sent",
                        job.job_id
                    ),
                });
            }
            return Ok(RepairResult::ManualRequired {
                message: format!(
                    "Job {job_id} exceeded the idle threshold for external worker '{worker}'; \
                     the daemon cannot retry external tasks, so investigate or cancel the job",
                    job_id = job.job_id
                ),
            });
        }

        // WI#475: a local job past the repair limit also alerts only once.
        if job.repair_attempts >= self.max_repair_attempts {
            if !self.note_job_manual_required(job.job_id) {
                return Ok(RepairResult::Retry {
                    message: format!(
                        "Job {} remains stuck; manual alert already sent",
                        job.job_id
                    ),
                });
            }
            return Ok(RepairResult::ManualRequired {
                message: format!(
                    "Job {} has exceeded maximum repair attempts ({})",
                    job.job_id, self.max_repair_attempts
                ),
            });
        }

        // Try to recover the job.
        // If the job is still InProgress (detected via stuck_threshold), transition
        // it to Stuck first so that attempt_recovery() can move it back to InProgress.
        let result = self
            .context_manager
            .update_context(job.job_id, |ctx| {
                if ctx.state == JobState::InProgress {
                    ctx.transition_to(JobState::Stuck, Some("exceeded stuck_threshold".into()))?;
                }
                ctx.attempt_recovery()
            })
            .await;

        match result {
            Ok(Ok(())) => {
                tracing::info!("Successfully recovered job {}", job.job_id);
                Ok(RepairResult::Success {
                    message: format!("Job {} recovered and will be retried", job.job_id),
                })
            }
            Ok(Err(e)) => {
                tracing::warn!("Failed to recover job {}: {}", job.job_id, e);
                Ok(RepairResult::Retry {
                    message: format!("Recovery attempt failed: {}", e),
                })
            }
            Err(e) => Err(RepairError::Failed {
                target_type: "job".to_string(),
                target_id: job.job_id,
                reason: e.to_string(),
            }),
        }
    }

    async fn detect_broken_tools(&self) -> Vec<BrokenTool> {
        let Some(ref store) = self.store else {
            return vec![];
        };

        // Threshold: 5 failures before considering a tool broken
        match store.get_broken_tools(5).await {
            Ok(tools) => {
                let tools = self.skip_policy_refusal_rows(tools);
                // Count only tools actually about to be repaired; a terminal
                // tool is reported separately instead of inflating the
                // "needing repair" count every sweep (WI#1043).
                let split = self.filter_terminal_tools(tools);
                if !split.repairable.is_empty() {
                    let names: Vec<&str> = split
                        .repairable
                        .iter()
                        .map(|tool| tool.name.as_str())
                        .collect();
                    tracing::info!(
                        tools = ?names,
                        "Detected {} broken tools needing repair",
                        split.repairable.len()
                    );
                }
                let suppressed = split.terminal.len() - split.announce.len();
                if suppressed > 0 {
                    let names: Vec<&str> = split
                        .terminal
                        .iter()
                        .filter(|tool| {
                            !split
                                .announce
                                .iter()
                                .any(|announced| announced.name == tool.name)
                        })
                        .map(|tool| tool.name.as_str())
                        .collect();
                    tracing::debug!(
                        tools = ?names,
                        "{suppressed} broken tools are terminal; repair suppressed this sweep"
                    );
                }
                let mut detected = split.repairable;
                detected.extend(split.announce);
                detected
            }
            Err(e) => {
                tracing::warn!("Failed to detect broken tools: {}", e);
                vec![]
            }
        }
    }

    async fn repair_broken_tool(&self, tool: &BrokenTool) -> Result<RepairResult, RepairError> {
        let Some(ref builder) = self.builder else {
            self.note_manual_required(&tool.name);
            self.consume_repair_attempt(&tool.name).await;
            return Ok(RepairResult::ManualRequired {
                message: format!("Builder not available for repairing tool '{}'", tool.name),
            });
        };

        let Some(ref store) = self.store else {
            self.note_manual_required(&tool.name);
            self.consume_repair_attempt(&tool.name).await;
            return Ok(RepairResult::ManualRequired {
                message: "Store not available for tracking repair".to_string(),
            });
        };

        // Check repair attempt limit
        if tool.repair_attempts >= self.max_repair_attempts {
            self.note_manual_required(&tool.name);
            return Ok(RepairResult::ManualRequired {
                message: format!(
                    "Tool '{}' exceeded max repair attempts ({})",
                    tool.name, self.max_repair_attempts
                ),
            });
        }

        // Self-verify before burning a repair cycle (work item #73): a
        // builtin Rust tool ships inside the daemon binary, so a WASM
        // rebuild can never "repair" it — the recorded failures were
        // runtime/parameter errors, not a missing artifact. When the tool
        // is registered and loadable, clear its broken flag instead of
        // rebuilding (memory_read was flagged broken while fully functional).
        if let Some(ref tools) = self.tools
            && let Some(registered) = tools.get(&tool.name).await
            && !registered.is_wasm_tool()
        {
            if let Err(e) = store.mark_tool_repaired(&tool.name).await {
                tracing::warn!("Failed to clear broken flag for builtin tool: {}", e);
            }
            return Ok(RepairResult::Success {
                message: format!(
                    "Tool '{}' is a registered builtin (not rebuildable); broken flag cleared",
                    tool.name
                ),
            });
        }

        tracing::info!(
            "Attempting to repair tool '{}' (attempt {})",
            tool.name,
            tool.repair_attempts + 1
        );

        // Increment repair attempts
        if let Err(e) = store.increment_repair_attempts(&tool.name).await {
            tracing::warn!("Failed to increment repair attempts: {}", e);
        }

        // Create BuildRequirement for repair
        let requirement = BuildRequirement {
            name: tool.name.clone(),
            description: format!(
                "Repair broken WASM tool.\n\n\
                 Tool name: {}\n\
                 Previous error: {}\n\
                 Failure count: {}\n\n\
                 Analyze the error, fix the implementation, and rebuild.",
                tool.name,
                tool.last_error.as_deref().unwrap_or("Unknown error"),
                tool.failure_count
            ),
            software_type: SoftwareType::WasmTool,
            language: Language::Rust,
            input_spec: None,
            output_spec: None,
            dependencies: vec![],
            capabilities: vec!["http".to_string(), "workspace".to_string()],
        };

        // Attempt to build/repair
        match builder.build(&requirement).await {
            Ok(result) if result.success => {
                tracing::info!(
                    "Successfully rebuilt tool '{}' after {} iterations",
                    tool.name,
                    result.iterations
                );

                // Mark as repaired in database
                if let Err(e) = store.mark_tool_repaired(&tool.name).await {
                    tracing::warn!("Failed to mark tool as repaired: {}", e);
                }

                if result.registered {
                    tracing::info!("Repaired tool '{}' auto-registered by builder", tool.name);
                }

                Ok(RepairResult::Success {
                    message: format!(
                        "Tool '{}' repaired successfully after {} iterations",
                        tool.name, result.iterations
                    ),
                })
            }
            Ok(result) => {
                // Build completed but failed
                tracing::warn!(
                    "Repair build for '{}' completed but failed: {:?}",
                    tool.name,
                    result.error
                );
                Ok(RepairResult::Retry {
                    message: format!(
                        "Repair attempt {} for '{}' failed: {}",
                        tool.repair_attempts + 1,
                        tool.name,
                        result.error.unwrap_or_else(|| "Unknown error".to_string())
                    ),
                })
            }
            Err(e) => {
                tracing::error!("Repair build for '{}' errored: {}", tool.name, e);
                Ok(RepairResult::Retry {
                    message: format!("Repair build error: {}", e),
                })
            }
        }
    }
}

/// Background repair task that periodically checks for and repairs issues.
pub struct RepairTask {
    repair: Arc<dyn SelfRepair>,
    check_interval: Duration,
}

impl RepairTask {
    /// Create a new repair task.
    pub fn new(repair: Arc<dyn SelfRepair>, check_interval: Duration) -> Self {
        Self {
            repair,
            check_interval,
        }
    }

    /// Run the repair task.
    pub async fn run(&self) {
        loop {
            tokio::time::sleep(self.check_interval).await;

            // Check for stuck jobs
            let stuck_jobs = self.repair.detect_stuck_jobs().await;
            for job in stuck_jobs {
                match self.repair.repair_stuck_job(&job).await {
                    Ok(RepairResult::Success { message }) => {
                        tracing::info!(job = %job.job_id, status = "success", "Stuck job repair completed: {}", message);
                    }
                    Ok(RepairResult::Retry { message }) => {
                        tracing::debug!(job = %job.job_id, status = "retry", "Stuck job repair needs retry: {}", message);
                    }
                    Ok(RepairResult::Failed { message }) => {
                        tracing::error!(job = %job.job_id, status = "failed", "Stuck job repair failed: {}", message);
                    }
                    Ok(RepairResult::ManualRequired { message }) => {
                        tracing::warn!(job = %job.job_id, status = "manual", "Stuck job repair requires manual intervention: {}", message);
                    }
                    Err(e) => {
                        tracing::error!(job = %job.job_id, "Stuck job repair error: {}", e);
                    }
                }
            }

            // Check for broken tools
            let broken_tools = self.repair.detect_broken_tools().await;
            for tool in broken_tools {
                match self.repair.repair_broken_tool(&tool).await {
                    Ok(result) => {
                        tracing::debug!(tool = %tool.name, status = "completed", "Tool repair completed: {:?}", result);
                    }
                    Err(e) => {
                        tracing::error!(tool = %tool.name, "Tool repair error: {}", e);
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_repair_result_variants() {
        let success = RepairResult::Success {
            message: "OK".to_string(),
        };
        assert!(matches!(success, RepairResult::Success { .. }));

        let manual = RepairResult::ManualRequired {
            message: "Help needed".to_string(),
        };
        assert!(matches!(manual, RepairResult::ManualRequired { .. }));
    }

    // === QA Plan - Self-repair stuck job tests ===

    #[tokio::test]
    async fn detect_no_stuck_jobs_when_all_healthy() {
        let cm = Arc::new(ContextManager::new(10));

        // Create a job and leave it Pending (not stuck).
        cm.create_job("Job 1", "desc").await.unwrap();

        let repair = DefaultSelfRepair::new(cm, Duration::from_secs(60), 3);
        let stuck = repair.detect_stuck_jobs().await;
        assert!(stuck.is_empty());
    }

    #[tokio::test]
    async fn detect_stuck_job_finds_stuck_state() {
        let cm = Arc::new(ContextManager::new(10));
        let job_id = cm.create_job("Stuck job", "desc").await.unwrap();

        // Transition to InProgress, then to Stuck.
        cm.update_context(job_id, |ctx| ctx.transition_to(JobState::InProgress, None))
            .await
            .unwrap()
            .unwrap();
        cm.update_context(job_id, |ctx| {
            ctx.transition_to(JobState::Stuck, Some("timed out".to_string()))
        })
        .await
        .unwrap()
        .unwrap();

        // Use zero threshold so the just-stuck job is detected immediately.
        let repair = DefaultSelfRepair::new(cm, Duration::from_secs(0), 3);
        let stuck = repair.detect_stuck_jobs().await;
        assert_eq!(stuck.len(), 1);
        assert_eq!(stuck[0].job_id, job_id);
    }

    /// WI#325: cron tick jobs are supervised by the cron mission supervisor's
    /// own heartbeat watchdog; self-repair must leave them alone.
    #[tokio::test]
    async fn detect_stuck_jobs_skips_cron_mode_jobs() {
        let cm = Arc::new(ContextManager::new(10));
        let cron_job = cm.create_job("Cron tick", "desc").await.unwrap();
        let normal_job = cm.create_job("Normal job", "desc").await.unwrap();

        for (job_id, cron_mode) in [(cron_job, true), (normal_job, false)] {
            cm.update_context(job_id, |ctx| ctx.transition_to(JobState::InProgress, None))
                .await
                .unwrap()
                .unwrap();
            if cron_mode {
                let _ = cm
                    .update_context(job_id, |ctx| {
                        ctx.metadata = serde_json::json!({"cron_mode": true});
                        Ok::<(), String>(())
                    })
                    .await;
            }
            cm.update_context(job_id, |ctx| {
                ctx.transition_to(JobState::Stuck, Some("idle".to_string()))
            })
            .await
            .unwrap()
            .unwrap();
        }

        let repair = DefaultSelfRepair::new(cm, Duration::from_secs(0), 3);
        let stuck = repair.detect_stuck_jobs().await;
        assert_eq!(stuck.len(), 1);
        assert_eq!(stuck[0].job_id, normal_job);
    }

    #[tokio::test]
    async fn repair_stuck_job_succeeds_within_limit() {
        let cm = Arc::new(ContextManager::new(10));
        let job_id = cm.create_job("Repairable", "desc").await.unwrap();

        // Move to InProgress -> Stuck.
        cm.update_context(job_id, |ctx| ctx.transition_to(JobState::InProgress, None))
            .await
            .unwrap()
            .unwrap();
        cm.update_context(job_id, |ctx| ctx.transition_to(JobState::Stuck, None))
            .await
            .unwrap()
            .unwrap();

        let repair = DefaultSelfRepair::new(Arc::clone(&cm), Duration::from_secs(60), 3);

        let stuck_job = StuckJob {
            job_id,
            last_activity: Utc::now(),
            stuck_duration: Duration::from_secs(120),
            last_error: None,
            repair_attempts: 0,
            external_worker: None,
        };

        let result = repair.repair_stuck_job(&stuck_job).await.unwrap();
        assert!(
            matches!(result, RepairResult::Success { .. }),
            "Expected Success, got: {:?}",
            result
        );

        // Job should be back to InProgress after recovery.
        let ctx = cm.get_context(job_id).await.unwrap();
        assert_eq!(ctx.state, JobState::InProgress);
    }

    #[tokio::test]
    async fn repair_stuck_job_returns_manual_when_limit_exceeded() {
        let cm = Arc::new(ContextManager::new(10));
        let job_id = cm.create_job("Unrepairable", "desc").await.unwrap();

        let repair = DefaultSelfRepair::new(cm, Duration::from_secs(60), 2);

        let stuck_job = StuckJob {
            job_id,
            last_activity: Utc::now(),
            stuck_duration: Duration::from_secs(300),
            last_error: Some("persistent failure".to_string()),
            repair_attempts: 2, // == max
            external_worker: None,
        };

        let result = repair.repair_stuck_job(&stuck_job).await.unwrap();
        assert!(
            matches!(result, RepairResult::ManualRequired { .. }),
            "Expected ManualRequired, got: {:?}",
            result
        );
    }

    /// WI#475: a job past the repair limit surfaces the manual-intervention
    /// warning exactly once per boot, then a `Retry` (suppressed alert) on
    /// later sweeps.
    #[tokio::test]
    async fn repair_stuck_job_manual_warning_emitted_once() {
        let cm = Arc::new(ContextManager::new(10));
        let job_id = cm.create_job("Unrepairable", "desc").await.unwrap();
        let repair = DefaultSelfRepair::new(cm, Duration::from_secs(60), 2);

        let stuck_job = StuckJob {
            job_id,
            last_activity: Utc::now(),
            stuck_duration: Duration::from_secs(300),
            last_error: Some("persistent failure".to_string()),
            repair_attempts: 2, // == max
            external_worker: None,
        };

        let first = repair.repair_stuck_job(&stuck_job).await.unwrap();
        assert!(
            matches!(first, RepairResult::ManualRequired { .. }),
            "first sweep: Expected ManualRequired, got: {first:?}"
        );
        let second = repair.repair_stuck_job(&stuck_job).await.unwrap();
        assert!(
            matches!(second, RepairResult::Retry { .. }),
            "second sweep: Expected Retry (alert suppressed), got: {second:?}"
        );
    }

    /// WI#475: an external job names the worker and explains that the daemon
    /// cannot retry it, even before the local repair-attempt limit.
    #[tokio::test]
    async fn repair_stuck_external_job_message_is_truthful() {
        let cm = Arc::new(ContextManager::new(10));
        let job_id = cm.create_job("External wedged", "desc").await.unwrap();
        let repair = DefaultSelfRepair::new(cm, Duration::from_secs(60), 2);

        let stuck_job = StuckJob {
            job_id,
            last_activity: Utc::now(),
            stuck_duration: Duration::from_secs(2000),
            last_error: None,
            repair_attempts: 0,
            external_worker: Some("kimi".to_string()),
        };

        let result = repair.repair_stuck_job(&stuck_job).await.unwrap();
        match result {
            RepairResult::ManualRequired { message } => {
                assert!(
                    message.contains("kimi"),
                    "message names the worker: {message}"
                );
                assert!(message.contains("cannot retry external tasks"));
                assert!(!message.contains("idle baseline reset"));
            }
            other => panic!("Expected ManualRequired, got: {other:?}"),
        }
    }

    /// WI#475 PS-1: external repair is a one-time manual outcome, not a no-op
    /// state flip. Repeated sweeps never claim recovery or consume attempts.
    #[tokio::test]
    async fn external_stuck_job_stays_stuck_and_alerts_once_across_sweeps() {
        let cm = Arc::new(ContextManager::new(10));
        let job_id = cm.create_job("External recoverable", "desc").await.unwrap();
        cm.update_context(job_id, |ctx| ctx.transition_to(JobState::InProgress, None))
            .await
            .unwrap()
            .unwrap();
        cm.update_context(job_id, |ctx| {
            ctx.external_worker = Some("pebble".to_string());
            ctx.started_at = Some(Utc::now() - chrono::Duration::seconds(2000));
        })
        .await
        .unwrap();

        let repair = DefaultSelfRepair::new(Arc::clone(&cm), Duration::from_secs(0), 3)
            .with_external_stuck_threshold(Duration::from_secs(0));
        let mut manual_alerts = 0;

        for _ in 0..5 {
            let detected = repair.detect_stuck_jobs().await;
            for job in detected {
                let result = repair.repair_stuck_job(&job).await.unwrap();
                if matches!(result, RepairResult::ManualRequired { .. }) {
                    manual_alerts += 1;
                }
            }
            let ctx = cm.get_context(job_id).await.unwrap();
            assert_eq!(ctx.state, JobState::Stuck);
            assert_eq!(ctx.repair_attempts, 0);
        }

        assert_eq!(manual_alerts, 1, "only the first sweep may alert");
    }

    /// WI#475: once the manual alert went out, `detect_stuck_jobs` no longer
    /// re-reports the job (no repeated notification on every sweep).
    #[tokio::test]
    async fn detect_skips_job_after_manual_alert() {
        let cm = Arc::new(ContextManager::new(10));
        let job_id = cm.create_job("Unrepairable", "desc").await.unwrap();
        cm.update_context(job_id, |ctx| ctx.transition_to(JobState::InProgress, None))
            .await
            .unwrap()
            .unwrap();
        cm.update_context(job_id, |ctx| {
            ctx.repair_attempts = 3;
            ctx.transition_to(JobState::Stuck, None)
        })
        .await
        .unwrap()
        .unwrap();

        let repair = DefaultSelfRepair::new(cm, Duration::from_secs(0), 2);
        let first = repair.detect_stuck_jobs().await;
        assert_eq!(first.len(), 1);
        let _ = repair.repair_stuck_job(&first[0]).await.unwrap();
        let second = repair.detect_stuck_jobs().await;
        assert!(
            second.is_empty(),
            "alerted job must not be re-detected: {second:?}"
        );
    }

    #[tokio::test]
    async fn detect_and_repair_in_progress_job_via_threshold() {
        let cm = Arc::new(ContextManager::new(10));
        let job_id = cm.create_job("Long running", "desc").await.unwrap();

        // Transition to InProgress.
        cm.update_context(job_id, |ctx| ctx.transition_to(JobState::InProgress, None))
            .await
            .unwrap()
            .unwrap();

        // Backdate started_at to simulate a job running for 10 minutes.
        cm.update_context(job_id, |ctx| {
            ctx.started_at = Some(Utc::now() - chrono::Duration::seconds(600));
        })
        .await
        .unwrap();

        // Use a 5-minute threshold so the 10-minute job is detected.
        let repair = DefaultSelfRepair::new(Arc::clone(&cm), Duration::from_secs(300), 3);

        // detect_stuck_jobs should find it and transition InProgress -> Stuck.
        let stuck = repair.detect_stuck_jobs().await;
        assert_eq!(stuck.len(), 1);
        assert_eq!(stuck[0].job_id, job_id);

        // After detection the job should now be in Stuck state.
        let ctx = cm.get_context(job_id).await.unwrap();
        assert_eq!(ctx.state, JobState::Stuck);

        // Repair should recover it: Stuck -> InProgress.
        let result = repair.repair_stuck_job(&stuck[0]).await.unwrap();
        assert!(
            matches!(result, RepairResult::Success { .. }),
            "Expected Success, got: {:?}",
            result
        );

        // Job should be back to InProgress after recovery.
        let ctx = cm.get_context(job_id).await.unwrap();
        assert_eq!(ctx.state, JobState::InProgress);
    }

    #[tokio::test]
    async fn detect_broken_tools_returns_empty_without_store() {
        let cm = Arc::new(ContextManager::new(10));
        let repair = DefaultSelfRepair::new(cm, Duration::from_secs(60), 3);

        // No store configured, should return empty.
        let broken = repair.detect_broken_tools().await;
        assert!(broken.is_empty());
    }

    #[tokio::test]
    async fn repair_broken_tool_returns_manual_without_builder() {
        let cm = Arc::new(ContextManager::new(10));
        let repair = DefaultSelfRepair::new(cm, Duration::from_secs(60), 3);

        let broken = BrokenTool {
            name: "test-tool".to_string(),
            failure_count: 10,
            last_error: Some("crash".to_string()),
            first_failure: Utc::now(),
            last_failure: Utc::now(),
            last_build_result: None,
            repair_attempts: 0,
        };

        let result = repair.repair_broken_tool(&broken).await.unwrap();
        assert!(
            matches!(result, RepairResult::ManualRequired { .. }),
            "Expected ManualRequired without builder, got: {:?}",
            result
        );
    }

    #[tokio::test]
    async fn detect_stuck_jobs_filters_by_threshold() {
        let cm = Arc::new(ContextManager::new(10));
        let job_id = cm.create_job("Stuck job", "desc").await.unwrap();

        // Transition to InProgress, then to Stuck.
        cm.update_context(job_id, |ctx| ctx.transition_to(JobState::InProgress, None))
            .await
            .unwrap()
            .unwrap();
        cm.update_context(job_id, |ctx| {
            ctx.transition_to(JobState::Stuck, Some("timed out".to_string()))
        })
        .await
        .unwrap()
        .unwrap();

        // Use a very large threshold (1 hour). Job just became stuck, so
        // stuck_duration < threshold. It should be filtered out.
        let repair = DefaultSelfRepair::new(cm, Duration::from_secs(3600), 3);
        let stuck = repair.detect_stuck_jobs().await;
        assert!(
            stuck.is_empty(),
            "Job stuck for <1s should be filtered by 1h threshold"
        );
    }

    #[tokio::test]
    async fn detect_stuck_jobs_includes_when_over_threshold() {
        let cm = Arc::new(ContextManager::new(10));
        let job_id = cm.create_job("Stuck job", "desc").await.unwrap();

        // Transition to InProgress, then to Stuck.
        cm.update_context(job_id, |ctx| ctx.transition_to(JobState::InProgress, None))
            .await
            .unwrap()
            .unwrap();
        cm.update_context(job_id, |ctx| {
            ctx.transition_to(JobState::Stuck, Some("timed out".to_string()))
        })
        .await
        .unwrap()
        .unwrap();

        // Use a zero threshold -- any stuck duration should be included.
        let repair = DefaultSelfRepair::new(cm, Duration::from_secs(0), 3);
        let stuck = repair.detect_stuck_jobs().await;
        assert_eq!(stuck.len(), 1, "Job should be detected with zero threshold");
        assert_eq!(stuck[0].job_id, job_id);
    }

    /// Regression: stuck_duration must be measured from the Stuck transition,
    /// not from started_at. A job that ran for 2 hours before becoming stuck
    /// should NOT immediately exceed a 5-minute threshold.
    #[tokio::test]
    async fn stuck_duration_measured_from_stuck_transition_not_started_at() {
        let cm = Arc::new(ContextManager::new(10));
        let job_id = cm.create_job("Long runner", "desc").await.unwrap();

        // Transition to InProgress (sets started_at to now).
        cm.update_context(job_id, |ctx| ctx.transition_to(JobState::InProgress, None))
            .await
            .unwrap()
            .unwrap();

        // Backdate started_at to 2 hours ago to simulate a long-running job.
        cm.update_context(job_id, |ctx| {
            ctx.started_at = Some(Utc::now() - chrono::Duration::hours(2));
            Ok::<(), crate::error::Error>(())
        })
        .await
        .unwrap()
        .unwrap();

        // Now transition to Stuck (stuck transition timestamp is ~now).
        cm.update_context(job_id, |ctx| {
            ctx.transition_to(JobState::Stuck, Some("wedged".into()))
        })
        .await
        .unwrap()
        .unwrap();

        // With a 5-minute threshold, the job JUST became stuck — should NOT be detected.
        let repair = DefaultSelfRepair::new(cm, Duration::from_secs(300), 3);
        let stuck = repair.detect_stuck_jobs().await;
        assert!(
            stuck.is_empty(),
            "Job stuck for <1s should not exceed 5min threshold, \
             but stuck_duration was computed from started_at (2h ago)"
        );
    }

    /// Mock SoftwareBuilder that returns a successful build result.
    #[cfg(feature = "libsql")]
    struct MockBuilder {
        build_count: std::sync::atomic::AtomicU32,
    }

    #[cfg(feature = "libsql")]
    impl MockBuilder {
        fn new() -> Self {
            Self {
                build_count: std::sync::atomic::AtomicU32::new(0),
            }
        }

        fn builds(&self) -> u32 {
            self.build_count.load(std::sync::atomic::Ordering::Relaxed)
        }
    }

    #[cfg(feature = "libsql")]
    #[async_trait]
    impl crate::tools::SoftwareBuilder for MockBuilder {
        async fn analyze(
            &self,
            _description: &str,
        ) -> Result<crate::tools::BuildRequirement, crate::error::ToolError> {
            Ok(crate::tools::BuildRequirement {
                name: "mock-tool".to_string(),
                description: "mock".to_string(),
                software_type: crate::tools::SoftwareType::WasmTool,
                language: crate::tools::Language::Rust,
                input_spec: None,
                output_spec: None,
                dependencies: vec![],
                capabilities: vec![],
            })
        }

        async fn build(
            &self,
            requirement: &crate::tools::BuildRequirement,
        ) -> Result<crate::tools::BuildResult, crate::error::ToolError> {
            self.build_count
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            Ok(crate::tools::BuildResult {
                build_id: Uuid::new_v4(),
                requirement: requirement.clone(),
                artifact_path: std::path::PathBuf::from("/tmp/mock.wasm"),
                logs: vec![],
                success: true,
                error: None,
                started_at: Utc::now(),
                completed_at: Utc::now(),
                iterations: 1,
                validation_warnings: vec![],
                tests_passed: 1,
                tests_failed: 0,
                registered: true,
            })
        }

        async fn repair(
            &self,
            _result: &crate::tools::BuildResult,
            _error: &str,
        ) -> Result<crate::tools::BuildResult, crate::error::ToolError> {
            unimplemented!("not needed for this test")
        }
    }

    /// E2E test: stuck job detected -> repaired -> transitions back to InProgress,
    /// and broken tool detected -> builder invoked -> tool marked repaired.
    #[cfg(feature = "libsql")]
    #[tokio::test]
    async fn e2e_stuck_job_repair_and_tool_rebuild() {
        // --- Setup ---
        let cm = Arc::new(ContextManager::new(10));
        let job_id = cm.create_job("E2E stuck job", "desc").await.unwrap();

        // Transition job: Pending -> InProgress -> Stuck
        cm.update_context(job_id, |ctx| ctx.transition_to(JobState::InProgress, None))
            .await
            .unwrap()
            .unwrap();
        cm.update_context(job_id, |ctx| {
            ctx.transition_to(JobState::Stuck, Some("deadlocked".to_string()))
        })
        .await
        .unwrap()
        .unwrap();

        // Create a mock builder and a real test database (for store)
        let builder = Arc::new(MockBuilder::new());
        let tools = Arc::new(ToolRegistry::new());
        let (db, _tmp_dir) = crate::testing::test_db().await;

        // Create self-repair with zero threshold (detect immediately),
        // wired with store, builder, and tools.
        let repair = DefaultSelfRepair::new(Arc::clone(&cm), Duration::from_secs(0), 3)
            .with_store(Arc::clone(&db))
            .with_builder(
                Arc::clone(&builder) as Arc<dyn crate::tools::SoftwareBuilder>,
                tools,
            );

        // --- Phase 1: Detect and repair stuck job ---
        let stuck_jobs = repair.detect_stuck_jobs().await;
        assert_eq!(stuck_jobs.len(), 1, "Should detect the stuck job");
        assert_eq!(stuck_jobs[0].job_id, job_id);

        let result = repair.repair_stuck_job(&stuck_jobs[0]).await.unwrap();
        assert!(
            matches!(result, RepairResult::Success { .. }),
            "Job repair should succeed: {:?}",
            result
        );

        // Verify job transitioned back to InProgress
        let ctx = cm.get_context(job_id).await.unwrap();
        assert_eq!(
            ctx.state,
            JobState::InProgress,
            "Job should be back to InProgress after repair"
        );

        // --- Phase 2: Repair a broken tool via builder ---
        let broken = BrokenTool {
            name: "broken-wasm-tool".to_string(),
            failure_count: 10,
            last_error: Some("panic in tool execution".to_string()),
            first_failure: Utc::now() - chrono::Duration::hours(1),
            last_failure: Utc::now(),
            last_build_result: None,
            repair_attempts: 0,
        };

        let tool_result = repair.repair_broken_tool(&broken).await.unwrap();
        assert!(
            matches!(tool_result, RepairResult::Success { .. }),
            "Tool repair should succeed with mock builder: {:?}",
            tool_result
        );

        // Verify builder was actually invoked
        assert_eq!(builder.builds(), 1, "Builder should have been called once");
    }

    /// A minimal builtin (non-WASM) tool for self-verify tests.
    #[cfg(feature = "libsql")]
    #[derive(Debug)]
    struct MockBuiltinTool;

    #[cfg(feature = "libsql")]
    #[async_trait]
    impl crate::tools::Tool for MockBuiltinTool {
        fn name(&self) -> &str {
            "memory_read"
        }

        fn description(&self) -> &str {
            "mock builtin"
        }

        fn parameters_schema(&self) -> serde_json::Value {
            serde_json::json!({"type": "object"})
        }

        async fn execute(
            &self,
            _params: serde_json::Value,
            _ctx: &crate::context::JobContext,
        ) -> Result<crate::tools::ToolOutput, crate::tools::ToolError> {
            Ok(crate::tools::ToolOutput::text(
                "ok",
                Duration::from_millis(1),
            ))
        }
    }

    /// Work item #73.3: a registered builtin tool flagged "broken" must not
    /// be rebuilt (a WASM rebuild can never repair a Rust builtin). The
    /// watchdog self-verifies — the tool is loadable — and clears the flag
    /// without burning a repair cycle.
    #[cfg(feature = "libsql")]
    #[tokio::test]
    async fn repair_broken_tool_clears_flag_for_registered_builtin() {
        let cm = Arc::new(ContextManager::new(10));
        let builder = Arc::new(MockBuilder::new());
        let tools = Arc::new(ToolRegistry::new());
        tools.register(Arc::new(MockBuiltinTool)).await;
        let (db, _tmp_dir) = crate::testing::test_db().await;

        // Seed a broken-looking row for the builtin.
        for _ in 0..5 {
            db.record_tool_failure("memory_read", "transient error")
                .await
                .unwrap();
        }
        assert_eq!(db.get_broken_tools(5).await.unwrap().len(), 1);

        let repair = DefaultSelfRepair::new(cm, Duration::from_secs(0), 3)
            .with_store(Arc::clone(&db))
            .with_builder(
                Arc::clone(&builder) as Arc<dyn crate::tools::SoftwareBuilder>,
                tools,
            );

        let broken = BrokenTool {
            name: "memory_read".to_string(),
            failure_count: 5,
            last_error: Some("transient error".to_string()),
            first_failure: Utc::now(),
            last_failure: Utc::now(),
            last_build_result: None,
            repair_attempts: 0,
        };

        let result = repair.repair_broken_tool(&broken).await.unwrap();
        assert!(
            matches!(result, RepairResult::Success { .. }),
            "builtin self-verify should report Success, got: {:?}",
            result
        );
        assert_eq!(
            builder.builds(),
            0,
            "builder must not run for registered builtin tools"
        );
        assert!(
            db.get_broken_tools(5).await.unwrap().is_empty(),
            "broken flag should be cleared after self-verify"
        );
    }

    /// Work item #73.1: ManualRequired is terminal. A tool that exhausted
    /// its repair attempts is surfaced exactly once per boot (so the alert
    /// fires and the owner is notified), then filtered out of subsequent
    /// detection cycles instead of being retried every interval forever.
    ///
    /// WI#1043: the one-time suppression is no longer silent — the first
    /// sweep warns, and later sweeps log the suppressed tool at `debug!`.
    #[cfg(feature = "libsql")]
    #[tracing_test::traced_test]
    #[tokio::test]
    async fn detect_broken_tools_surfaces_exhausted_tool_once_per_boot() {
        let cm = Arc::new(ContextManager::new(10));
        let (db, _tmp_dir) = crate::testing::test_db().await;

        for _ in 0..5 {
            db.record_tool_failure("flaky-tool", "boom").await.unwrap();
        }
        for _ in 0..3 {
            db.increment_repair_attempts("flaky-tool").await.unwrap();
        }

        let repair = DefaultSelfRepair::new(cm, Duration::from_secs(0), 3).with_store(db);

        let first = repair.detect_broken_tools().await;
        assert_eq!(
            first.len(),
            1,
            "exhausted tool should surface once for the terminal alert"
        );
        assert_eq!(first[0].name, "flaky-tool");
        assert!(logs_contain(
            "Tool repair is terminal; manual intervention required"
        ));
        assert!(
            logs_contain("tool=flaky-tool"),
            "the terminal warning must name the stuck tool"
        );

        let second = repair.detect_broken_tools().await;
        assert!(
            second.is_empty(),
            "exhausted tool must be filtered out after the one-time alert"
        );
    }

    /// WI#1043: a terminal tool is not silent after its one-time alert. Every
    /// suppressed sweep names it at `debug!`, and a `warn!` reminder fires
    /// again once the reminder interval elapses.
    #[cfg(feature = "libsql")]
    #[tracing_test::traced_test]
    #[tokio::test]
    async fn terminal_tool_stays_visible_across_sweeps() {
        let cm = Arc::new(ContextManager::new(10));
        let (db, _tmp_dir) = crate::testing::test_db().await;

        for _ in 0..5 {
            db.record_tool_failure("wedged-tool", "boom").await.unwrap();
        }
        for _ in 0..3 {
            db.increment_repair_attempts("wedged-tool").await.unwrap();
        }

        let repair = DefaultSelfRepair::new(cm, Duration::from_secs(0), 3).with_store(db);

        // Sweep 1 announces the terminal tool.
        assert_eq!(repair.detect_broken_tools().await.len(), 1);

        // A suppressed sweep still names the tool at debug level, so the
        // steady state is no longer the bare, misleading "Detected N" line.
        assert!(repair.detect_broken_tools().await.is_empty());
        assert!(
            logs_contain("repair suppressed this sweep"),
            "suppressed sweeps must name the terminal tool"
        );
        assert!(logs_contain("wedged-tool"));

        // After the reminder interval the tool is warned about again.
        for _ in 0..TERMINAL_REMINDER_SWEEPS {
            assert!(repair.detect_broken_tools().await.is_empty());
        }
        assert!(
            logs_contain("suppressed sweeps; manual intervention required")
                || logs_contain("terminal after"),
            "a periodic reminder must re-escalate a tool that stays wedged"
        );
    }

    /// WI#1043 defect 1: the detection count must exclude terminal tools.
    /// The steady state produced "Detected 1 broken tools needing repair"
    /// every minute for a tool that was never repaired.
    #[cfg(feature = "libsql")]
    #[tracing_test::traced_test]
    #[tokio::test]
    async fn detection_line_counts_only_repairable_tools() {
        let cm = Arc::new(ContextManager::new(10));
        let (db, _tmp_dir) = crate::testing::test_db().await;

        // One exhausted (terminal) tool and one fresh (repairable) tool.
        for _ in 0..5 {
            db.record_tool_failure("stuck-tool", "boom").await.unwrap();
        }
        for _ in 0..3 {
            db.increment_repair_attempts("stuck-tool").await.unwrap();
        }
        for _ in 0..5 {
            db.record_tool_failure("fresh-tool", "boom").await.unwrap();
        }

        let repair = DefaultSelfRepair::new(cm, Duration::from_secs(0), 3).with_store(db);

        // Sweep 1 announces both (the terminal one only for the owner alert).
        assert_eq!(repair.detect_broken_tools().await.len(), 2);

        // Sweep 2: only the fresh tool is repairable. The count must be 1
        // based on the repairable set, not 2 from the raw DB rows.
        let detected = repair.detect_broken_tools().await;
        assert_eq!(detected.len(), 1);
        assert_eq!(detected[0].name, "fresh-tool");
        logs_assert(|lines| {
            if lines
                .iter()
                .any(|line| line.contains("Detected 2 broken tools needing repair"))
            {
                return Err(format!(
                    "terminal tool inflated the repair count:\n{lines:#?}"
                ));
            }
            if !lines
                .iter()
                .any(|line| line.contains("Detected 1 broken tools needing repair"))
            {
                return Err(format!(
                    "expected a count of 1 repairable tool:\n{lines:#?}"
                ));
            }
            Ok(())
        });
    }

    /// WI#1043 defect 4: a `ManualRequired` short-circuit must charge an
    /// attempt, otherwise the counter never reaches the cap and the boot-time
    /// reset (which only touches non-zero rows) can never clear it.
    #[cfg(feature = "libsql")]
    #[tokio::test]
    async fn manual_required_short_circuit_consumes_an_attempt() {
        let cm = Arc::new(ContextManager::new(10));
        let (db, _tmp_dir) = crate::testing::test_db().await;

        for _ in 0..5 {
            db.record_tool_failure("wasm-tool", "boom").await.unwrap();
        }
        let repair = DefaultSelfRepair::new(Arc::clone(&cm), Duration::from_secs(0), 3)
            .with_store(Arc::clone(&db) as Arc<dyn crate::db::Database>);

        let broken = BrokenTool {
            name: "wasm-tool".to_string(),
            failure_count: 5,
            last_error: Some("boom".to_string()),
            first_failure: Utc::now(),
            last_failure: Utc::now(),
            last_build_result: None,
            repair_attempts: 0,
        };

        let result = repair.repair_broken_tool(&broken).await.unwrap();
        assert!(
            matches!(result, RepairResult::ManualRequired { .. }),
            "no builder must still be ManualRequired, got: {result:?}"
        );
        assert_eq!(
            db.get_broken_tools(5).await.unwrap()[0].repair_attempts,
            1,
            "the terminal outcome must be recorded against the counter"
        );

        // The reset now has something to clear, so a restart re-arms repair.
        assert_eq!(db.reset_tool_repair_attempts().await.unwrap(), 1);
        assert_eq!(
            db.get_broken_tools(5).await.unwrap()[0].repair_attempts,
            0,
            "a fresh boot must give the tool a new cycle"
        );
    }

    /// Work item #76: a `ManualRequired` outcome that does not consume a
    /// repair attempt (builder disabled/unavailable) must also be terminal
    /// per boot. Otherwise the attempt counter never reaches the max, the
    /// terminal filter never engages, and the watchdog retries + alerts
    /// every check interval forever.
    ///
    /// WI#1043: the short-circuit now also charges the attempt counter, so
    /// the persisted row stops lying about how many repairs were spent.
    #[cfg(feature = "libsql")]
    #[tokio::test]
    async fn manual_required_without_builder_suppresses_future_cycles() {
        let cm = Arc::new(ContextManager::new(10));
        let (db, _tmp_dir) = crate::testing::test_db().await;

        for _ in 0..5 {
            db.record_tool_failure("wasm-tool", "boom").await.unwrap();
        }

        // Store but NO builder: repair_broken_tool returns ManualRequired
        // through the short-circuit path.
        let repair = DefaultSelfRepair::new(cm, Duration::from_secs(0), 3)
            .with_store(Arc::clone(&db) as Arc<dyn crate::db::Database>);

        let detected = repair.detect_broken_tools().await;
        assert_eq!(detected.len(), 1, "broken tool should be detected");
        assert_eq!(detected[0].repair_attempts, 0);

        let result = repair.repair_broken_tool(&detected[0]).await.unwrap();
        assert!(
            matches!(result, RepairResult::ManualRequired { .. }),
            "no builder should yield ManualRequired, got: {:?}",
            result
        );

        assert!(
            repair.detect_broken_tools().await.is_empty(),
            "ManualRequired must be terminal: tool suppressed after the alert"
        );
        assert_eq!(
            db.get_broken_tools(5).await.unwrap()[0].repair_attempts,
            1,
            "the short-circuit must record the spent attempt"
        );
    }

    /// WI#1063 CRAFTED row: a tool that broke to terminal, was re-armed by a
    /// successful execution and broke to threshold again must be repairable
    /// again. The suppression set must not outlive the failure state.
    #[cfg(feature = "libsql")]
    #[tracing_test::traced_test]
    #[tokio::test]
    async fn rearmed_tool_after_terminal_alert_is_repairable_again() {
        let cm = Arc::new(ContextManager::new(10));
        let (db, _tmp_dir) = crate::testing::test_db().await;

        for _ in 0..5 {
            db.record_tool_failure("relapsing-tool", "boom")
                .await
                .unwrap();
        }
        for _ in 0..3 {
            db.increment_repair_attempts("relapsing-tool")
                .await
                .unwrap();
        }

        let repair = DefaultSelfRepair::new(cm, Duration::from_secs(0), 3)
            .with_store(Arc::clone(&db) as Arc<dyn crate::db::Database>);

        // Incident 1: announced once, suppressed on the next sweep.
        assert_eq!(repair.detect_broken_tools().await.len(), 1);
        assert!(repair.detect_broken_tools().await.is_empty());

        // Recovery re-arms the row; five fresh failures make it broken again
        // before any recovery sweep runs.
        db.record_tool_success("relapsing-tool").await.unwrap();
        for _ in 0..5 {
            db.record_tool_failure("relapsing-tool", "boom")
                .await
                .unwrap();
        }
        assert_eq!(
            db.get_broken_tools(5).await.unwrap()[0].repair_attempts,
            0,
            "negative control: the DB row really was re-armed"
        );

        // Incident 2 must reach the repair loop again.
        let second = repair.detect_broken_tools().await;
        assert_eq!(second.len(), 1, "a re-armed broken tool must be repairable");
        assert_eq!(second[0].name, "relapsing-tool");
        assert_eq!(
            second[0].repair_attempts, 0,
            "the second incident starts with a fresh attempt counter"
        );
        logs_assert(|lines| {
            let warnings = lines
                .iter()
                .filter(|line| line.contains("Tool repair is terminal"))
                .count();
            if warnings != 1 {
                return Err(format!(
                    "only the first incident should have warned, got {warnings}:\n{lines:#?}"
                ));
            }
            Ok(())
        });
    }

    /// WI#1063 CONTROL row: a plain break → recover → break with sweeps in
    /// between still yields a repairable tool (the pre-existing behaviour).
    #[cfg(feature = "libsql")]
    #[tokio::test]
    async fn tool_recovering_between_incidents_still_repairs() {
        let cm = Arc::new(ContextManager::new(10));
        let (db, _tmp_dir) = crate::testing::test_db().await;

        let repair = DefaultSelfRepair::new(cm, Duration::from_secs(0), 3)
            .with_store(Arc::clone(&db) as Arc<dyn crate::db::Database>);

        for _ in 0..5 {
            db.record_tool_failure("flaky-tool", "boom").await.unwrap();
        }
        assert_eq!(repair.detect_broken_tools().await.len(), 1);

        db.record_tool_success("flaky-tool").await.unwrap();
        assert!(
            repair.detect_broken_tools().await.is_empty(),
            "the recovery sweep has nothing to repair"
        );

        for _ in 0..5 {
            db.record_tool_failure("flaky-tool", "boom").await.unwrap();
        }
        let again = repair.detect_broken_tools().await;
        assert_eq!(again.len(), 1, "the second incident must be repairable");
        assert_eq!(again[0].name, "flaky-tool");
    }

    /// WI#1063: a re-armed tool that goes terminal a second time must be
    /// announced again, not silenced by the first incident's alert.
    #[cfg(feature = "libsql")]
    #[tracing_test::traced_test]
    #[tokio::test]
    async fn second_terminal_incident_is_announced_again() {
        let cm = Arc::new(ContextManager::new(10));
        let (db, _tmp_dir) = crate::testing::test_db().await;

        let repair = DefaultSelfRepair::new(cm, Duration::from_secs(0), 3)
            .with_store(Arc::clone(&db) as Arc<dyn crate::db::Database>);

        let seed_terminal = || async {
            for _ in 0..5 {
                db.record_tool_failure("relapsing-tool", "boom")
                    .await
                    .unwrap();
            }
            for _ in 0..3 {
                db.increment_repair_attempts("relapsing-tool")
                    .await
                    .unwrap();
            }
        };

        // Incident 1: announced once, then suppressed.
        seed_terminal().await;
        assert_eq!(repair.detect_broken_tools().await.len(), 1);
        assert!(repair.detect_broken_tools().await.is_empty());

        // Recover, then break again. The first sweep of the new incident is
        // repairable even though the old alert still names the tool.
        db.record_tool_success("relapsing-tool").await.unwrap();
        for _ in 0..5 {
            db.record_tool_failure("relapsing-tool", "boom")
                .await
                .unwrap();
        }
        assert_eq!(
            repair.detect_broken_tools().await.len(),
            1,
            "the re-armed incident must reach the repair loop"
        );

        // Three repair attempts later the tool is counter-terminal again. The
        // second incident must surface for the owner alert exactly once.
        for _ in 0..3 {
            db.increment_repair_attempts("relapsing-tool")
                .await
                .unwrap();
        }
        assert_eq!(
            repair.detect_broken_tools().await.len(),
            1,
            "the second terminal incident must be announced again"
        );
        assert!(repair.detect_broken_tools().await.is_empty());
    }

    /// Work item #73.3: last-known-good gate — a successful execution clears
    /// the accumulated failure state so functional tools are not flagged.
    #[cfg(feature = "libsql")]
    #[tokio::test]
    async fn record_tool_success_clears_failure_state() {
        let (db, _tmp_dir) = crate::testing::test_db().await;

        for _ in 0..5 {
            db.record_tool_failure("noisy-tool", "boom").await.unwrap();
        }
        db.increment_repair_attempts("noisy-tool").await.unwrap();
        assert_eq!(db.get_broken_tools(5).await.unwrap().len(), 1);

        db.record_tool_success("noisy-tool").await.unwrap();
        assert!(
            db.get_broken_tools(5).await.unwrap().is_empty(),
            "success should clear the broken flag"
        );

        // Failure history can re-accumulate after success, and the repair
        // counter must have been reset too.
        for _ in 0..5 {
            db.record_tool_failure("noisy-tool", "boom").await.unwrap();
        }
        let tools = db.get_broken_tools(5).await.unwrap();
        assert_eq!(tools.len(), 1);
        assert_eq!(
            tools[0].repair_attempts, 0,
            "success should also reset repair attempts"
        );
    }

    /// Work item #73.2: repair-attempt counters persist in the DB; the
    /// engine resets them at startup so each boot gets a fresh cycle.
    #[cfg(feature = "libsql")]
    #[tokio::test]
    async fn reset_tool_repair_attempts_gives_fresh_cycle() {
        let (db, _tmp_dir) = crate::testing::test_db().await;

        for _ in 0..5 {
            db.record_tool_failure("tired-tool", "boom").await.unwrap();
        }
        for _ in 0..3 {
            db.increment_repair_attempts("tired-tool").await.unwrap();
        }

        let reset = db.reset_tool_repair_attempts().await.unwrap();
        assert_eq!(reset, 1, "one tool had a non-zero counter");

        let tools = db.get_broken_tools(5).await.unwrap();
        assert_eq!(tools.len(), 1);
        assert_eq!(tools[0].repair_attempts, 0);

        // Idempotent: nothing left to reset.
        let again = db.reset_tool_repair_attempts().await.unwrap();
        assert_eq!(again, 0);
    }

    /// WI#1266: a row whose latest recorded failure is a refusal for that same
    /// tool must not reach the repair loop — the tool was never executed, so a
    /// WASM rebuild could never have "fixed" it. The row itself is preserved.
    #[cfg(feature = "libsql")]
    #[tokio::test]
    async fn refusal_only_rows_are_skipped_before_repair() {
        let cm = Arc::new(ContextManager::new(10));
        let (db, _tmp_dir) = crate::testing::test_db().await;
        let refusal =
            crate::tools::autonomous_unavailable_error("gotify", "room@conf.example").to_string();

        for _ in 0..9 {
            db.record_tool_failure("gotify", &refusal).await.unwrap();
        }
        db.increment_repair_attempts("gotify").await.unwrap();
        assert_eq!(db.get_broken_tools(5).await.unwrap().len(), 1);

        let repair = DefaultSelfRepair::new(cm, Duration::from_secs(0), 1)
            .with_store(Arc::clone(&db) as Arc<dyn crate::db::Database>);

        assert!(
            repair.detect_broken_tools().await.is_empty(),
            "a refusal-only row must not be handed to the repair loop"
        );
        assert_eq!(
            db.get_broken_tools(5).await.unwrap().len(),
            1,
            "the row must be preserved, not cleared"
        );
    }

    /// WI#1266: skipping must never swallow a real incident. An execution
    /// failure recorded after a refusal makes the row eligible again.
    #[cfg(feature = "libsql")]
    #[tokio::test]
    async fn real_failure_after_refusal_restores_the_incident() {
        let cm = Arc::new(ContextManager::new(10));
        let (db, _tmp_dir) = crate::testing::test_db().await;
        let refusal =
            crate::tools::autonomous_unavailable_error("gotify", "room@conf.example").to_string();

        for _ in 0..5 {
            db.record_tool_failure("gotify", &refusal).await.unwrap();
        }

        let repair = DefaultSelfRepair::new(cm, Duration::from_secs(0), 3)
            .with_store(Arc::clone(&db) as Arc<dyn crate::db::Database>);

        assert!(repair.detect_broken_tools().await.is_empty());

        db.record_tool_failure("gotify", "connection refused")
            .await
            .unwrap();

        let detected = repair.detect_broken_tools().await;
        assert_eq!(
            detected.len(),
            1,
            "a real failure must reach the repair loop"
        );
        assert_eq!(detected[0].failure_count, 6);
    }

    /// WI#1266: an execution error whose detail merely quotes another tool's
    /// refusal is a genuine incident and must stay detectable — only the outer
    /// failure class, for the row's own tool, is recognized as a refusal.
    #[cfg(feature = "libsql")]
    #[tokio::test]
    async fn rows_quoting_another_tools_refusal_stay_detectable() {
        let cm = Arc::new(ContextManager::new(10));
        let (db, _tmp_dir) = crate::testing::test_db().await;
        let quoted = crate::tools::autonomous_unavailable_error("other_tool", "room@conf.example")
            .to_string();
        let execution_error = crate::error::ToolError::ExecutionFailed {
            name: "gotify".to_string(),
            reason: format!("upstream said: {quoted}"),
        }
        .to_string();

        for _ in 0..5 {
            db.record_tool_failure("gotify", &execution_error)
                .await
                .unwrap();
        }

        let repair = DefaultSelfRepair::new(cm, Duration::from_secs(0), 3)
            .with_store(Arc::clone(&db) as Arc<dyn crate::db::Database>);

        let detected = repair.detect_broken_tools().await;
        assert_eq!(
            detected.len(),
            1,
            "a real execution failure must reach the repair loop"
        );
    }

    /// WI#1266: the terminal warnings must name the class of the last error so
    /// an operator can tell a real wedge from a policy refusal.
    #[test]
    fn last_error_class_distinguishes_refusals() {
        let refusal =
            crate::tools::autonomous_unavailable_error("gotify", "room@conf.example").to_string();
        let quoting = crate::error::ToolError::ExecutionFailed {
            name: "gotify".to_string(),
            reason: format!("upstream said: {refusal}"),
        }
        .to_string();

        assert_eq!(
            classify_last_error("gotify", Some(&refusal)),
            "policy_refusal"
        );
        assert_eq!(
            classify_last_error("gotify", Some(&quoting)),
            "execution_error"
        );
        assert_eq!(
            classify_last_error("gotify", Some("connection refused")),
            "execution_error"
        );
        assert_eq!(classify_last_error("gotify", None), "unknown");
    }

    // ==================== WI#1267 ====================
    //
    // A successful repair must END the old incident. Before the fix
    // `get_broken_tools` also required `repaired_at IS NULL`, while
    // `record_tool_failure` kept incrementing a row that still carried the
    // marker — so every later incident for that tool stayed invisible to the
    // detector forever, including rows already marked repaired at restart.

    /// WI#1267: after a successful rebuild, four new failures stay below the
    /// threshold and the fifth opens a new incident the detector can see,
    /// with its own repair budget.
    #[cfg(feature = "libsql")]
    #[tokio::test]
    async fn repaired_tool_accumulates_a_new_incident() {
        let cm = Arc::new(ContextManager::new(10));
        let builder = Arc::new(MockBuilder::new());
        let tools = Arc::new(ToolRegistry::new());
        let (db, _tmp_dir) = crate::testing::test_db().await;

        for _ in 0..5 {
            db.record_tool_failure("wasm-tool", "boom").await.unwrap();
        }
        assert_eq!(db.get_broken_tools(5).await.unwrap().len(), 1);

        let repair = DefaultSelfRepair::new(cm, Duration::from_secs(0), 3)
            .with_store(Arc::clone(&db))
            .with_builder(
                Arc::clone(&builder) as Arc<dyn crate::tools::SoftwareBuilder>,
                tools,
            );

        let detected = repair.detect_broken_tools().await;
        assert_eq!(detected.len(), 1);
        let result = repair.repair_broken_tool(&detected[0]).await.unwrap();
        assert!(
            matches!(result, RepairResult::Success { .. }),
            "rebuild should succeed, got: {result:?}"
        );
        assert_eq!(builder.builds(), 1, "the rebuild path invokes the builder");

        // The repair ended the old incident: nothing left to detect.
        assert!(
            db.get_broken_tools(5).await.unwrap().is_empty(),
            "a repaired tool is not broken"
        );
        assert!(repair.detect_broken_tools().await.is_empty());

        for _ in 0..4 {
            db.record_tool_failure("wasm-tool", "boom again")
                .await
                .unwrap();
        }
        assert!(
            db.get_broken_tools(5).await.unwrap().is_empty(),
            "four new failures must stay below the threshold"
        );

        db.record_tool_failure("wasm-tool", "boom again")
            .await
            .unwrap();
        let rows = db.get_broken_tools(5).await.unwrap();
        assert_eq!(rows.len(), 1, "the fifth failure must be visible");
        assert_eq!(
            rows[0].repair_attempts, 0,
            "the new incident starts with its own repair budget"
        );
        assert_eq!(
            repair.detect_broken_tools().await.len(),
            1,
            "the detector must see the new incident"
        );
    }

    /// WI#1267: a repair followed by an execution success and the startup
    /// reset must still leave the tool detectable by a later incident.
    #[cfg(feature = "libsql")]
    #[tokio::test]
    async fn repaired_tool_rearms_after_success_and_startup_reset() {
        let cm = Arc::new(ContextManager::new(10));
        let builder = Arc::new(MockBuilder::new());
        let tools = Arc::new(ToolRegistry::new());
        let (db, _tmp_dir) = crate::testing::test_db().await;

        for _ in 0..5 {
            db.record_tool_failure("wasm-tool", "boom").await.unwrap();
        }
        let repair = DefaultSelfRepair::new(cm, Duration::from_secs(0), 3)
            .with_store(Arc::clone(&db))
            .with_builder(
                Arc::clone(&builder) as Arc<dyn crate::tools::SoftwareBuilder>,
                tools,
            );

        let detected = repair.detect_broken_tools().await;
        assert_eq!(detected.len(), 1);
        assert!(matches!(
            repair.repair_broken_tool(&detected[0]).await.unwrap(),
            RepairResult::Success { .. }
        ));
        assert_eq!(builder.builds(), 1);

        // A later successful execution and a daemon restart both run.
        db.record_tool_success("wasm-tool").await.unwrap();
        db.reset_tool_repair_attempts().await.unwrap();
        assert!(repair.detect_broken_tools().await.is_empty());

        for _ in 0..5 {
            db.record_tool_failure("wasm-tool", "boom again")
                .await
                .unwrap();
        }
        let rows = db.get_broken_tools(5).await.unwrap();
        assert_eq!(rows.len(), 1, "a later incident must be visible");
        assert_eq!(rows[0].repair_attempts, 0);
        assert_eq!(repair.detect_broken_tools().await.len(), 1);
    }

    /// WI#1267: the builtin self-verification path must also end the incident
    /// without rebuilding. The next incident must be detectable again.
    #[cfg(feature = "libsql")]
    #[tokio::test]
    async fn builtin_verified_tool_accumulates_a_new_incident() {
        let cm = Arc::new(ContextManager::new(10));
        let builder = Arc::new(MockBuilder::new());
        let tools = Arc::new(ToolRegistry::new());
        tools.register(Arc::new(MockBuiltinTool)).await;
        let (db, _tmp_dir) = crate::testing::test_db().await;

        for _ in 0..5 {
            db.record_tool_failure("memory_read", "transient error")
                .await
                .unwrap();
        }
        let repair = DefaultSelfRepair::new(cm, Duration::from_secs(0), 3)
            .with_store(Arc::clone(&db))
            .with_builder(
                Arc::clone(&builder) as Arc<dyn crate::tools::SoftwareBuilder>,
                tools,
            );

        let detected = repair.detect_broken_tools().await;
        assert_eq!(detected.len(), 1);
        let result = repair.repair_broken_tool(&detected[0]).await.unwrap();
        assert!(
            matches!(result, RepairResult::Success { .. }),
            "builtin self-verify should report Success, got: {result:?}"
        );
        assert_eq!(
            builder.builds(),
            0,
            "builtin self-check must stay free of rebuilds"
        );
        assert!(repair.detect_broken_tools().await.is_empty());

        for _ in 0..5 {
            db.record_tool_failure("memory_read", "transient error")
                .await
                .unwrap();
        }
        assert_eq!(
            db.get_broken_tools(5).await.unwrap().len(),
            1,
            "a later builtin incident must be visible"
        );
        assert_eq!(repair.detect_broken_tools().await.len(), 1);
    }

    /// WI#1267: an UNRESOLVED incident must keep its attempt cap and its
    /// duplicate-notification suppression. Ending an incident on repair must
    /// not re-arm a tool that is still wedged (#73, #1043, #1063).
    #[cfg(feature = "libsql")]
    #[tokio::test]
    async fn unresolved_incident_keeps_its_attempt_cap() {
        let cm = Arc::new(ContextManager::new(10));
        let (db, _tmp_dir) = crate::testing::test_db().await;

        for _ in 0..5 {
            db.record_tool_failure("wedged-tool", "boom").await.unwrap();
        }
        for _ in 0..3 {
            db.increment_repair_attempts("wedged-tool").await.unwrap();
        }

        let repair = DefaultSelfRepair::new(cm, Duration::from_secs(0), 3)
            .with_store(Arc::clone(&db) as Arc<dyn crate::db::Database>);

        // Announced once, then suppressed on every later sweep.
        assert_eq!(repair.detect_broken_tools().await.len(), 1);
        assert!(repair.detect_broken_tools().await.is_empty());

        // More failures on the same unresolved incident must NOT reset the
        // budget — no repair has ended it.
        for _ in 0..5 {
            db.record_tool_failure("wedged-tool", "boom").await.unwrap();
        }
        assert_eq!(
            db.get_broken_tools(5).await.unwrap()[0].repair_attempts,
            3,
            "an unresolved incident keeps its attempt cap"
        );
        assert!(
            repair.detect_broken_tools().await.is_empty(),
            "duplicate notifications stay suppressed"
        );
    }

    /// WI#1267: the new incident must get its own repair budget even when the
    /// limit is one. Before the fix the spent budget survived the repair, so
    /// a single-attempt tool went terminal immediately after one repair.
    #[cfg(feature = "libsql")]
    #[tokio::test]
    async fn repaired_tool_with_attempt_limit_of_one_gets_a_fresh_budget() {
        let cm = Arc::new(ContextManager::new(10));
        let builder = Arc::new(MockBuilder::new());
        let tools = Arc::new(ToolRegistry::new());
        let (db, _tmp_dir) = crate::testing::test_db().await;

        for _ in 0..5 {
            db.record_tool_failure("one-shot-tool", "boom")
                .await
                .unwrap();
        }
        // The first incident already spent its only attempt.
        db.increment_repair_attempts("one-shot-tool").await.unwrap();
        db.mark_tool_repaired("one-shot-tool").await.unwrap();

        let repair = DefaultSelfRepair::new(cm, Duration::from_secs(0), 1)
            .with_store(Arc::clone(&db))
            .with_builder(
                Arc::clone(&builder) as Arc<dyn crate::tools::SoftwareBuilder>,
                tools,
            );

        for _ in 0..5 {
            db.record_tool_failure("one-shot-tool", "boom again")
                .await
                .unwrap();
        }
        let detected = repair.detect_broken_tools().await;
        assert_eq!(
            detected.len(),
            1,
            "the new incident must reach the repair loop"
        );
        assert_eq!(
            detected[0].repair_attempts, 0,
            "the new incident must start with its own budget, not the spent one"
        );
        assert!(
            matches!(
                repair.repair_broken_tool(&detected[0]).await.unwrap(),
                RepairResult::Success { .. }
            ),
            "a fresh incident must still be repairable at a limit of one"
        );
    }
}
