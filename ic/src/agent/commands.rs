//! System commands and job handlers for the agent.
//!
//! Extracted from `agent_loop.rs` to isolate the /help, /model, /status,
//! and other command processing from the core agent loop.

use std::sync::Arc;

use tokio::sync::Mutex;
use uuid::Uuid;

use crate::agent::session::Session;
use crate::agent::submission::SubmissionResult;
use crate::agent::{Agent, MessageIntent};
use crate::channels::{IncomingMessage, StatusUpdate};
use crate::context::JobState;
use crate::error::Error;
use crate::llm::{ChatMessage, Reasoning};
use crate::orchestrator::job_cancel::{CancelPolicy, JobCanceller};

/// Format a count with a suffix, using K/M abbreviations for large numbers.
fn format_count(n: u64, suffix: &str) -> String {
    if n >= 1_000_000 {
        format!("{:.1}M {}", n as f64 / 1_000_000.0, suffix)
    } else if n >= 1_000 {
        format!("{:.1}K {}", n as f64 / 1_000.0, suffix)
    } else {
        format!("{} {}", n, suffix)
    }
}

/// Channels whose clients attach to a running service: `/quit`, `/exit`, `/shutdown`
/// must not stop the daemon from them (TUI design 8.4). Channel-gated like `/restart`
/// in `Agent::handle_system_command`; the in-process REPL (`repl`) and every other
/// channel keep today's behaviour.
const QUIT_REFUSED_CHANNELS: &[&str] = &[
    crate::channels::GATEWAY_CHANNEL,
    crate::channels::UNIX_SOCKET_REPL_CHANNEL,
];

/// Reply to a refused `/quit`, `/exit` or `/shutdown`.
pub(super) const QUIT_REFUSED_MESSAGE: &str = concat!(
    "/quit, /exit and /shutdown cannot stop the LunarWing daemon from this channel. ",
    "Close the client instead; operators use the service manager ",
    "(lunarwing-mt-admin.sh stop-tenant).",
);

/// The refusal text when `channel` may not stop the daemon with `/quit`, `/exit` or
/// `/shutdown`; `None` when the command keeps stopping the agent.
pub(super) fn quit_refusal(channel: &str) -> Option<&'static str> {
    QUIT_REFUSED_CHANNELS
        .iter()
        .any(|refused| refused.eq_ignore_ascii_case(channel))
        .then_some(QUIT_REFUSED_MESSAGE)
}

/// Legacy commands return text or the empty suppression sentinel, never shutdown.
/// Only an explicitly accepted `Submission::Quit` may stop the agent loop.
pub(super) fn legacy_command_response(result: SubmissionResult) -> String {
    match result {
        SubmissionResult::Response { content } => content,
        SubmissionResult::Ok { message } => message.unwrap_or_default(),
        SubmissionResult::Error { message } => format!("Error: {}", message),
        SubmissionResult::Suppressed
        | SubmissionResult::Interrupted
        | SubmissionResult::NeedApproval { .. } => String::new(),
    }
}

impl Agent {
    /// Handle job-related intents without turn tracking.
    pub(super) async fn handle_job_or_command(
        &self,
        intent: MessageIntent,
        message: &IncomingMessage,
    ) -> Result<SubmissionResult, Error> {
        // Send thinking status for non-trivial operations
        if let MessageIntent::CreateJob { .. } = &intent {
            let _ = self
                .channels
                .send_status(
                    &message.channel,
                    StatusUpdate::Thinking("Processing...".into()),
                    &message.metadata,
                )
                .await;
        }

        let response = match intent {
            MessageIntent::CreateJob {
                title,
                description,
                category,
            } => {
                self.handle_create_job(&message.user_id, title, description, category)
                    .await?
            }
            MessageIntent::CheckJobStatus { job_id } => {
                self.handle_check_status(&message.user_id, job_id).await?
            }
            MessageIntent::CancelJob { job_id } => {
                self.handle_cancel_job(&message.user_id, &job_id).await?
            }
            MessageIntent::ListJobs { filter } => {
                self.handle_list_jobs(&message.user_id, filter).await?
            }
            MessageIntent::HelpJob { job_id } => {
                self.handle_help_job(&message.user_id, &job_id).await?
            }
            MessageIntent::Command { command, args } => {
                self.handle_command(&command, &args, &message.channel)
                    .await?
            }
            _ => "Unknown intent".to_string(),
        };
        Ok(SubmissionResult::response(response))
    }

    async fn handle_create_job(
        &self,
        user_id: &str,
        title: String,
        description: String,
        category: Option<String>,
    ) -> Result<String, Error> {
        let job_id = self
            .scheduler
            .dispatch_job(user_id, &title, &description, None)
            .await?;

        // Set the dedicated category field (not stored in metadata)
        if let Some(cat) = category
            && let Err(e) = self
                .context_manager
                .update_context(job_id, |ctx| {
                    ctx.category = Some(cat);
                })
                .await
        {
            tracing::warn!(job_id = %job_id, "Failed to set job category: {}", e);
        }

        Ok(format!(
            "Created job: {}\nID: {}\n\nThe job has been scheduled and is now running.",
            title, job_id
        ))
    }

    async fn handle_check_status(
        &self,
        user_id: &str,
        job_id: Option<String>,
    ) -> Result<String, Error> {
        match job_id {
            Some(id) => {
                let uuid = Uuid::parse_str(&id)
                    .map_err(|_| crate::error::JobError::NotFound { id: Uuid::nil() })?;

                // Try DB first for persistent state, fall back to ContextManager.
                if let Some(store) = self.store()
                    && let Ok(Some(ctx)) = store.get_job(uuid).await
                {
                    return Ok(format!(
                        "Job: {}\nStatus: {:?}\nCreated: {}\nStarted: {}\nActual cost: {}",
                        ctx.title,
                        ctx.state,
                        ctx.created_at.format("%Y-%m-%d %H:%M:%S"),
                        ctx.started_at
                            .map(|t| t.format("%Y-%m-%d %H:%M:%S").to_string())
                            .unwrap_or_else(|| "Not started".to_string()),
                        ctx.actual_cost
                    ));
                }

                let ctx = self.context_manager.get_context(uuid).await?;
                if ctx.user_id != user_id {
                    return Err(crate::error::JobError::NotFound { id: uuid }.into());
                }

                Ok(format!(
                    "Job: {}\nStatus: {:?}\nCreated: {}\nStarted: {}\nActual cost: {}",
                    ctx.title,
                    ctx.state,
                    ctx.created_at.format("%Y-%m-%d %H:%M:%S"),
                    ctx.started_at
                        .map(|t| t.format("%Y-%m-%d %H:%M:%S").to_string())
                        .unwrap_or_else(|| "Not started".to_string()),
                    ctx.actual_cost
                ))
            }
            None => {
                // Show summary from DB for consistency with Jobs tab.
                if let Some(store) = self.store() {
                    let mut total = 0;
                    let mut in_progress = 0;
                    let mut completed = 0;
                    let mut failed = 0;
                    let mut stuck = 0;

                    if let Ok(s) = store.agent_job_summary().await {
                        total += s.total;
                        in_progress += s.in_progress;
                        completed += s.completed;
                        failed += s.failed;
                        stuck += s.stuck;
                    }
                    if let Ok(s) = store.sandbox_job_summary().await {
                        total += s.total;
                        in_progress += s.running;
                        completed += s.completed;
                        failed += s.failed + s.interrupted;
                    }

                    return Ok(format!(
                        "Jobs summary: Total: {} In Progress: {} Completed: {} Failed: {} Stuck: {}",
                        total, in_progress, completed, failed, stuck
                    ));
                }

                // Fallback to ContextManager if no DB.
                let summary = self.context_manager.summary_for(user_id).await;
                Ok(format!(
                    "Jobs summary: Total: {} In Progress: {} Completed: {} Failed: {} Stuck: {}",
                    summary.total,
                    summary.in_progress,
                    summary.completed,
                    summary.failed,
                    summary.stuck
                ))
            }
        }
    }

    async fn handle_cancel_job(&self, user_id: &str, job_id: &str) -> Result<String, Error> {
        let uuid = Uuid::parse_str(job_id)
            .map_err(|_| crate::error::JobError::NotFound { id: Uuid::nil() })?;

        let ctx = self.context_manager.get_context(uuid).await?;
        if ctx.user_id != user_id {
            return Err(crate::error::JobError::NotFound { id: uuid }.into());
        }

        // The context is mandatory even for jobs with no database record.
        // A failed lookup must not fall through to the generic status writer.
        let record = if let Some(store) = self.store() {
            store.get_sandbox_job(uuid).await?
        } else {
            None
        };
        let handle = match &self.deps.container_job_manager {
            Some(manager) => manager.get_handle(uuid).await,
            None => None,
        };
        if record.as_ref().is_some_and(|r| r.user_id != user_id)
            || handle.as_ref().is_some_and(|h| h.owner_id != user_id)
        {
            return Err(crate::error::JobError::NotFound { id: uuid }.into());
        }
        let retry = ctx.state == JobState::Cancelled
            && record
                .as_ref()
                .is_some_and(|r| matches!(r.status.as_str(), "running" | "creating"));
        if !ctx.state.is_parallel_blocking() && !retry {
            return Ok(format!(
                "Job {job_id} is {} and cannot be cancelled.",
                ctx.state
            ));
        }
        if record.is_some() || handle.is_some() {
            let external = record
                .as_ref()
                .is_some_and(|r| r.job_mode.starts_with("external:"));
            return Ok(self.cancel_chat_sandbox(uuid, external).await);
        }

        let mut stopped = self.scheduler.stop(uuid).await?;
        if let Some(ref manager) = self.deps.external_worker_manager {
            stopped |= manager.cancel_task(uuid).await;
        }
        if !stopped {
            return Ok(format!(
                "Job {job_id} has no active runtime; cancellation was not reported as successful."
            ));
        }

        self.sync_cancelled_context(uuid).await;
        // Ordinary agent jobs use the generic cancellation row. Sandbox rows
        // returned above, including their owner check and terminal fields.
        if let Some(store) = self.store()
            && store.get_sandbox_job(uuid).await?.is_none()
            && let Err(error) = store
                .update_job_status(uuid, JobState::Cancelled, Some("Cancelled by user"))
                .await
        {
            tracing::warn!(job_id = %uuid, "Failed to persist agent cancellation: {error}");
        }

        Ok(format!("Job {} has been cancelled.", job_id))
    }

    /// A deferred waiter can remove the handle during runtime teardown.
    /// Keep the original stop and its persistence in the same cancellation.
    async fn cancel_chat_sandbox(&self, id: Uuid, external: bool) -> String {
        let mut canceller = JobCanceller::new(Some(Arc::clone(&self.context_manager)));
        if external {
            if let Some(manager) = &self.deps.external_worker_manager {
                canceller = canceller.with_external_workers(Arc::clone(manager));
            }
        } else if let Some(manager) = &self.deps.container_job_manager {
            canceller = canceller.with_container_jobs(Arc::clone(manager));
        }
        if let Some(store) = self.store() {
            canceller = canceller.with_store(Arc::clone(store));
        }
        let report = match canceller.cancel(id, CancelPolicy::RequireRuntime).await {
            Ok(report) => report,
            Err(error) => return format!("Job {id} was not cancelled: {error}"),
        };
        if !report.persisted {
            return format!("Job {id} cancellation could not be persisted. Check the job status.");
        }
        if !report.context_synced {
            return format!(
                "Job {id} cancellation was saved but the live status could not be synchronized."
            );
        }
        format!("Job {id} has been cancelled.")
    }

    /// Move the in-memory context to `Cancelled` for a chat-command cancel.
    async fn sync_cancelled_context(&self, uuid: Uuid) {
        let _ = self
            .context_manager
            .update_context(uuid, |ctx| {
                if ctx.state == JobState::Cancelled {
                    Ok(())
                } else {
                    ctx.transition_to(JobState::Cancelled, Some("Cancelled by user".to_string()))
                }
            })
            .await;
    }

    async fn handle_list_jobs(
        &self,
        user_id: &str,
        _filter: Option<String>,
    ) -> Result<String, Error> {
        // List from DB for consistency with Jobs tab.
        if let Some(store) = self.store() {
            let agent_jobs = match store.list_agent_jobs().await {
                Ok(jobs) => jobs,
                Err(e) => {
                    tracing::warn!("Failed to list agent jobs: {}", e);
                    Vec::new()
                }
            };
            let sandbox_jobs = match store.list_sandbox_jobs().await {
                Ok(jobs) => jobs,
                Err(e) => {
                    tracing::warn!("Failed to list sandbox jobs: {}", e);
                    Vec::new()
                }
            };

            if agent_jobs.is_empty() && sandbox_jobs.is_empty() {
                return Ok("No jobs found.".to_string());
            }

            let mut output = String::from("Jobs:\n");
            for j in &agent_jobs {
                output.push_str(&format!("  {} - {} ({})\n", j.id, j.title, j.status));
            }
            for j in &sandbox_jobs {
                output.push_str(&format!("  {} - {} ({})\n", j.id, j.task, j.status));
            }
            return Ok(output);
        }

        // Fallback to ContextManager if no DB.
        let jobs = self.context_manager.all_jobs_for(user_id).await;
        if jobs.is_empty() {
            return Ok("No jobs found.".to_string());
        }

        let mut output = String::from("Jobs:\n");
        for job_id in jobs {
            if let Ok(ctx) = self.context_manager.get_context(job_id).await {
                output.push_str(&format!("  {} - {} ({:?})\n", job_id, ctx.title, ctx.state));
            }
        }
        Ok(output)
    }

    async fn handle_help_job(&self, user_id: &str, job_id: &str) -> Result<String, Error> {
        let uuid = Uuid::parse_str(job_id)
            .map_err(|_| crate::error::JobError::NotFound { id: Uuid::nil() })?;

        let ctx = self.context_manager.get_context(uuid).await?;
        if ctx.user_id != user_id {
            return Err(crate::error::JobError::NotFound { id: uuid }.into());
        }

        if ctx.state == crate::context::JobState::Stuck {
            // Attempt recovery
            self.context_manager
                .update_context(uuid, |ctx| ctx.attempt_recovery())
                .await?
                .map_err(|s| crate::error::JobError::ContextError {
                    id: uuid,
                    reason: s,
                })?;

            // Reschedule
            self.scheduler.schedule(uuid).await?;

            Ok(format!(
                "Job {} was stuck. Attempting recovery (attempt #{}).",
                job_id,
                ctx.repair_attempts + 1
            ))
        } else {
            Ok(format!(
                "Job {} is not stuck (current state: {:?}). No help needed.",
                job_id, ctx.state
            ))
        }
    }

    /// Show job status inline — either all jobs (no id) or a specific job.
    pub(super) async fn process_job_status(
        &self,
        user_id: &str,
        job_id: Option<&str>,
    ) -> Result<SubmissionResult, Error> {
        match self
            .handle_check_status(user_id, job_id.map(|s| s.to_string()))
            .await
        {
            Ok(text) => Ok(SubmissionResult::response(text)),
            Err(e) => Ok(SubmissionResult::error(format!("Job status error: {}", e))),
        }
    }

    /// Cancel a job by ID.
    pub(super) async fn process_job_cancel(
        &self,
        user_id: &str,
        job_id: &str,
    ) -> Result<SubmissionResult, Error> {
        match self.handle_cancel_job(user_id, job_id).await {
            Ok(text) => Ok(SubmissionResult::response(text)),
            Err(e) => Ok(SubmissionResult::error(format!("Cancel error: {}", e))),
        }
    }

    /// Trigger a manual heartbeat check.
    pub(super) async fn process_heartbeat(&self) -> Result<SubmissionResult, Error> {
        let Some(workspace) = self.workspace() else {
            return Ok(SubmissionResult::error(
                "Heartbeat requires a workspace (database must be connected).",
            ));
        };

        let runner = crate::agent::HeartbeatRunner::new(
            crate::agent::HeartbeatConfig::default(),
            crate::workspace::hygiene::HygieneConfig::default(),
            workspace.clone(),
            self.llm().clone(),
        );

        match runner.check_heartbeat().await {
            crate::agent::HeartbeatResult::Ok => Ok(SubmissionResult::ok_with_message(
                "Heartbeat: all clear, nothing needs attention.",
            )),
            crate::agent::HeartbeatResult::NeedsAttention(msg) => Ok(SubmissionResult::response(
                format!("Heartbeat findings:\n\n{}", msg),
            )),
            crate::agent::HeartbeatResult::Skipped => Ok(SubmissionResult::ok_with_message(
                "Heartbeat skipped: no HEARTBEAT.md checklist found in workspace.",
            )),
            crate::agent::HeartbeatResult::Failed(err) => Ok(SubmissionResult::error(format!(
                "Heartbeat failed: {}",
                err
            ))),
        }
    }

    /// Summarize the current thread's conversation.
    pub(super) async fn process_summarize(
        &self,
        session: Arc<Mutex<Session>>,
        thread_id: Uuid,
    ) -> Result<SubmissionResult, Error> {
        let messages = {
            let sess = session.lock().await;
            let thread = sess
                .threads
                .get(&thread_id)
                .ok_or_else(|| Error::from(crate::error::JobError::NotFound { id: thread_id }))?;
            thread.messages()
        };

        if messages.is_empty() {
            return Ok(SubmissionResult::ok_with_message(
                "Nothing to summarize (empty thread).",
            ));
        }

        // Build a summary prompt with the conversation
        let mut context = Vec::new();
        context.push(ChatMessage::system(
            "Summarize the conversation so far in 3-5 concise bullet points. \
             Focus on decisions made, actions taken, and key outcomes. \
             Be brief and factual.",
        ));
        // Include the conversation messages (truncate to last 20 to avoid context overflow)
        let start = if messages.len() > 20 {
            messages.len() - 20
        } else {
            0
        };
        context.extend_from_slice(&messages[start..]);
        context.push(ChatMessage::user("Summarize this conversation."));

        let request = crate::llm::CompletionRequest::new(context)
            .with_max_tokens(512)
            .with_temperature(0.3);

        let reasoning =
            Reasoning::new(self.llm().clone()).with_model_name(self.llm().active_model_name());
        match reasoning.complete(request).await {
            Ok((text, _usage)) => Ok(SubmissionResult::response(format!(
                "Thread Summary:\n\n{}",
                text.trim()
            ))),
            Err(e) => Ok(SubmissionResult::error(format!("Summarize failed: {}", e))),
        }
    }

    /// Suggest next steps based on the current thread.
    pub(super) async fn process_suggest(
        &self,
        session: Arc<Mutex<Session>>,
        thread_id: Uuid,
    ) -> Result<SubmissionResult, Error> {
        let messages = {
            let sess = session.lock().await;
            let thread = sess
                .threads
                .get(&thread_id)
                .ok_or_else(|| Error::from(crate::error::JobError::NotFound { id: thread_id }))?;
            thread.messages()
        };

        if messages.is_empty() {
            return Ok(SubmissionResult::ok_with_message(
                "Nothing to suggest from (empty thread).",
            ));
        }

        let mut context = Vec::new();
        context.push(ChatMessage::system(
            "Based on the conversation so far, suggest 2-4 concrete next steps the user could take. \
             Be actionable and specific. Format as a numbered list.",
        ));
        let start = if messages.len() > 20 {
            messages.len() - 20
        } else {
            0
        };
        context.extend_from_slice(&messages[start..]);
        context.push(ChatMessage::user("What should I do next?"));

        let request = crate::llm::CompletionRequest::new(context)
            .with_max_tokens(512)
            .with_temperature(0.5);

        let reasoning =
            Reasoning::new(self.llm().clone()).with_model_name(self.llm().active_model_name());
        match reasoning.complete(request).await {
            Ok((text, _usage)) => Ok(SubmissionResult::response(format!(
                "Suggested Next Steps:\n\n{}",
                text.trim()
            ))),
            Err(e) => Ok(SubmissionResult::error(format!("Suggest failed: {}", e))),
        }
    }

    /// Handle system commands that bypass thread-state checks entirely.
    pub(super) async fn handle_system_command(
        &self,
        command: &str,
        args: &[String],
        channel: &str,
    ) -> Result<SubmissionResult, Error> {
        match command {
            "help" => Ok(SubmissionResult::response(concat!(
                "System:\n",
                "  /help             Show this help\n",
                "  /model [name]     Show or switch the active model\n",
                "  /version          Show version info\n",
                "  /tools            List available tools\n",
                "  /debug            Toggle debug mode\n",
                "  /ping             Connectivity check\n",
                "\n",
                "Jobs:\n",
                "  /job <desc>       Create a new job\n",
                "  /status [id]      Check job status\n",
                "  /cancel <id>      Cancel a job\n",
                "  /list             List all jobs\n",
                "\n",
                "Session:\n",
                "  /undo             Undo last turn\n",
                "  /redo             Redo undone turn\n",
                "  /compact          Compress context window\n",
                "  /clear            Clear current thread\n",
                "  /interrupt        Stop current operation\n",
                "  /new              New conversation thread\n",
                "  /thread <id>      Switch to thread\n",
                "  /resume <id>      Resume from checkpoint\n",
                "\n",
                "Skills:\n",
                "  /skills             List installed skills\n",
                "  /skills search <q>  Search ClawHub registry\n",
                "  /cavepony [mode]    Use Cavepony for this turn\n",
                "  /normal             Bypass Cavepony for this turn\n",
                "\n",
                "Agent:\n",
                "  /heartbeat        Run heartbeat check\n",
                "  /summarize        Summarize current thread\n",
                "  /suggest          Suggest next steps\n",
                "  /restart          Gracefully restart the process\n",
                "\n",
                "  /quit             Exit",
            ))),

            "ping" => Ok(SubmissionResult::response("pong!")),

            "restart" => {
                tracing::info!("[commands::restart] Restart command received");
                // Channel authorization check: restart is only available via web interface
                if channel != "gateway" {
                    tracing::warn!(
                        "[commands::restart] Restart rejected: not from gateway channel (from: {})",
                        channel
                    );
                    return Ok(SubmissionResult::error(
                        "Restart is only available through the web interface with explicit user confirmation. \
                         Use the Restart button in the UI."
                            .to_string(),
                    ));
                }
                // Environment check: restart is only available in Docker containers
                let in_docker = crate::config::helpers::env_or_override("LUNARWING_IN_DOCKER")
                    .map(|v| v.to_lowercase() == "true")
                    .unwrap_or(false);

                tracing::debug!("[commands::restart] LUNARWING_IN_DOCKER={}", in_docker);

                if !in_docker {
                    tracing::warn!(
                        "[commands::restart] Restart rejected: not in Docker environment"
                    );
                    return Ok(SubmissionResult::error(
                        "Restart is not available in this environment. \
                         The LUNARWING_IN_DOCKER environment variable (or legacy IRONCLAW_IN_DOCKER) must be set to 'true' for Docker deployments."
                            .to_string(),
                    ));
                }

                // Execute restart tool directly (don't dispatch as a job for LLM planning)
                // This ensures the tool runs immediately without LLM involvement
                use crate::tools::Tool;
                let tool = crate::tools::builtin::RestartTool;
                let params = serde_json::json!({});

                // Create a minimal JobContext for the tool
                let dummy_ctx =
                    crate::context::JobContext::with_user("system", "Restart", "Graceful restart");

                match tool.execute(params, &dummy_ctx).await {
                    Ok(output) => {
                        tracing::info!("[commands::restart] RestartTool executed successfully");
                        // Extract text from the ToolOutput result
                        let response = match output.result {
                            serde_json::Value::String(s) => s,
                            _ => output.result.to_string(),
                        };
                        Ok(SubmissionResult::response(response))
                    }
                    Err(e) => {
                        tracing::error!(
                            "[commands::restart] RestartTool execution failed: {:?}",
                            e
                        );
                        Ok(SubmissionResult::error(format!("Restart failed: {}", e)))
                    }
                }
            }

            "version" => Ok(SubmissionResult::response(format!(
                "{} v{}",
                env!("CARGO_PKG_NAME"),
                env!("CARGO_PKG_VERSION")
            ))),

            "tools" => {
                let tools = self.tools().list().await;
                Ok(SubmissionResult::response(format!(
                    "Available tools: {}",
                    tools.join(", ")
                )))
            }

            "debug" => {
                // Debug toggle is handled client-side in the REPL.
                // For non-REPL channels, just acknowledge.
                Ok(SubmissionResult::ok_with_message(
                    "Debug toggle is handled by your client.",
                ))
            }

            "skills" => {
                if args.first().map(|s| s.as_str()) == Some("search") {
                    let query = args[1..].join(" ");
                    if query.is_empty() {
                        return Ok(SubmissionResult::error("Usage: /skills search <query>"));
                    }
                    self.handle_skills_search(&query).await
                } else if args.is_empty() {
                    self.handle_skills_list().await
                } else {
                    Ok(SubmissionResult::error(
                        "Usage: /skills or /skills search <query>",
                    ))
                }
            }

            "model" => {
                let current = self.llm().active_model_name();

                if args.is_empty() {
                    // Show current model and list available models
                    let mut out = format!("Active model: {}\n", current);
                    match self.llm().list_models().await {
                        Ok(models) if !models.is_empty() => {
                            out.push_str("\nAvailable models:\n");
                            for m in &models {
                                let marker = if *m == current { " (active)" } else { "" };
                                out.push_str(&format!("  {}{}\n", m, marker));
                            }
                            out.push_str("\nUse /model <name> to switch.");
                        }
                        Ok(_) => {
                            out.push_str(
                                "\nCould not fetch model list. Use /model <name> to switch.",
                            );
                        }
                        Err(e) => {
                            out.push_str(&format!(
                                "\nCould not fetch models: {}. Use /model <name> to switch.",
                                e
                            ));
                        }
                    }
                    Ok(SubmissionResult::response(out))
                } else {
                    let requested = &args[0];

                    // Validate the model exists
                    match self.llm().list_models().await {
                        Ok(models) if !models.is_empty() => {
                            if !models.iter().any(|m| m == requested) {
                                return Ok(SubmissionResult::error(format!(
                                    "Unknown model: {}. Available models:\n  {}",
                                    requested,
                                    models.join("\n  ")
                                )));
                            }
                        }
                        Ok(_) => {
                            // Empty model list, can't validate but try anyway
                        }
                        Err(e) => {
                            tracing::warn!("Could not fetch model list for validation: {}", e);
                        }
                    }

                    match self.llm().set_model(requested) {
                        Ok(()) => {
                            // Persist the model choice so it survives restarts.
                            self.persist_selected_model(requested).await;
                            Ok(SubmissionResult::response(format!(
                                "Switched model to: {}",
                                requested
                            )))
                        }
                        Err(e) => Ok(SubmissionResult::error(format!(
                            "Failed to switch model: {}",
                            e
                        ))),
                    }
                }
            }

            _ => Ok(SubmissionResult::error(format!(
                "Unknown command: {}. Try /help",
                command
            ))),
        }
    }

    /// List installed skills.
    async fn handle_skills_list(&self) -> Result<SubmissionResult, Error> {
        let Some(registry) = self.skill_registry() else {
            return Ok(SubmissionResult::error("Skills system not enabled."));
        };

        let guard = match registry.read() {
            Ok(g) => g,
            Err(e) => {
                return Ok(SubmissionResult::error(format!(
                    "Skill registry lock error: {}",
                    e
                )));
            }
        };

        let skills = guard.skills();
        if skills.is_empty() {
            return Ok(SubmissionResult::response(
                "No skills installed.\n\nUse /skills search <query> to find skills on ClawHub.",
            ));
        }

        let mut out = String::from("Installed skills:\n\n");
        for s in skills {
            let desc = if s.manifest.description.chars().count() > 60 {
                let truncated: String = s.manifest.description.chars().take(57).collect();
                format!("{}...", truncated)
            } else {
                s.manifest.description.clone()
            };
            out.push_str(&format!(
                "  {:<24} v{:<10} [{}]  {}\n",
                s.manifest.name, s.manifest.version, s.trust, desc,
            ));
        }
        out.push_str("\nUse /skills search <query> to find more on ClawHub.");

        Ok(SubmissionResult::response(out))
    }

    /// Search ClawHub for skills.
    async fn handle_skills_search(&self, query: &str) -> Result<SubmissionResult, Error> {
        let catalog = match self.skill_catalog() {
            Some(c) => c,
            None => {
                return Ok(SubmissionResult::error("Skill catalog not available."));
            }
        };

        let outcome = catalog.search(query).await;

        // Enrich top results with detail data (stars, downloads, owner)
        let mut entries = outcome.results;
        catalog.enrich_search_results(&mut entries, 5).await;

        let mut out = format!("ClawHub results for \"{}\":\n\n", query);

        if entries.is_empty() {
            if let Some(ref err) = outcome.error {
                out.push_str(&format!("  (registry error: {})\n", err));
            } else {
                out.push_str("  No results found.\n");
            }
        } else {
            for entry in &entries {
                let owner_str = entry
                    .owner
                    .as_deref()
                    .map(|o| format!("  by {}", o))
                    .unwrap_or_default();

                let stats_parts: Vec<String> = [
                    entry.stars.map(|s| format!("{} stars", s)),
                    entry.downloads.map(|d| format_count(d, "downloads")),
                ]
                .into_iter()
                .flatten()
                .collect();
                let stats_str = if stats_parts.is_empty() {
                    String::new()
                } else {
                    format!("  {}", stats_parts.join("  "))
                };

                out.push_str(&format!(
                    "  {:<24} v{:<10}{}{}\n",
                    entry.name, entry.version, owner_str, stats_str,
                ));
                if !entry.description.is_empty() {
                    out.push_str(&format!("    {}\n\n", entry.description));
                }
            }
        }

        // Show matching installed skills
        if let Some(registry) = self.skill_registry()
            && let Ok(guard) = registry.read()
        {
            let query_lower = query.to_lowercase();
            let matches: Vec<_> = guard
                .skills()
                .iter()
                .filter(|s| {
                    s.manifest.name.to_lowercase().contains(&query_lower)
                        || s.manifest.description.to_lowercase().contains(&query_lower)
                })
                .collect();

            if !matches.is_empty() {
                out.push_str(&format!("Installed skills matching \"{}\":\n", query));
                for s in &matches {
                    out.push_str(&format!(
                        "  {:<24} v{:<10} [{}]\n",
                        s.manifest.name, s.manifest.version, s.trust,
                    ));
                }
            }
        }

        Ok(SubmissionResult::response(out))
    }

    /// Handle legacy command routing from the Router (job commands that go through
    /// process_user_input -> router -> handle_job_or_command -> here).
    pub(super) async fn handle_command(
        &self,
        command: &str,
        args: &[String],
        channel: &str,
    ) -> Result<String, Error> {
        // System commands are now handled directly via Submission::SystemCommand,
        // but the router may still send us unknown /commands.
        let result = self.handle_system_command(command, args, channel).await?;
        Ok(legacy_command_response(result))
    }

    /// Persist the selected model to the settings store (DB and/or TOML config).
    ///
    /// Best-effort: logs warnings on failure but does not propagate errors,
    /// since the in-memory model switch already succeeded.
    async fn persist_selected_model(&self, model: &str) {
        // 1. Persist to DB if available.
        if let Some(store) = self.store() {
            let value = serde_json::Value::String(model.to_string());
            if let Err(e) = store
                .set_setting(self.owner_id(), "selected_model", &value)
                .await
            {
                tracing::warn!("Failed to persist model to DB: {}", e);
            } else {
                tracing::debug!("Persisted selected_model to DB: {}", model);
            }
        } else {
            tracing::warn!("No database store available — model choice will not persist to DB");
        }

        // 2. Update .env and TOML config file (sync I/O in spawn_blocking).
        let model_owned = model.to_string();
        let backend = self.deps.llm_backend.clone();
        if let Err(e) = tokio::task::spawn_blocking(move || {
            // 2a. Update the backend-specific model env var in ~/.lunarwing/.env.
            //
            // Env vars have the HIGHEST priority in LlmConfig::resolve_model()
            // (env var > TOML > DB > default). If the .env file has e.g.
            // LUNARWING_CLOUD_MODEL=old-model, it shadows everything else. We must
            // update this var or the /model change is invisible on restart.
            let registry = crate::llm::ProviderRegistry::load();
            let model_env = registry.model_env_var(&backend);
            let env_var_prefix = format!("{}=", model_env);

            // Only update the .env file if the var is actually set there
            // (avoid injecting new vars the user never configured).
            let env_path = crate::bootstrap::lunarwing_env_path();
            let env_has_var = std::fs::read_to_string(&env_path)
                .ok()
                .is_some_and(|content| {
                    content.lines().any(|line| {
                        let trimmed = line.trim_start();
                        !trimmed.starts_with('#') && trimmed.starts_with(&env_var_prefix)
                    })
                });
            if env_has_var {
                if let Err(e) = crate::bootstrap::upsert_bootstrap_var(model_env, &model_owned) {
                    tracing::warn!("Failed to update {} in .env: {}", model_env, e);
                } else {
                    tracing::debug!("Updated {} in .env to {}", model_env, model_owned);
                }
            }

            // 2b. Update (or create) the TOML config file.
            //
            // The TOML overlay has higher priority than DB settings on
            // startup, so it MUST stay in sync with the DB.
            let toml_path = crate::settings::Settings::default_toml_path();
            match crate::settings::Settings::load_toml(&toml_path) {
                Ok(Some(mut settings)) => {
                    settings.selected_model = Some(model_owned);
                    if let Err(e) = settings.save_toml(&toml_path) {
                        tracing::warn!("Failed to persist model to config.toml: {}", e);
                    }
                }
                Ok(None) => {
                    // No config file yet — create one so the model choice
                    // survives restarts even when the DB is unavailable.
                    let settings = crate::settings::Settings {
                        selected_model: Some(model_owned),
                        ..Default::default()
                    };
                    if let Err(e) = settings.save_toml(&toml_path) {
                        tracing::warn!("Failed to create config.toml for model persistence: {}", e);
                    }
                }
                Err(e) => {
                    tracing::warn!("Failed to load config.toml for model persistence: {}", e);
                }
            }
        })
        .await
        {
            tracing::warn!("Model persistence task failed: {}", e);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{QUIT_REFUSED_MESSAGE, quit_refusal};

    #[cfg(feature = "libsql")]
    mod chat_cancel {
        use std::sync::Arc;

        use chrono::Utc;
        use uuid::Uuid;

        use crate::agent::Agent;
        use crate::channels::ChannelManager;
        use crate::context::{ContextManager, JobState};
        use crate::history::SandboxJobRecord;
        use crate::orchestrator::job_manager::{ContainerJobConfig, ContainerJobManager};
        use crate::orchestrator::{ExternalWorkerManager, TokenStore};
        use crate::tools::Tool;

        struct Fixture {
            agent: Agent,
            contexts: Arc<ContextManager>,
            jm: Arc<ContainerJobManager>,
            store: Arc<dyn crate::db::Database>,
            job_id: Uuid,
            db: crate::testing::FaultInjectingTestDb,
        }

        impl Fixture {
            async fn new(with_context: bool) -> Self {
                let db = crate::testing::FaultInjectingTestDb::new().await;
                let store = db.database();
                let contexts = Arc::new(ContextManager::new(5));
                let jm = Arc::new(ContainerJobManager::new(
                    ContainerJobConfig::default(),
                    TokenStore::new(),
                ));
                jm.use_docker_for_test(
                    bollard::Docker::connect_with_http(
                        "http://127.0.0.1:1",
                        1,
                        bollard::API_DEFAULT_VERSION,
                    )
                    .unwrap(),
                )
                .await;
                let job_id = Uuid::new_v4();
                store
                    .save_sandbox_job(&SandboxJobRecord {
                        id: job_id,
                        task: "chat cancellation".into(),
                        status: "running".into(),
                        user_id: "owner".into(),
                        project_dir: String::new(),
                        success: None,
                        failure_reason: None,
                        created_at: Utc::now(),
                        started_at: Some(Utc::now()),
                        completed_at: None,
                        credential_grants_json: "[]".into(),
                        job_mode: "worker".into(),
                    })
                    .await
                    .unwrap();
                if with_context {
                    contexts
                        .register_sandbox_job(job_id, "owner", "chat cancellation", "test")
                        .await
                        .unwrap();
                }
                jm.containers.write().await.insert(
                    job_id,
                    crate::orchestrator::job_manager::ContainerHandle {
                        job_id,
                        container_id: "chat-cancel-container".into(),
                        state: crate::orchestrator::job_manager::ContainerState::Running,
                        mode: crate::orchestrator::job_manager::JobMode::Worker,
                        owner_id: "owner".into(),
                        mcp_servers: Vec::new(),
                        created_at: Utc::now(),
                        project_dir: None,
                        task_description: "chat cancellation".into(),
                        last_worker_status: None,
                        worker_iteration: 0,
                        completion_event: None,
                        completion_result: None,
                        stop_claimed: false,
                        harness: None,
                    },
                );
                let mut harness = crate::testing::TestHarnessBuilder::new()
                    .with_db(store.clone())
                    .build()
                    .await;
                harness.deps.container_job_manager = Some(jm.clone());
                let agent = Agent::new(
                    crate::config::AgentConfig::for_testing(),
                    harness.deps,
                    Arc::new(ChannelManager::new()),
                    None,
                    None,
                    None,
                    Some(contexts.clone()),
                    None,
                );
                Self {
                    agent,
                    contexts,
                    jm,
                    store,
                    job_id,
                    db,
                }
            }

            async fn cancel(&self, user: &str) -> Result<String, crate::error::Error> {
                self.agent
                    .handle_cancel_job(user, &self.job_id.to_string())
                    .await
            }

            async fn assert_cancelled_after_eviction(&self) {
                self.contexts.remove_job(self.job_id).await.unwrap();
                let status = crate::tools::builtin::JobStatusTool::new(self.contexts.clone())
                    .with_store(self.store.clone())
                    .execute(
                        serde_json::json!({"job_id": self.job_id.to_string()}),
                        &crate::context::JobContext::with_user("owner", "test", "test"),
                    )
                    .await
                    .unwrap();
                assert_eq!(status.result["source"], "database");
                assert_eq!(status.result["status"], "cancelled");
                assert_eq!(status.result["success"], false);
                assert!(status.result["completed_at"].is_string());
            }
        }

        #[tokio::test]
        async fn container_cancel_persists_and_survives_eviction() {
            let fixture = Fixture::new(true).await;
            let response = fixture.cancel("owner").await.unwrap();
            assert!(response.contains("has been cancelled"));
            assert!(
                fixture
                    .jm
                    .get_handle(fixture.job_id)
                    .await
                    .unwrap()
                    .stop_claimed
            );
            assert_eq!(
                fixture
                    .contexts
                    .get_context(fixture.job_id)
                    .await
                    .unwrap()
                    .state,
                JobState::Cancelled
            );
            fixture.assert_cancelled_after_eviction().await;
        }

        #[tokio::test]
        async fn missing_context_and_wrong_owner_do_not_cancel() {
            let missing = Fixture::new(false).await;
            assert!(missing.cancel("owner").await.is_err());
            assert!(
                !missing
                    .jm
                    .get_handle(missing.job_id)
                    .await
                    .unwrap()
                    .stop_claimed
            );

            let wrong = Fixture::new(true).await;
            assert!(wrong.cancel("other").await.is_err());
            wrong
                .db
                .execute_batch("UPDATE agent_jobs SET user_id = 'other'")
                .await;
            assert!(wrong.cancel("owner").await.is_err());
            assert!(
                !wrong
                    .jm
                    .get_handle(wrong.job_id)
                    .await
                    .unwrap()
                    .stop_claimed
            );
            assert_eq!(
                wrong
                    .contexts
                    .get_context(wrong.job_id)
                    .await
                    .unwrap()
                    .state,
                JobState::InProgress
            );
        }

        #[tokio::test]
        async fn store_read_failure_does_not_claim_or_acknowledge() {
            let fixture = Fixture::new(true).await;
            fixture
                .db
                .execute_batch("ALTER TABLE agent_jobs RENAME TO agent_jobs_unavailable")
                .await;
            assert!(fixture.cancel("owner").await.is_err());
            assert!(
                !fixture
                    .jm
                    .get_handle(fixture.job_id)
                    .await
                    .unwrap()
                    .stop_claimed
            );
            assert_eq!(
                fixture
                    .contexts
                    .get_context(fixture.job_id)
                    .await
                    .unwrap()
                    .state,
                JobState::InProgress
            );
        }

        #[tokio::test(start_paused = true)]
        async fn deferred_cleanup_agrees_with_chat_cancellation() {
            let fixture = Fixture::new(true).await;
            assert!(
                fixture
                    .cancel("owner")
                    .await
                    .unwrap()
                    .contains("has been cancelled")
            );
            let (tx, mut rx) = tokio::sync::mpsc::channel(1);
            let mut ctx = crate::context::JobContext::with_user("owner", "gateway", "test");
            ctx.metadata = serde_json::json!({
                "notify_channel": "gateway",
                "notify_user": "owner",
                "notify_thread_id": "thread-1",
            });
            let reply = crate::agent::job_monitor::DeferredReply::reserve(&ctx, &tx).unwrap();
            crate::tools::builtin::job::deliver_sandbox_result(
                reply,
                fixture.job_id,
                fixture.jm.clone(),
                fixture.contexts.clone(),
                Some(fixture.store.clone()),
            )
            .await;
            assert!(fixture.jm.get_handle(fixture.job_id).await.is_none());
            assert!(rx.recv().await.unwrap().content.contains("cancelled"));
            fixture.assert_cancelled_after_eviction().await;
        }

        #[tokio::test]
        async fn external_cancel_does_not_cancel_another_owners_task() {
            let mut fixture = Fixture::new(true).await;
            fixture
                .store
                .update_sandbox_job_mode(fixture.job_id, "external:opencode")
                .await
                .unwrap();
            let external = Arc::new(ExternalWorkerManager::new(vec![
                crate::config::ExternalWorkerConfig::test_config(
                    "opencode",
                    "ws://127.0.0.1:9/ws/agent",
                ),
            ]));
            let other_job = Uuid::new_v4();
            external
                .reserve_task(other_job, "opencode", "other")
                .await
                .unwrap();
            fixture.agent.deps.external_worker_manager = Some(external.clone());
            assert!(fixture.cancel("other").await.is_err());
            assert!(external.is_task_active(other_job).await);
            assert!(external.cancel_reason_for_test(other_job).await.is_none());

            external
                .reserve_task(fixture.job_id, "opencode", "owner")
                .await
                .unwrap();
            assert!(
                fixture
                    .cancel("owner")
                    .await
                    .unwrap()
                    .contains("has been cancelled")
            );
            assert!(
                !fixture
                    .jm
                    .get_handle(fixture.job_id)
                    .await
                    .unwrap()
                    .stop_claimed
            );
            assert!(
                external
                    .cancel_reason_for_test(fixture.job_id)
                    .await
                    .is_some()
            );
            assert_eq!(
                fixture
                    .contexts
                    .get_context(fixture.job_id)
                    .await
                    .unwrap()
                    .state,
                JobState::Cancelled
            );
            fixture.assert_cancelled_after_eviction().await;
            assert!(external.is_task_active(other_job).await);
            assert!(external.cancel_reason_for_test(other_job).await.is_none());
        }

        #[tokio::test]
        async fn missing_row_does_not_cancel_another_owners_external_task() {
            let mut fixture = Fixture::new(true).await;
            fixture
                .store
                .delete_sandbox_job_cascade(fixture.job_id)
                .await
                .unwrap();
            let external = Arc::new(ExternalWorkerManager::new(vec![
                crate::config::ExternalWorkerConfig::test_config(
                    "opencode",
                    "ws://127.0.0.1:9/ws/agent",
                ),
            ]));
            external
                .reserve_task(fixture.job_id, "opencode", "owner")
                .await
                .unwrap();
            fixture.agent.deps.external_worker_manager = Some(external.clone());
            assert!(fixture.cancel("other").await.is_err());
            assert!(
                external
                    .cancel_reason_for_test(fixture.job_id)
                    .await
                    .is_none()
            );
        }

        #[tokio::test]
        async fn persistence_failure_is_not_acknowledged_as_success() {
            let fixture = Fixture::new(true).await;
            fixture
                .db
                .execute_batch("CREATE TRIGGER reject_cancel BEFORE UPDATE OF status ON agent_jobs BEGIN SELECT RAISE(ABORT, 'fixture pause'); END")
                .await;
            let response = fixture.cancel("owner").await.unwrap();
            assert!(response.contains("could not be persisted"), "{response}");
            assert!(!response.contains("has been cancelled"));
            assert!(
                fixture
                    .jm
                    .get_handle(fixture.job_id)
                    .await
                    .unwrap()
                    .stop_claimed
            );
            fixture.db.execute_batch("DROP TRIGGER reject_cancel").await;
            fixture.jm.cleanup_job(fixture.job_id).await;
            assert!(
                fixture
                    .cancel("owner")
                    .await
                    .unwrap()
                    .contains("has been cancelled")
            );
            fixture.assert_cancelled_after_eviction().await;
        }
    }

    #[test]
    fn quit_refused_for_gateway_and_unix_socket_repl() {
        for channel in [
            crate::channels::GATEWAY_CHANNEL,
            crate::channels::UNIX_SOCKET_REPL_CHANNEL,
            "Gateway",
            "UNIX_SOCKET_REPL",
        ] {
            let refusal = quit_refusal(channel);
            assert_eq!(refusal, Some(QUIT_REFUSED_MESSAGE), "{channel}: refused"); // safety: test-only assertion
        }
        assert!(QUIT_REFUSED_MESSAGE.contains("cannot stop")); // safety: test-only assertion
    }

    #[test]
    fn quit_permitted_for_local_repl_and_other_channels() {
        // The in-process REPL (`ReplChannel`) owns the process: `/quit` still exits.
        for channel in [
            "repl",
            "cli",
            "http",
            "signal",
            "xmpp",
            "test",
            "",
            "gateway2",
            "unix_socket",
        ] {
            assert_eq!(quit_refusal(channel), None, "{channel}: permitted"); // safety: test-only assertion
        }
    }
}
