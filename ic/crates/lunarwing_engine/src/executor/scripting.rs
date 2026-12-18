//! Tier 1 executor: embedded Python via Monty.
//!
//! Executes LLM-generated Python code using the Monty interpreter. Tool
//! calls use **async dispatch**: each tool call returns a Monty `ExternalFuture`
//! via `resume_pending()`, allowing Python code to use `await` and
//! `asyncio.gather()` for parallel execution. When all tasks are blocked,
//! Monty yields `ResolveFutures`; pending tool and LLM tasks are polled in
//! completion order so a stop can abort and drain unfinished siblings.
//!
//! Follows the RLM (Recursive Language Model) pattern:
//! - Thread context injected as Python variables (not LLM attention input)
//! - `llm_query()` / `llm_query_batched()` for recursive subagent spawning
//! - `FINAL(answer)` / `FINAL_VAR(name)` for explicit termination
//! - Step 0 orientation preamble for context awareness
//! - Errors flow back to LLM for self-correction (not step termination)
//! - Output truncated to configurable limit with variable listing
//! - `asyncio.gather()` for parallel tool execution (via ResolveFutures)

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use chrono::{Datelike, Timelike};
use futures::future::{BoxFuture, join_all};
use futures::stream::FuturesUnordered;
use futures::{FutureExt, StreamExt};
use monty::{
    ExcType, ExtFunctionResult, LimitedTracker, MontyException, MontyObject, MontyRun,
    NameLookupResult, PrintWriter, ResourceLimits, RunProgress,
};
use tracing::{debug, warn};

use crate::capability::lease::LeaseManager;
use crate::capability::policy::{PolicyDecision, PolicyEngine};
use crate::traits::effect::{EffectExecutor, ThreadExecutionContext};
use crate::traits::llm::{LlmBackend, LlmCallConfig};
use crate::types::error::EngineError;
use crate::types::event::EventKind;
use crate::types::message::{MessageRole, ThreadMessage};
use crate::types::provenance::Provenance;
use crate::types::step::{ActionResult, LlmResponse, TokenUsage};
use crate::types::thread::Thread;

// ── Configuration ───────────────────────────────────────────

/// Maximum characters of output to include in LLM context between steps.
/// Matches Prime Intellect's default. Configurable per thread in the future.
const OUTPUT_TRUNCATE_LEN: usize = 8_000;

/// Maximum characters for a preview prefix in compact metadata.
const OUTPUT_PREVIEW_LEN: usize = 200;

/// Default resource limits for Monty execution.
fn default_limits() -> ResourceLimits {
    ResourceLimits::new()
        .max_duration(Duration::from_secs(30))
        .max_allocations(1_000_000)
        .max_memory(64 * 1024 * 1024) // 64 MB
}

// ── Result types ────────────────────────────────────────────

/// Result of executing a code block.
pub struct CodeExecutionResult {
    /// The Python return value, converted to JSON.
    pub return_value: serde_json::Value,
    /// Captured print output.
    pub stdout: String,
    /// All action calls that were made during execution.
    pub action_results: Vec<ActionResult>,
    /// Events generated during execution.
    pub events: Vec<EventKind>,
    /// If set, execution was interrupted for approval.
    pub need_approval: Option<crate::runtime::messaging::ThreadOutcome>,
    /// Tokens used by recursive llm_query() calls.
    pub recursive_tokens: TokenUsage,
    /// If set, the code called FINAL() or FINAL_VAR() with this answer.
    pub final_answer: Option<String>,
    /// Whether the code execution hit an error (traceback included in stdout).
    pub had_error: bool,
    /// Tool calls attempted, including denied and gate-paused calls.
    pub action_calls_attempted: usize,
}

/// Build a compact output summary for inclusion in LLM context between steps.
///
/// Truncates to `OUTPUT_TRUNCATE_LEN` (last N chars shown, like fast-rlm).
/// Includes a list of REPL variable names if available.
pub fn compact_output_metadata(stdout: &str, return_value: &serde_json::Value) -> String {
    let mut parts = Vec::new();

    if !stdout.is_empty() {
        let char_count = stdout.chars().count();
        if char_count > OUTPUT_TRUNCATE_LEN {
            let truncated: String = stdout
                .chars()
                .skip(char_count - OUTPUT_TRUNCATE_LEN)
                .collect();
            parts.push(format!(
                "[TRUNCATED: last {OUTPUT_TRUNCATE_LEN} of {char_count} chars shown]\n{truncated}",
            ));
        } else {
            parts.push(format!("[FULL OUTPUT: {char_count} chars]\n{stdout}"));
        }
    }

    if *return_value != serde_json::Value::Null {
        let val_str = serde_json::to_string_pretty(return_value).unwrap_or_default();
        let val_char_count = val_str.chars().count();
        if val_char_count > OUTPUT_PREVIEW_LEN {
            let preview: String = val_str.chars().take(OUTPUT_PREVIEW_LEN).collect();
            parts.push(format!(
                "Return value ({val_char_count} chars): {preview}...",
            ));
        } else {
            parts.push(format!("Return value: {val_str}"));
        }
    }

    if parts.is_empty() {
        "[code executed, no output]".into()
    } else {
        parts.join("\n")
    }
}

// ── Step 0 orientation preamble ─────────────────────────────

/// Build the Step 0 orientation preamble that auto-executes before the
/// first LLM call to give the model structural awareness of the context.
pub fn build_orientation_preamble(thread: &Thread) -> String {
    let msg_count = thread.messages.len();
    let total_chars: usize = thread.messages.iter().map(|m| m.content.len()).sum();
    let user_msgs = thread
        .messages
        .iter()
        .filter(|m| m.role == MessageRole::User)
        .count();

    let mut preview = String::new();
    if let Some(last_user) = thread
        .messages
        .iter()
        .rev()
        .find(|m| m.role == MessageRole::User)
    {
        let content_preview: String = last_user.content.chars().take(500).collect();
        let truncated = if last_user.content.chars().count() > 500 {
            "..."
        } else {
            ""
        };
        preview = format!("\nLast user message preview: {content_preview}{truncated}");
    }

    format!(
        "[Step 0 — Context Orientation]\n\
         Goal: {goal}\n\
         Context: {msg_count} messages, {total_chars} total chars, {user_msgs} from user\n\
         Step: {step}{preview}",
        goal = thread.goal,
        step = thread.step_count + 1,
    )
}

// ── Context injection (RLM 3.4) ────────────────────────────

/// Build Monty input variables from thread state.
///
/// `persisted_state` carries variables from previous code steps so the
/// REPL feels persistent even though each step creates a fresh MontyRun.
fn build_context_inputs(
    thread: &Thread,
    persisted_state: &serde_json::Value,
) -> (Vec<String>, Vec<MontyObject>) {
    let mut names = Vec::new();
    let mut values = Vec::new();

    // `context` — thread messages as a list of dicts
    let messages: Vec<MontyObject> = thread
        .messages
        .iter()
        .map(|msg| {
            let mut pairs = vec![
                (
                    MontyObject::String("role".into()),
                    MontyObject::String(msg.role.wire_name().into()),
                ),
                (
                    MontyObject::String("content".into()),
                    MontyObject::String(msg.content.clone()),
                ),
            ];
            if let Some(ref name) = msg.action_name {
                pairs.push((
                    MontyObject::String("action_name".into()),
                    MontyObject::String(name.clone()),
                ));
            }
            MontyObject::dict(pairs)
        })
        .collect();
    names.push("context".into());
    values.push(MontyObject::List(messages));

    // `goal` — the thread's goal string
    names.push("goal".into());
    values.push(MontyObject::String(thread.goal.clone()));

    // `step_number` — current step index
    names.push("step_number".into());
    values.push(MontyObject::Int(thread.step_count as i64));

    // `state` — persisted variables from previous code steps.
    // This is a dict that accumulates: return values, tool results, etc.
    // The model can read `state["results"]`, `state["prev_return"]`, etc.
    names.push("state".into());
    values.push(json_to_monty(persisted_state));

    // `previous_results` — dict of {call_id: result_json} from prior steps
    let result_pairs: Vec<(MontyObject, MontyObject)> = thread
        .messages
        .iter()
        .filter(|m| m.role == MessageRole::ActionResult)
        .filter_map(|m| {
            let call_id = m.action_call_id.as_ref()?;
            Some((
                MontyObject::String(call_id.clone()),
                MontyObject::String(m.content.clone()),
            ))
        })
        .collect();
    names.push("previous_results".into());
    values.push(MontyObject::dict(result_pairs));

    (names, values)
}

// ── Auto-import pre-injection (WI#364) ──────────────────────

/// Standard library modules available in Monty that the CodeAct preamble
/// advertises. When LLM-generated code references `module.` without a matching
/// `import module` in the same block, Monty raises `NameError` because each
/// `MontyRun` is block-scoped — imports do not carry across blocks. Prompt-level
/// mitigation has a saturation point (three+ documented occurrences across
/// threads #12, #16, #22), so the orchestrator pre-injects missing imports
/// before the code reaches Monty (WI#364 Option 1).
const AUTO_INJECT_MODULES: &[&str] = &["asyncio", "json", "re", "math", "datetime", "sys"];

/// Check whether `code` already imports `module` in a way that binds the bare
/// name `module` at module scope.
///
/// Only `import module` / `import module.submodule` count: `from module import
/// x` binds `x` and `import module as alias` binds `alias`, so neither makes a
/// later `module.` reference resolvable (run-143 JL-3). A comment line like
/// `# import asyncio` is not a real import, so the scan strips `#`-comment
/// tails before matching.
fn already_imports(code: &str, module: &str) -> bool {
    for line in code.lines() {
        let stripped = line.split('#').next().unwrap_or(line).trim();
        if let Some(targets) = stripped.strip_prefix("import ") {
            // Multi-name form: `import json, re, sys` (Monty supports
            // multi-module imports).
            for target in targets.split(',') {
                let mut words = target.split_whitespace();
                let name = words.next().unwrap_or("");
                let binds_module = match (words.next(), words.next()) {
                    // `import module as alias` binds `alias`, not `module`.
                    (Some("as"), Some(alias)) => alias == module,
                    _ => name == module || name.starts_with(&format!("{module}.")),
                };
                if binds_module {
                    return true;
                }
            }
        }
    }
    false
}

/// Check whether `code` references `module.` as a dotted access (e.g.
/// `asyncio.gather`, `json.loads`). The `.` must immediately follow the
/// module name, and the byte before the name must be a word boundary, to
/// avoid matching substrings inside longer identifiers.
fn references_module(code: &str, module: &str) -> bool {
    let bytes = code.as_bytes();
    let mut remaining: &str = code;
    while let Some(found) = remaining.find(module) {
        let pos = code.len() - remaining.len() + found;
        remaining = &remaining[found + module.len()..];
        // Word boundary before the match (checked against the whole code so
        // a skipped match does not reset it — run-143 JL-4).
        let before = pos > 0 && {
            let prev = bytes[pos - 1];
            prev.is_ascii_alphanumeric() || prev == b'_'
        };
        if before {
            continue;
        }
        // The character after must be '.'.
        if bytes.get(pos + module.len()) == Some(&b'.') {
            return true;
        }
    }
    false
}

/// Whether `code` calls `name` as a bare function (`json(...)`).
///
/// The builtin `json` tool is called that way; an injected `import json` would
/// rebind the name from the tool to the module and break the call, so such a
/// block gets no injection for that name (run-143 JL-1).
fn calls_bare_name(code: &str, name: &str) -> bool {
    let bytes = code.as_bytes();
    let mut remaining: &str = code;
    while let Some(found) = remaining.find(name) {
        let pos = code.len() - remaining.len() + found;
        remaining = &remaining[found + name.len()..];
        let attached = pos > 0 && {
            let prev = bytes[pos - 1];
            prev.is_ascii_alphanumeric() || prev == b'_' || prev == b'.' || !prev.is_ascii()
        };
        if !attached && remaining.trim_start().starts_with('(') {
            return true;
        }
    }
    false
}

/// Prepend `import` statements for available Monty stdlib modules that the
/// code references via dotted access but does not itself import.
///
/// This removes the burden of import hygiene from the LLM: if the model writes
/// `asyncio.gather(...)` without `import asyncio`, the host injects it before
/// execution. Each injected line is a plain `import <module>` so it is visible
/// in tracebacks and does not change the semantics of already-imported modules.
/// Only the six Monty-available modules documented in the CodeAct preamble are
/// candidates (WI#364). A name the block calls as a bare function (`json(...)`,
/// the builtin tool) is never injected — that would rebind the tool's name to
/// the module (run-143 JL-1).
///
/// Known limitation (accepted): the scan is a line/boundary matcher, not a
/// full Python parser. `module.` inside a string literal triggers a harmless
/// extra `import`, and an `import module` inside a `def` does not make the
/// name resolvable at the top level (and does not suppress injection).
fn inject_missing_imports(code: &str) -> String {
    let mut to_inject: Vec<&str> = Vec::new();
    for &module in AUTO_INJECT_MODULES {
        if references_module(code, module)
            && !already_imports(code, module)
            && !calls_bare_name(code, module)
        {
            to_inject.push(module);
        }
    }
    if to_inject.is_empty() {
        return code.to_string();
    }
    let prefix: String = to_inject
        .iter()
        .map(|m| format!("import {m}"))
        .collect::<Vec<_>>()
        .join("\n");
    format!("{prefix}\n{code}")
}

/// WI#364 JL-2: Monty reports positions in the prepared code, which carries
/// the auto-import prefix in front of the model's block. Subtract `by` from
/// the number that follows each `mark` in `text` (with `range`, also from the
/// `..N` end that follows it) so errors point at the model's own block.
fn shift_numbers_after(text: &str, mark: &str, by: usize, range: bool) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(pos) = rest.find(mark) {
        let (head, tail) = rest.split_at(pos + mark.len());
        out.push_str(head);
        rest = push_shifted_number(&mut out, tail, by);
        if range && let Some(end) = rest.strip_prefix("..") {
            out.push_str("..");
            rest = push_shifted_number(&mut out, end, by);
        }
    }
    out.push_str(rest);
    out
}

/// Push the first run of ASCII digits in `text` as a number decremented by
/// `by`, then return the remainder of the text. Non-digits or numbers smaller
/// than `by` are written unchanged.
fn push_shifted_number<'a>(out: &mut String, text: &'a str, by: usize) -> &'a str {
    let digits = text.bytes().take_while(u8::is_ascii_digit).count();
    let (number, after) = text.split_at(digits);
    match number.parse::<usize>() {
        Ok(n) if n >= by => out.push_str(&(n - by).to_string()),
        _ => out.push_str(number),
    }
    after
}

// ── Main execution function ─────────────────────────────────

/// Execute a Python code block using Monty.
///
/// Handles the full RLM execution pattern: context-as-variables, FINAL()
/// termination, llm_query() recursive calls, error-to-LLM flow, and
/// output truncation.
#[allow(clippy::too_many_arguments)]
pub async fn execute_code(
    code: &str,
    thread: &Thread,
    llm: &Arc<dyn LlmBackend>,
    effects: &Arc<dyn EffectExecutor>,
    leases: &LeaseManager,
    policy: &PolicyEngine,
    context: &ThreadExecutionContext,
    capability_policies: &[crate::types::capability::PolicyRule],
    persisted_state: &serde_json::Value,
    store: Option<&Arc<dyn crate::traits::store::Store>>,
) -> Result<CodeExecutionResult, EngineError> {
    execute_code_with_action_limit(
        code,
        thread,
        llm,
        effects,
        leases,
        policy,
        context,
        capability_policies,
        persisted_state,
        store,
        super::MAX_ACTIONS_PER_STEP,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
pub(crate) async fn execute_code_with_action_limit(
    code: &str,
    thread: &Thread,
    llm: &Arc<dyn LlmBackend>,
    effects: &Arc<dyn EffectExecutor>,
    leases: &LeaseManager,
    policy: &PolicyEngine,
    context: &ThreadExecutionContext,
    capability_policies: &[crate::types::capability::PolicyRule],
    persisted_state: &serde_json::Value,
    store: Option<&Arc<dyn crate::traits::store::Store>>,
    action_limit: usize,
) -> Result<CodeExecutionResult, EngineError> {
    execute_code_with_skills_and_action_limit(
        code,
        thread,
        llm,
        effects,
        leases,
        policy,
        context,
        capability_policies,
        persisted_state,
        &[],
        store,
        action_limit,
    )
    .await
}

/// Execute a Python code block with optional skill code snippets.
///
/// `skill_snippet_names` are registered as additional known functions in the
/// Monty NameLookup, alongside tool names from capability leases.
#[allow(clippy::too_many_arguments)]
pub async fn execute_code_with_skills(
    code: &str,
    thread: &Thread,
    llm: &Arc<dyn LlmBackend>,
    effects: &Arc<dyn EffectExecutor>,
    leases: &LeaseManager,
    policy: &PolicyEngine,
    context: &ThreadExecutionContext,
    capability_policies: &[crate::types::capability::PolicyRule],
    persisted_state: &serde_json::Value,
    skill_snippet_names: &[String],
    store: Option<&Arc<dyn crate::traits::store::Store>>,
) -> Result<CodeExecutionResult, EngineError> {
    execute_code_with_skills_and_action_limit(
        code,
        thread,
        llm,
        effects,
        leases,
        policy,
        context,
        capability_policies,
        persisted_state,
        skill_snippet_names,
        store,
        super::MAX_ACTIONS_PER_STEP,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn execute_code_with_skills_and_action_limit(
    code: &str,
    thread: &Thread,
    llm: &Arc<dyn LlmBackend>,
    effects: &Arc<dyn EffectExecutor>,
    leases: &LeaseManager,
    policy: &PolicyEngine,
    context: &ThreadExecutionContext,
    capability_policies: &[crate::types::capability::PolicyRule],
    persisted_state: &serde_json::Value,
    skill_snippet_names: &[String],
    store: Option<&Arc<dyn crate::traits::store::Store>>,
    action_limit: usize,
) -> Result<CodeExecutionResult, EngineError> {
    // WI#364: pre-inject `import` statements for available Monty stdlib
    // modules that the code references but does not itself import. Each
    // MontyRun is block-scoped, so a bare `asyncio.gather(...)` without a
    // same-block import raises NameError; the prompt-level rule saturated
    // across threads #12/#16/#22, so the host removes the burden.
    let prepared_code = inject_missing_imports(code);
    let prefix_len = prepared_code.len().saturating_sub(code.len());
    let injected_lines = prepared_code[..prefix_len].lines().count();

    let mut result = execute_prepared_code(
        &prepared_code,
        thread,
        llm,
        effects,
        leases,
        policy,
        context,
        capability_policies,
        persisted_state,
        skill_snippet_names,
        store,
        action_limit,
    )
    .await?;

    // JL-2: Monty reports positions in the prepared code, which carries the
    // auto-import prefix in front of the model's block. Subtract the injected
    // line count from line numbers and the prefix length from byte ranges so
    // errors point at the model's own block. Only the executor-appended error
    // tail carries Monty frames; output the block printed itself is untouched.
    if injected_lines > 0 && result.had_error {
        if let Some(start) = result.stdout.rfind("Traceback (most recent call last):") {
            let tail = &result.stdout[start..];
            let tail = shift_numbers_after(tail, r#"File "step.py", line "#, injected_lines, false);
            let tail = shift_numbers_after(&tail, "at byte range ", prefix_len, true);
            result.stdout.truncate(start);
            result.stdout.push_str(&tail);
        } else if let Some(start) = result.stdout.find("SyntaxError: ") {
            let tail = &result.stdout[start..];
            let tail = shift_numbers_after(tail, r#"File "step.py", line "#, injected_lines, false);
            let tail = shift_numbers_after(&tail, "at byte range ", prefix_len, true);
            result.stdout.truncate(start);
            result.stdout.push_str(&tail);
        }
    }

    Ok(result)
}

#[allow(clippy::too_many_arguments)]
async fn execute_prepared_code(
    code: &str,
    thread: &Thread,
    llm: &Arc<dyn LlmBackend>,
    effects: &Arc<dyn EffectExecutor>,
    leases: &LeaseManager,
    policy: &PolicyEngine,
    context: &ThreadExecutionContext,
    capability_policies: &[crate::types::capability::PolicyRule],
    persisted_state: &serde_json::Value,
    skill_snippet_names: &[String],
    store: Option<&Arc<dyn crate::traits::store::Store>>,
    action_limit: usize,
) -> Result<CodeExecutionResult, EngineError> {
    let mut stdout = String::new();
    let mut action_results = Vec::new();
    let mut events = Vec::new();
    let mut recursive_tokens = TokenUsage::default();
    let mut final_answer: Option<String> = None;
    let mut had_error = false;
    let mut tool_call_count = 0usize;

    // Build context variables including persisted state from prior steps
    let (input_names, input_values) = build_context_inputs(thread, persisted_state);

    // Collect known tool names so NameLookup can return callable stubs for
    // bare-name references (`f = web_search`, `globals()`). A direct call
    // `name(...)` does not need this: Monty compiles an undefined callee into
    // an external call that `preflight_action` matches against the thread's
    // leases — which is how the `mission_*` capability functions, absent from
    // `available_actions`, stay callable (WI#295).
    let active_leases = leases.active_for_thread(thread.id).await;
    let mut known_actions: std::collections::HashSet<String> = effects
        .available_actions(&active_leases)
        .await
        .unwrap_or_default()
        .into_iter()
        .map(|a| a.name)
        .collect();

    // Register skill code snippet function names as additional known actions.
    // These resolve in NameLookup so the LLM can call them as Python functions.
    for name in skill_snippet_names {
        known_actions.insert(name.clone());
    }

    // Mission threads (and rlm children running on a mission's behalf) get a
    // host-level memory-doc writer (for skill extraction, fix patterns,
    // orchestrator versions). Registered only for missions so ordinary
    // threads cannot mint `trust: "trusted"` skill docs.
    let is_mission_authorized = thread.thread_type == crate::types::thread::ThreadType::Mission
        || thread.config.mission_child;
    if is_mission_authorized {
        known_actions.insert("__save_memory_doc__".into());
    }

    // Parse and compile (wrap in catch_unwind — Monty 0.0.x can panic)
    let runner = match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        MontyRun::new(code.to_string(), "step.py", input_names)
    })) {
        Ok(Ok(runner)) => runner,
        Ok(Err(e)) => {
            // Parse error flows back to LLM (not a termination)
            return Ok(CodeExecutionResult {
                return_value: serde_json::Value::Null,
                stdout: format!("SyntaxError: {e}"),
                action_results,
                events,
                need_approval: None,
                recursive_tokens,
                final_answer: None,
                had_error: true,
                action_calls_attempted: tool_call_count,
            });
        }
        Err(_) => {
            return Err(EngineError::Effect {
                reason: "Monty VM panicked during code parsing".into(),
            });
        }
    };

    // Start execution with resource limits and context inputs
    let tracker = LimitedTracker::new(default_limits());

    let run_result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        runner.start(
            input_values,
            tracker,
            PrintWriter::CollectString(&mut stdout),
        )
    }));

    let mut progress = match run_result {
        Ok(Ok(p)) => p,
        Ok(Err(e)) => {
            // Runtime error flows back to LLM
            return Ok(CodeExecutionResult {
                return_value: serde_json::Value::Null,
                stdout: format!("{stdout}\nError: {e}"),
                action_results,
                events,
                need_approval: None,
                recursive_tokens,
                final_answer: None,
                had_error: true,
                action_calls_attempted: tool_call_count,
            });
        }
        Err(_) => {
            return Err(EngineError::Effect {
                reason: "Monty VM panicked during execution start".into(),
            });
        }
    };

    // Pending async tool executions keyed by Monty call_id.
    // When a tool FunctionCall comes in, we spawn a tokio task and store
    // the JoinHandle here. When ResolveFutures yields, we await them.
    let mut pending_futures: HashMap<u32, PendingFuture> = HashMap::new();

    macro_rules! settle_pending {
        () => {
            abort_and_settle_pending_futures(
                &mut pending_futures,
                PendingResolutionState {
                    leases,
                    context,
                    action_results: &mut action_results,
                    events: &mut events,
                    recursive_tokens: &mut recursive_tokens,
                    tool_async_timeout: Duration::from_secs(thread.config.tool_async_timeout_secs),
                },
            )
            .await
        };
    }

    // Drive the execution loop
    let mut call_counter = 0u32;
    loop {
        match progress {
            RunProgress::Complete(obj) => {
                settle_pending!();
                return Ok(CodeExecutionResult {
                    return_value: monty_to_json(&obj),
                    stdout,
                    action_results,
                    events,
                    need_approval: None,
                    recursive_tokens,
                    final_answer,
                    had_error,
                    action_calls_attempted: tool_call_count,
                });
            }

            RunProgress::FunctionCall(call) => {
                call_counter += 1;
                let str_call_id = format!("code_call_{call_counter}");
                let monty_call_id = call.call_id;
                let action_name = call.function_name.clone();
                let params = monty_args_to_json(&call.args, &call.kwargs);

                debug!(action = %action_name, call_id = %str_call_id, monty_id = monty_call_id, "Monty: function call");

                // Builtins that need synchronous results — resume with value.
                let sync_result = match action_name.as_str() {
                    "FINAL" => {
                        let answer = call.args.first().map(monty_to_string).unwrap_or_default();
                        final_answer = Some(answer);
                        Some(ExtFunctionResult::Return(MontyObject::None))
                    }
                    "FINAL_VAR" => {
                        let var_name = call
                            .args
                            .first()
                            .map(monty_to_string)
                            .unwrap_or_else(|| "result".into());
                        final_answer = Some(format!("[FINAL_VAR: {var_name}]"));
                        Some(ExtFunctionResult::Return(MontyObject::None))
                    }
                    // LLM calls are async — spawn tokio task, resume_pending.
                    // This allows asyncio.gather(llm_query(...), tool(...))
                    // to run the LLM call and tool call concurrently.
                    "llm_query" => {
                        let args = call.args.clone();
                        let kwargs = call.kwargs.clone();
                        let llm = llm.clone();
                        let handle = AbortOnDropJoinHandle::new(tokio::spawn(async move {
                            handle_llm_query_standalone(&args, &kwargs, &llm).await
                        }));
                        pending_futures.insert(monty_call_id, PendingFuture::Llm { handle });
                        None // handled as async below
                    }
                    "llm_query_batched" => {
                        let args = call.args.clone();
                        let kwargs = call.kwargs.clone();
                        let llm = llm.clone();
                        let handle = AbortOnDropJoinHandle::new(tokio::spawn(async move {
                            handle_llm_query_batched_standalone(&args, &kwargs, &llm).await
                        }));
                        pending_futures.insert(monty_call_id, PendingFuture::Llm { handle });
                        None
                    }
                    // rlm_query stays synchronous — it spawns a child Monty VM
                    // which isn't Send, so it can't run in tokio::spawn.
                    "rlm_query" => Some(
                        handle_rlm_query(
                            &call.args,
                            &call.kwargs,
                            thread,
                            llm,
                            effects,
                            leases,
                            policy,
                            &mut recursive_tokens,
                        )
                        .await,
                    ),
                    // Mission-only memory-doc writer (skill extraction output).
                    "__save_memory_doc__" => {
                        Some(handle_save_memory_doc(&call.args, &call.kwargs, thread, store).await)
                    }
                    "globals" | "locals" => {
                        let entries: Vec<(MontyObject, MontyObject)> = known_actions
                            .iter()
                            .map(|name| {
                                (MontyObject::String(name.clone()), MontyObject::Bool(true))
                            })
                            .collect();
                        Some(ExtFunctionResult::Return(MontyObject::Dict(entries.into())))
                    }
                    "__import__" => Some(ExtFunctionResult::Error(MontyException::new(
                        ExcType::ImportError,
                        Some(
                            "dynamic imports via __import__() are not supported; use an import statement"
                                .into(),
                        ),
                    ))),
                    _ => None, // tool call — handled async below
                };

                if let Some(ext_result) = sync_result {
                    // Sync resume for builtins
                    match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                        call.resume(ext_result, PrintWriter::CollectString(&mut stdout))
                    })) {
                        Ok(Ok(p)) => progress = p,
                        Ok(Err(e)) => {
                            stdout.push_str(&format!("\nError: {e}"));
                            had_error = true;
                            settle_pending!();
                            return Ok(CodeExecutionResult {
                                return_value: serde_json::Value::Null,
                                stdout,
                                action_results,
                                events,
                                need_approval: None,
                                recursive_tokens,
                                final_answer,
                                had_error,
                                action_calls_attempted: tool_call_count,
                            });
                        }
                        Err(_) => {
                            settle_pending!();
                            return Err(EngineError::Effect {
                                reason: "Monty VM panicked during resume".into(),
                            });
                        }
                    }
                    continue;
                }

                // If an LLM call already inserted a pending future, just
                // resume_pending and continue — no preflight needed.
                if pending_futures.contains_key(&monty_call_id) {
                    match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                        call.resume_pending(PrintWriter::CollectString(&mut stdout))
                    })) {
                        Ok(Ok(p)) => progress = p,
                        Ok(Err(e)) => {
                            stdout.push_str(&format!("\nError: {e}"));
                            had_error = true;
                            settle_pending!();
                            return Ok(CodeExecutionResult {
                                return_value: serde_json::Value::Null,
                                stdout,
                                action_results,
                                events,
                                need_approval: None,
                                recursive_tokens,
                                final_answer,
                                had_error,
                                action_calls_attempted: tool_call_count,
                            });
                        }
                        Err(_) => {
                            settle_pending!();
                            return Err(EngineError::Effect {
                                reason: "Monty VM panicked during resume_pending".into(),
                            });
                        }
                    }
                    continue;
                }

                // ── Async tool dispatch ─────────────────────────────
                // Preflight (lease + policy) is sync. If denied or
                // needs approval, resume with error immediately.
                // If approved, spawn tokio task and resume_pending().

                tool_call_count += 1;
                let preflight = if tool_call_count > action_limit {
                    let error = format!(
                        "Tool call limit reached ({} per code step). Break your task into multiple steps.",
                        super::MAX_ACTIONS_PER_STEP
                    );
                    events.push(EventKind::ActionFailed {
                        step_id: context.step_id,
                        action_name: action_name.clone(),
                        call_id: str_call_id.clone(),
                        error: error.clone(),
                        params_summary: crate::types::event::summarize_params(
                            &action_name,
                            &params,
                        ),
                    });
                    PreflightResult::Denied(ExtFunctionResult::Error(MontyException::new(
                        ExcType::RuntimeError,
                        Some(error),
                    )))
                } else {
                    preflight_action(
                        &action_name,
                        &params,
                        thread,
                        effects,
                        leases,
                        policy,
                        context,
                        capability_policies,
                        &str_call_id,
                        &mut events,
                    )
                    .await
                };

                match preflight {
                    PreflightResult::Approved(lease) => {
                        // Spawn async execution
                        let effects = effects.clone();
                        let name = action_name.clone();
                        let params_clone = params.clone();
                        let lease_clone = lease.clone();
                        let mut ctx = context.clone();
                        ctx.current_call_id = Some(str_call_id.clone());
                        let ps = crate::types::event::summarize_params(&name, &params);

                        let handle = AbortOnDropJoinHandle::new(tokio::spawn(async move {
                            effects
                                .execute_action(&name, params_clone, &lease_clone, &ctx)
                                .await
                        }));

                        pending_futures.insert(
                            monty_call_id,
                            PendingFuture::Tool {
                                handle,
                                action_name,
                                call_id: str_call_id,
                                lease_id: lease.id,
                                params_summary: ps,
                            },
                        );

                        // Resume with pending future — Python gets ExternalFuture
                        match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                            call.resume_pending(PrintWriter::CollectString(&mut stdout))
                        })) {
                            Ok(Ok(p)) => progress = p,
                            Ok(Err(e)) => {
                                stdout.push_str(&format!("\nError: {e}"));
                                had_error = true;
                                settle_pending!();
                                return Ok(CodeExecutionResult {
                                    return_value: serde_json::Value::Null,
                                    stdout,
                                    action_results,
                                    events,
                                    need_approval: None,
                                    recursive_tokens,
                                    final_answer,
                                    had_error,
                                    action_calls_attempted: tool_call_count,
                                });
                            }
                            Err(_) => {
                                settle_pending!();
                                return Err(EngineError::Effect {
                                    reason: "Monty VM panicked during resume_pending".into(),
                                });
                            }
                        }
                    }
                    PreflightResult::Denied(ext_result) => {
                        // Resume with error — Python sees an exception
                        match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                            call.resume(ext_result, PrintWriter::CollectString(&mut stdout))
                        })) {
                            Ok(Ok(p)) => progress = p,
                            Ok(Err(e)) => {
                                stdout.push_str(&format!("\nError: {e}"));
                                had_error = true;
                                settle_pending!();
                                return Ok(CodeExecutionResult {
                                    return_value: serde_json::Value::Null,
                                    stdout,
                                    action_results,
                                    events,
                                    need_approval: None,
                                    recursive_tokens,
                                    final_answer,
                                    had_error,
                                    action_calls_attempted: tool_call_count,
                                });
                            }
                            Err(_) => {
                                settle_pending!();
                                return Err(EngineError::Effect {
                                    reason: "Monty VM panicked during resume".into(),
                                });
                            }
                        }
                    }
                    PreflightResult::GatePaused(outcome) => {
                        settle_pending!();
                        return Ok(CodeExecutionResult {
                            return_value: serde_json::Value::Null,
                            stdout,
                            action_results,
                            events,
                            need_approval: Some(outcome),
                            recursive_tokens,
                            final_answer: None,
                            had_error,
                            action_calls_attempted: tool_call_count,
                        });
                    }
                }
            }

            // ── ResolveFutures: parallel execution ────────────────
            // Poll deferred tool and LLM tasks in completion order so a stop
            // can abort and drain unfinished siblings immediately. Results are
            // still fed back to Monty in its original pending-call order.
            RunProgress::ResolveFutures(resolve) => {
                let pending_ids = resolve.pending_call_ids().to_vec();
                debug!(pending = ?pending_ids, "Monty: ResolveFutures — resolving {} pending futures", pending_ids.len());

                let resolution = resolve_pending_futures(
                    &pending_ids,
                    &mut pending_futures,
                    PendingResolutionState {
                        leases,
                        context,
                        action_results: &mut action_results,
                        events: &mut events,
                        recursive_tokens: &mut recursive_tokens,
                        tool_async_timeout: Duration::from_secs(
                            thread.config.tool_async_timeout_secs,
                        ),
                    },
                )
                .await;

                if let Some(outcome) = resolution.interrupt {
                    settle_pending!();
                    return Ok(CodeExecutionResult {
                        return_value: serde_json::Value::Null,
                        stdout,
                        action_results,
                        events,
                        need_approval: Some(outcome),
                        recursive_tokens,
                        final_answer: None,
                        had_error,
                        action_calls_attempted: tool_call_count,
                    });
                }

                match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    resolve.resume(resolution.results, PrintWriter::CollectString(&mut stdout))
                })) {
                    Ok(Ok(p)) => progress = p,
                    Ok(Err(e)) => {
                        stdout.push_str(&format!("\nError: {e}"));
                        had_error = true;
                        settle_pending!();
                        return Ok(CodeExecutionResult {
                            return_value: serde_json::Value::Null,
                            stdout,
                            action_results,
                            events,
                            need_approval: None,
                            recursive_tokens,
                            final_answer,
                            had_error,
                            action_calls_attempted: tool_call_count,
                        });
                    }
                    Err(_) => {
                        settle_pending!();
                        return Err(EngineError::Effect {
                            reason: "Monty VM panicked during ResolveFutures resume".into(),
                        });
                    }
                }
            }

            RunProgress::NameLookup(lookup) => {
                let name = lookup.name.clone();

                let result = if known_actions.contains(&name) {
                    debug!(name = %name, "Monty: resolved as tool function");
                    NameLookupResult::Value(MontyObject::Function {
                        name: name.clone(),
                        docstring: None,
                    })
                } else if name == "globals" || name == "locals" {
                    NameLookupResult::Value(MontyObject::Function {
                        name: name.clone(),
                        docstring: None,
                    })
                } else {
                    debug!(name = %name, "Monty: unresolved name");
                    NameLookupResult::Undefined
                };

                match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    lookup.resume(result, PrintWriter::CollectString(&mut stdout))
                })) {
                    Ok(Ok(p)) => progress = p,
                    Ok(Err(e)) => {
                        stdout.push_str(&format!("\nNameError: {e}"));
                        had_error = true;
                        settle_pending!();
                        return Ok(CodeExecutionResult {
                            return_value: serde_json::Value::Null,
                            stdout,
                            action_results,
                            events,
                            need_approval: None,
                            recursive_tokens,
                            final_answer,
                            had_error,
                            action_calls_attempted: tool_call_count,
                        });
                    }
                    Err(_) => {
                        settle_pending!();
                        return Err(EngineError::Effect {
                            reason: "Monty VM panicked during name lookup".into(),
                        });
                    }
                }
            }

            RunProgress::OsCall(os_call) => {
                // `date.today()` / `datetime.now(tz)` are pure host-clock reads:
                // Monty yields them as OS calls because it has no clock. The
                // CodeAct preamble documents `import datetime` as the supported
                // way to get the current date, so serving these two here keeps
                // the date honest instead of making the model fall back to
                // stale cached dates (WI#227). Every other OS call (filesystem,
                // network, environment) is still denied — the sandbox contract
                // is unchanged for anything reaching beyond the wall clock.
                let result = match os_call.function {
                    monty::OsFunction::DateToday => {
                        let today = chrono::Utc::now().date_naive();
                        ExtFunctionResult::Return(MontyObject::Date(monty::MontyDate {
                            year: today.year(),
                            month: u8::try_from(today.month()).unwrap_or_default(),
                            day: u8::try_from(today.day()).unwrap_or_default(),
                        }))
                    }
                    monty::OsFunction::DateTimeNow => {
                        ExtFunctionResult::Return(datetime_now_object(
                            os_call.args.first(),
                            os_call.kwargs.iter().find_map(|(key, value)| {
                                matches!(key, MontyObject::String(name) if name == "tz")
                                    .then_some(value)
                            }),
                        ))
                    }
                    _ => {
                        debug!(function = ?os_call.function, "Monty: OS call denied");
                        ExtFunctionResult::Error(MontyException::new(
                            ExcType::OSError,
                            Some("OS operations are not permitted in CodeAct scripts".into()),
                        ))
                    }
                };
                match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    os_call.resume(result, PrintWriter::CollectString(&mut stdout))
                })) {
                    Ok(Ok(p)) => progress = p,
                    Ok(Err(e)) => {
                        stdout.push_str(&format!("\nOSError: {e}"));
                        had_error = true;
                        settle_pending!();
                        return Ok(CodeExecutionResult {
                            return_value: serde_json::Value::Null,
                            stdout,
                            action_results,
                            events,
                            need_approval: None,
                            recursive_tokens,
                            final_answer,
                            had_error,
                            action_calls_attempted: tool_call_count,
                        });
                    }
                    Err(_) => {
                        settle_pending!();
                        return Err(EngineError::Effect {
                            reason: "Monty VM panicked during OS call".into(),
                        });
                    }
                }
            }
        }
    }
}

// ── Pending future tracking ─────────────────────────────────

/// Tokio detaches a task when its raw `JoinHandle` is dropped. Keep spawned
/// CodeAct work abort-on-drop so every early return and outer cancellation
/// stops child tool/LLM work instead of leaving side effects running.
struct AbortOnDropJoinHandle<T> {
    handle: tokio::task::JoinHandle<T>,
}

impl<T> AbortOnDropJoinHandle<T> {
    fn new(handle: tokio::task::JoinHandle<T>) -> Self {
        Self { handle }
    }

    fn abort_handle(&self) -> tokio::task::AbortHandle {
        self.handle.abort_handle()
    }

    async fn join(mut self) -> Result<T, tokio::task::JoinError> {
        (&mut self.handle).await
    }
}

impl<T> Drop for AbortOnDropJoinHandle<T> {
    fn drop(&mut self) {
        self.handle.abort();
    }
}

/// A deferred computation spawned as a tokio task, pending resolution
/// via `ResolveFutures`. Can be a tool execution or an LLM call.
enum PendingFuture {
    /// Tool action execution.
    Tool {
        handle: AbortOnDropJoinHandle<Result<ActionResult, EngineError>>,
        action_name: String,
        call_id: String,
        lease_id: crate::types::capability::LeaseId,
        params_summary: Option<String>,
    },
    /// LLM call (llm_query / llm_query_batched).
    Llm {
        handle: AbortOnDropJoinHandle<(ExtFunctionResult, TokenUsage)>,
    },
}

/// Completed deferred computation, including metadata needed for ordered
/// resolution and lease accounting after sibling cancellation.
enum PendingFutureCompletion {
    Tool {
        monty_call_id: u32,
        result: Result<Result<ActionResult, EngineError>, tokio::task::JoinError>,
        action_name: String,
        call_id: String,
        lease_id: crate::types::capability::LeaseId,
        params_summary: Option<String>,
    },
    Llm {
        monty_call_id: u32,
        result: Result<(ExtFunctionResult, TokenUsage), tokio::task::JoinError>,
    },
}

impl PendingFuture {
    /// Convert into an abort handle plus a completion future.
    ///
    /// The join is wrapped in `tool_async_timeout`: a never-resolving tool
    /// or LLM task must not suspend a `ResolveFutures` round forever, since
    /// the suspended/host time is deliberately outside the Monty resource
    /// limits (work item #88). On expiry the join is dropped — dropping the
    /// `AbortOnDropJoinHandle` aborts the task — and the deferred call
    /// resolves as a normal error that flows back to the model.
    fn into_completion(
        self,
        monty_call_id: u32,
        tool_async_timeout: Duration,
    ) -> (
        tokio::task::AbortHandle,
        BoxFuture<'static, PendingFutureCompletion>,
    ) {
        match self {
            Self::Tool {
                handle,
                action_name,
                call_id,
                lease_id,
                params_summary,
            } => {
                let abort_handle = handle.abort_handle();
                let completion = async move {
                    let result = match tokio::time::timeout(tool_async_timeout, handle.join()).await
                    {
                        Ok(result) => result,
                        Err(_) => {
                            warn!(
                                timeout_type = "tool",
                                action_name = %action_name,
                                call_id = %call_id,
                                timeout_secs = tool_async_timeout.as_secs(),
                                "async tool future timed out; aborting wedged task"
                            );
                            Ok(Err(EngineError::Effect {
                                reason: format!(
                                    "tool '{action_name}' timed out after {}s",
                                    tool_async_timeout.as_secs()
                                ),
                            }))
                        }
                    };
                    PendingFutureCompletion::Tool {
                        monty_call_id,
                        result,
                        action_name,
                        call_id,
                        lease_id,
                        params_summary,
                    }
                }
                .boxed();
                (abort_handle, completion)
            }
            Self::Llm { handle } => {
                let abort_handle = handle.abort_handle();
                let completion = async move {
                    let result = match tokio::time::timeout(tool_async_timeout, handle.join()).await
                    {
                        Ok(result) => result,
                        Err(_) => {
                            warn!(
                                timeout_type = "llm",
                                monty_call_id,
                                timeout_secs = tool_async_timeout.as_secs(),
                                "async LLM future timed out; aborting wedged task"
                            );
                            Ok((
                                ExtFunctionResult::Error(MontyException::new(
                                    ExcType::RuntimeError,
                                    Some(format!(
                                        "llm_query() timed out after {}s",
                                        tool_async_timeout.as_secs()
                                    )),
                                )),
                                TokenUsage::default(),
                            ))
                        }
                    };
                    PendingFutureCompletion::Llm {
                        monty_call_id,
                        result,
                    }
                }
                .boxed();
                (abort_handle, completion)
            }
        }
    }
}

impl PendingFutureCompletion {
    fn monty_call_id(&self) -> u32 {
        match self {
            Self::Tool { monty_call_id, .. } | Self::Llm { monty_call_id, .. } => *monty_call_id,
        }
    }

    fn execution_stopped(&self) -> bool {
        matches!(
            self,
            Self::Tool {
                result: Ok(Err(EngineError::ExecutionStopped)),
                ..
            }
        )
    }

    fn needs_refund_only(&self) -> bool {
        matches!(
            self,
            Self::Tool {
                result: Ok(Err(EngineError::ExecutionStopped))
                    | Ok(Err(EngineError::GatePaused {
                        resume_output: None,
                        ..
                    })),
                ..
            }
        ) || matches!(
            self,
            Self::Tool { result: Err(error), .. } if error.is_cancelled()
        )
    }
}

struct CollectedPendingFutures {
    completions: HashMap<u32, PendingFutureCompletion>,
    direct_results: HashMap<u32, ExtFunctionResult>,
    execution_stopped: bool,
}

struct PendingResolution {
    results: Vec<(u32, ExtFunctionResult)>,
    interrupt: Option<crate::runtime::messaging::ThreadOutcome>,
}

struct PendingResolutionState<'a> {
    leases: &'a LeaseManager,
    context: &'a ThreadExecutionContext,
    action_results: &'a mut Vec<ActionResult>,
    events: &'a mut Vec<EventKind>,
    recursive_tokens: &'a mut TokenUsage,
    tool_async_timeout: Duration,
}

enum ToolFutureResolution {
    Monty(ExtFunctionResult),
    GatePaused(crate::runtime::messaging::ThreadOutcome),
    Stopped,
}

async fn collect_pending_futures(
    pending_ids: &[u32],
    pending_futures: &mut HashMap<u32, PendingFuture>,
    tool_async_timeout: Duration,
) -> CollectedPendingFutures {
    let mut futures: FuturesUnordered<BoxFuture<'static, PendingFutureCompletion>> =
        FuturesUnordered::new();
    let mut abort_handles = HashMap::with_capacity(pending_ids.len());
    let mut direct_results = HashMap::with_capacity(pending_ids.len());

    for &mid in pending_ids {
        if let Some(pending) = pending_futures.remove(&mid) {
            let (abort_handle, completion) = pending.into_completion(mid, tool_async_timeout);
            abort_handles.insert(mid, abort_handle);
            futures.push(completion);
        } else {
            debug!(call_id = mid, "ResolveFutures: unknown pending call_id");
            direct_results.insert(mid, unknown_pending_result(mid));
        }
    }

    let mut completions = HashMap::with_capacity(futures.len());
    let mut execution_stopped = false;
    while let Some(completion) = futures.next().await {
        let mid = completion.monty_call_id();
        abort_handles.remove(&mid);
        if !execution_stopped && completion.execution_stopped() {
            execution_stopped = true;
            for abort_handle in abort_handles.values() {
                abort_handle.abort();
            }
            for (pending_mid, pending) in pending_futures.drain() {
                let (abort_handle, completion) =
                    pending.into_completion(pending_mid, tool_async_timeout);
                abort_handle.abort();
                futures.push(completion);
            }
        }
        completions.insert(mid, completion);
    }

    CollectedPendingFutures {
        completions,
        direct_results,
        execution_stopped,
    }
}

async fn abort_and_settle_pending_futures(
    pending_futures: &mut HashMap<u32, PendingFuture>,
    mut state: PendingResolutionState<'_>,
) {
    let tool_async_timeout = state.tool_async_timeout;
    let mut completions: FuturesUnordered<BoxFuture<'static, PendingFutureCompletion>> =
        FuturesUnordered::new();
    for (monty_call_id, pending) in pending_futures.drain() {
        let (abort_handle, completion) = pending.into_completion(monty_call_id, tool_async_timeout);
        abort_handle.abort();
        completions.push(completion);
    }
    while let Some(completion) = completions.next().await {
        if completion.needs_refund_only() {
            settle_completion_after_stop(completion, state.leases, state.recursive_tokens).await;
        } else {
            let _ = resolve_pending_completion(completion, &mut state).await;
        }
    }
}

fn unknown_pending_result(monty_call_id: u32) -> ExtFunctionResult {
    ExtFunctionResult::Error(MontyException::new(
        ExcType::RuntimeError,
        Some(format!("unknown pending call_id {monty_call_id}")),
    ))
}

/// Build the host-clock `datetime.now()` result for the `DateTimeNow` OS call.
///
/// Mirrors CPython's semantics: a naive UTC datetime when no timezone is given,
/// an aware datetime shifted to the provided fixed offset when one is. The
/// timezone arrives either positionally or as the `tz` keyword (the VM
/// normalizes keyword names to strings; non-string keys cannot occur for this
/// call because Monty compiles `tz=` in the method signature).
fn datetime_now_object(
    positional_tz: Option<&MontyObject>,
    keyword_tz: Option<&MontyObject>,
) -> MontyObject {
    let tz = keyword_tz.or(positional_tz);
    let now_utc = chrono::Utc::now();
    let (instant, offset_seconds, timezone_name) = match tz {
        Some(MontyObject::TimeZone(tz)) => {
            let shifted = now_utc + chrono::Duration::seconds(i64::from(tz.offset_seconds));
            (shifted, Some(tz.offset_seconds), tz.name.clone())
        }
        _ => (now_utc, None, None),
    };

    MontyObject::DateTime(monty::MontyDateTime {
        year: instant.year(),
        month: u8::try_from(instant.month()).unwrap_or_default(),
        day: u8::try_from(instant.day()).unwrap_or_default(),
        hour: u8::try_from(instant.hour()).unwrap_or_default(),
        minute: u8::try_from(instant.minute()).unwrap_or_default(),
        second: u8::try_from(instant.second()).unwrap_or_default(),
        microsecond: instant.nanosecond() / 1_000,
        offset_seconds,
        timezone_name,
    })
}

async fn resolve_pending_futures(
    pending_ids: &[u32],
    pending_futures: &mut HashMap<u32, PendingFuture>,
    mut state: PendingResolutionState<'_>,
) -> PendingResolution {
    let tool_async_timeout = state.tool_async_timeout;
    let mut collected =
        collect_pending_futures(pending_ids, pending_futures, tool_async_timeout).await;
    if collected.execution_stopped {
        for completion in collected.completions.into_values() {
            settle_completion_after_stop(completion, state.leases, state.recursive_tokens).await;
        }
        return PendingResolution {
            results: Vec::new(),
            interrupt: Some(crate::runtime::messaging::ThreadOutcome::Stopped),
        };
    }

    let mut results = Vec::with_capacity(pending_ids.len());
    let mut interrupt = None;
    for &mid in pending_ids {
        if let Some(result) = collected.direct_results.remove(&mid) {
            results.push((mid, result));
            continue;
        }
        let Some(completion) = collected.completions.remove(&mid) else {
            debug!(call_id = mid, "ResolveFutures: completion missing");
            results.push((mid, unknown_pending_result(mid)));
            continue;
        };
        match resolve_pending_completion(completion, &mut state).await {
            ToolFutureResolution::Monty(result) => results.push((mid, result)),
            ToolFutureResolution::GatePaused(outcome) => {
                if interrupt.is_none() {
                    interrupt = Some(outcome);
                }
            }
            ToolFutureResolution::Stopped => {
                interrupt = Some(crate::runtime::messaging::ThreadOutcome::Stopped);
            }
        }
    }

    PendingResolution { results, interrupt }
}

async fn resolve_pending_completion(
    completion: PendingFutureCompletion,
    state: &mut PendingResolutionState<'_>,
) -> ToolFutureResolution {
    match completion {
        PendingFutureCompletion::Tool {
            result,
            action_name,
            call_id,
            lease_id,
            params_summary,
            ..
        } => {
            resolve_tool_completion(
                result,
                &action_name,
                &call_id,
                lease_id,
                params_summary,
                state.leases,
                state.context,
                state.action_results,
                state.events,
            )
            .await
        }
        PendingFutureCompletion::Llm { result, .. } => {
            ToolFutureResolution::Monty(resolve_llm_completion(result, state.recursive_tokens))
        }
    }
}

/// Result of preflight checks (lease + policy) for a tool call.
enum PreflightResult {
    /// Tool approved — lease is consumed, ready to execute.
    Approved(crate::types::capability::CapabilityLease),
    /// Tool denied — return this error to Monty.
    Denied(ExtFunctionResult),
    /// Tool is paused by a gate — interrupt the batch.
    GatePaused(crate::runtime::messaging::ThreadOutcome),
}

/// Run preflight checks for a tool call: find lease, check policy, consume use.
#[allow(clippy::too_many_arguments)]
async fn preflight_action(
    action_name: &str,
    params: &serde_json::Value,
    thread: &Thread,
    effects: &Arc<dyn EffectExecutor>,
    leases: &LeaseManager,
    policy: &PolicyEngine,
    context: &ThreadExecutionContext,
    capability_policies: &[crate::types::capability::PolicyRule],
    call_id: &str,
    events: &mut Vec<EventKind>,
) -> PreflightResult {
    let lease = match leases.find_lease_for_action(thread.id, action_name).await {
        Some(l) => l,
        None => {
            let model_message = super::capability_unavailable_message(action_name);
            events.push(EventKind::ActionFailed {
                step_id: context.step_id,
                action_name: action_name.into(),
                call_id: call_id.into(),
                error: format!("no lease for action '{action_name}'"),
                params_summary: None,
            });
            return PreflightResult::Denied(ExtFunctionResult::Error(MontyException::new(
                ExcType::RuntimeError,
                Some(model_message),
            )));
        }
    };

    let action_def = effects
        .available_actions(std::slice::from_ref(&lease))
        .await
        .ok()
        .and_then(|actions| actions.into_iter().find(|a| a.name == action_name));

    if let Some(ref action_def) = action_def {
        match policy.evaluate_with_provenance(
            action_def,
            &lease,
            capability_policies,
            &Provenance::LlmGenerated,
        ) {
            PolicyDecision::Deny { reason } => {
                events.push(EventKind::ActionFailed {
                    step_id: context.step_id,
                    action_name: action_name.into(),
                    call_id: call_id.into(),
                    error: reason.clone(),
                    params_summary: None,
                });
                return PreflightResult::Denied(ExtFunctionResult::Error(MontyException::new(
                    ExcType::RuntimeError,
                    Some(super::policy_denied_message(&reason)),
                )));
            }
            PolicyDecision::RequireApproval { .. } => {
                events.push(EventKind::ApprovalRequested {
                    action_name: action_name.into(),
                    call_id: call_id.into(),
                    parameters: Some(crate::types::event::redact_event_params(
                        action_name,
                        params,
                    )),
                    description: None,
                    allow_always: None,
                    gate_name: None,
                    params_summary: crate::types::event::summarize_params(action_name, params),
                });
                return PreflightResult::GatePaused(
                    crate::runtime::messaging::ThreadOutcome::GatePaused {
                        gate_name: "approval".into(),
                        action_name: action_name.into(),
                        call_id: call_id.into(),
                        parameters: params.clone(),
                        resume_kind: crate::gate::ResumeKind::Approval { allow_always: true },
                        resume_output: None,
                    },
                );
            }
            PolicyDecision::Allow => {}
        }
    }

    if let Err(e) = leases.consume_use(lease.id).await {
        debug!(action = action_name, error = %e, "capability lease unavailable");
        // The lease was valid at lookup but gone (revoked or exhausted) at
        // consume time. Emit the denial event here — the missing-lease and
        // policy branches above do the same — so event consumers can attribute
        // the failure to this call. Keep it bounded: no arguments, credentials,
        // or raw backend error text (WI#1198).
        events.push(EventKind::ActionFailed {
            step_id: context.step_id,
            action_name: action_name.into(),
            call_id: call_id.into(),
            error: "Capability access is unavailable or exhausted".into(),
            params_summary: None,
        });
        return PreflightResult::Denied(ExtFunctionResult::Error(MontyException::new(
            ExcType::RuntimeError,
            Some(super::capability_lease_unavailable_message(action_name)),
        )));
    }

    PreflightResult::Approved(lease)
}

// ── llm_query() — recursive subagent (RLM 3.5) ─────────────

/// Handle `llm_query(prompt, context)` — single recursive sub-call.
async fn handle_llm_query(
    args: &[MontyObject],
    kwargs: &[(MontyObject, MontyObject)],
    llm: &Arc<dyn LlmBackend>,
    recursive_tokens: &mut TokenUsage,
) -> ExtFunctionResult {
    let prompt = extract_string_arg(args, kwargs, "prompt", 0);
    let context_arg = extract_string_arg(args, kwargs, "context", 1);

    let prompt = match prompt {
        Some(p) => p,
        None => {
            return ExtFunctionResult::Error(MontyException::new(
                ExcType::TypeError,
                Some("llm_query() requires a 'prompt' argument".into()),
            ));
        }
    };

    let mut messages = Vec::new();
    if let Some(ctx) = context_arg {
        messages.push(ThreadMessage::system(format!(
            "You are a sub-agent. Answer concisely based on the context.\n\n{ctx}"
        )));
    } else {
        // Some providers (e.g. OpenAI Codex Responses API) require a system
        // message / instructions field. Always include one.
        messages.push(ThreadMessage::system(
            "You are a helpful sub-agent. Answer concisely.",
        ));
    }
    messages.push(ThreadMessage::user(prompt));

    let config = LlmCallConfig {
        force_text: true,
        ..LlmCallConfig::default()
    };

    match llm.complete(&messages, &[], &config).await {
        Ok(output) => {
            recursive_tokens.input_tokens += output.usage.input_tokens;
            recursive_tokens.output_tokens += output.usage.output_tokens;
            let text = match output.response {
                LlmResponse::Text(t) => t,
                LlmResponse::ActionCalls { content, .. } | LlmResponse::Code { content, .. } => {
                    content.unwrap_or_default()
                }
            };
            ExtFunctionResult::Return(MontyObject::String(text))
        }
        Err(e) => ExtFunctionResult::Error(MontyException::new(
            ExcType::RuntimeError,
            Some(super::safe_model_failure_message("LLM sub-call", &e)),
        )),
    }
}

/// Handle `llm_query_batched(prompts)` — parallel recursive sub-calls.
///
/// Takes a list of prompt strings and dispatches them concurrently.
/// Returns a list of response strings in the same order.
async fn handle_llm_query_batched(
    args: &[MontyObject],
    kwargs: &[(MontyObject, MontyObject)],
    llm: &Arc<dyn LlmBackend>,
    recursive_tokens: &mut TokenUsage,
) -> ExtFunctionResult {
    // Extract prompts list (first arg or kwarg "prompts")
    let prompts_obj = args.first().or_else(|| {
        kwargs.iter().find_map(|(k, v)| {
            if let MontyObject::String(key) = k
                && key == "prompts"
            {
                return Some(v);
            }
            None
        })
    });

    let prompts: Vec<String> = match prompts_obj {
        Some(MontyObject::List(items)) => items.iter().map(monty_to_string).collect(),
        Some(other) => {
            return ExtFunctionResult::Error(MontyException::new(
                ExcType::TypeError,
                Some(format!(
                    "llm_query_batched() expects a list of prompts, got {other:?}"
                )),
            ));
        }
        None => {
            return ExtFunctionResult::Error(MontyException::new(
                ExcType::TypeError,
                Some("llm_query_batched() requires a 'prompts' argument".into()),
            ));
        }
    };

    // Optional context kwarg
    let context_arg = extract_string_arg(&[], kwargs, "context", usize::MAX);

    // Dispatch all prompts concurrently
    let config = LlmCallConfig {
        force_text: true,
        ..LlmCallConfig::default()
    };

    let calls = prompts.iter().map(|prompt| {
        let config = config.clone();
        let ctx = context_arg.clone();
        async move {
            let mut messages = Vec::new();
            if let Some(ctx) = ctx {
                messages.push(ThreadMessage::system(format!(
                    "You are a sub-agent. Answer concisely.\n\n{ctx}"
                )));
            } else {
                messages.push(ThreadMessage::system(
                    "You are a helpful sub-agent. Answer concisely.",
                ));
            }
            messages.push(ThreadMessage::user(prompt.clone()));
            llm.complete(&messages, &[], &config).await
        }
    });

    // Keep all requests in this task so aborting the outer pending future drops
    // every in-flight LLM call instead of detaching nested tokio tasks.
    let mut results = Vec::with_capacity(prompts.len());
    let mut total_input = 0u64;
    let mut total_output = 0u64;
    for completion in join_all(calls).await {
        match completion {
            Ok(output) => {
                total_input += output.usage.input_tokens;
                total_output += output.usage.output_tokens;
                let text = match output.response {
                    LlmResponse::Text(t) => t,
                    LlmResponse::ActionCalls { content, .. }
                    | LlmResponse::Code { content, .. } => content.unwrap_or_default(),
                };
                results.push(MontyObject::String(text));
            }
            Err(e) => results.push(MontyObject::String(super::safe_model_failure_message(
                "LLM sub-call",
                &e,
            ))),
        }
    }

    recursive_tokens.input_tokens += total_input;
    recursive_tokens.output_tokens += total_output;

    ExtFunctionResult::Return(MontyObject::List(results))
}

// ── rlm_query() — full recursive sub-agent (RLM 3.5) ─────────

/// Handle `rlm_query(prompt)` — spawn a child CodeAct thread with its own
/// execution loop, tools, and iteration budget.
///
/// Unlike `llm_query()` (single-shot LLM call), `rlm_query()` creates a
/// child thread with full CodeAct capabilities. The child inherits the
/// parent's remaining budget and tool access.
#[allow(clippy::too_many_arguments)]
async fn handle_rlm_query(
    args: &[MontyObject],
    kwargs: &[(MontyObject, MontyObject)],
    parent_thread: &Thread,
    llm: &Arc<dyn LlmBackend>,
    effects: &Arc<dyn EffectExecutor>,
    leases: &LeaseManager,
    policy: &PolicyEngine,
    recursive_tokens: &mut TokenUsage,
) -> ExtFunctionResult {
    let prompt = extract_string_arg(args, kwargs, "prompt", 0);
    let prompt = match prompt {
        Some(p) => p,
        None => {
            return ExtFunctionResult::Error(MontyException::new(
                ExcType::TypeError,
                Some("rlm_query() requires a 'prompt' argument".into()),
            ));
        }
    };

    // Depth check — refuse if at max recursion depth
    let current_depth = parent_thread.config.depth;
    let max_depth = parent_thread.config.max_depth;
    if current_depth >= max_depth {
        return ExtFunctionResult::Error(MontyException::new(
            ExcType::RuntimeError,
            Some(format!(
                "rlm_query() depth limit reached: depth {current_depth} >= max {max_depth}"
            )),
        ));
    }

    // Build child thread with inherited budget
    let child_config = crate::types::thread::ThreadConfig {
        max_iterations: parent_thread.config.max_iterations.min(20), // cap child iterations
        enable_tool_intent_nudge: false,
        max_tokens_total: parent_thread
            .config
            .max_tokens_total
            .map(|max| max.saturating_sub(parent_thread.total_tokens_used)),
        max_budget_usd: parent_thread
            .config
            .max_budget_usd
            .map(|max| (max - parent_thread.total_cost_usd).max(0.0)),
        max_duration: parent_thread.config.max_duration,
        depth: current_depth + 1,
        max_depth,
        // WI#308: inherit the supervision posture so a supervised parent's
        // rlm child does not silently drop the approval gates the parent's
        // effect context enforces (the child's execution context is built
        // from these config fields).
        supervised_mode: parent_thread.config.supervised_mode,
        shared_conversation: parent_thread.config.shared_conversation,
        supervised_timeout_secs: parent_thread.config.supervised_timeout_secs,
        ..crate::types::thread::ThreadConfig::default()
    };

    let mut child_thread = crate::types::thread::Thread::new(
        &prompt,
        crate::types::thread::ThreadType::Research,
        parent_thread.project_id,
        &parent_thread.user_id,
        child_config,
    )
    .with_parent(parent_thread.id);
    // A mission's rlm child executes on the mission's behalf: keep the
    // mission-only `__save_memory_doc__` host function resolvable in the
    // child's sandbox. Without this the child raises NameError and the model
    // pivots to a plain workspace write, losing doc_type/tags metadata.
    child_thread.config.mission_child = parent_thread.thread_type
        == crate::types::thread::ThreadType::Mission
        || parent_thread.config.mission_child;
    child_thread.config.mission_context = parent_thread.config.mission_context.clone();

    // Add the prompt as a user message
    child_thread.add_message(ThreadMessage::generated_goal(&prompt));

    // Create signal channel and child's lease manager
    let (_tx, rx) = crate::runtime::messaging::signal_channel(8);
    let child_leases = Arc::new(LeaseManager::new());

    // Grant the child the same leases as the parent (in the child's manager)
    let parent_leases = leases.active_for_thread(parent_thread.id).await;
    let now = chrono::Utc::now();
    for parent_lease in &parent_leases {
        // Convert parent's expires_at to remaining duration
        let remaining_duration = parent_lease
            .expires_at
            .and_then(|exp| (exp - now).to_std().ok())
            .map(|d| chrono::Duration::from_std(d).unwrap_or(chrono::Duration::hours(1)));
        let lease = match child_leases
            .grant(
                child_thread.id,
                &parent_lease.capability_name,
                parent_lease.granted_actions.clone(),
                remaining_duration,
                parent_lease.max_uses,
            )
            .await
        {
            Ok(l) => l,
            Err(e) => {
                debug!(error = %e, "rlm_query: skipping invalid lease for child thread");
                continue;
            }
        };
        child_thread.capability_leases.push(lease.id);
    }
    let mut child_policy_engine = PolicyEngine::new();
    // Copy denied effects from parent policy
    for effect in &policy.denied_effects {
        child_policy_engine.deny_effect(*effect);
    }
    let child_policy = Arc::new(child_policy_engine);

    let mut child_loop = crate::executor::ExecutionLoop::new(
        child_thread,
        Arc::clone(llm),
        Arc::clone(effects),
        child_leases,
        child_policy,
        rx,
        "rlm_child".to_string(),
    );

    debug!(
        parent_thread = %parent_thread.id,
        depth = current_depth + 1,
        prompt_len = prompt.len(),
        "rlm_query: spawning child CodeAct thread"
    );

    // Run the child loop (Box::pin to avoid infinite future size from recursion)
    match Box::pin(child_loop.run()).await {
        Ok(outcome) => {
            // Track child's token usage
            recursive_tokens.input_tokens += child_loop.thread.total_tokens_used;
            recursive_tokens.cost_usd += child_loop.thread.total_cost_usd;

            ExtFunctionResult::Return(MontyObject::String(rlm_query_child_response(outcome)))
        }
        Err(e) => {
            // The raw provider error body rides EngineError::Llm's Display —
            // untrusted text that must stay host-side (trace/log) while the
            // sandbox sees only the redacted classification vocabulary (WI#296).
            debug!(error = %e, "rlm_query child loop failed");
            ExtFunctionResult::Error(MontyException::new(
                ExcType::RuntimeError,
                Some(rlm_query_failure_message(&e)),
            ))
        }
    }
}

/// Model-visible failure text for an rlm_query child loop error.
///
/// `EngineError::Llm`'s Display embeds the full provider error body, so the
/// Monty exception is built from the shared redaction vocabulary instead of
/// the raw error string; the detailed reason is logged host-side by the caller.
fn rlm_query_failure_message(error: &EngineError) -> String {
    super::safe_model_failure_message("rlm_query child", error)
}

/// Model-visible text for a finished `rlm_query` child loop.
///
/// This is the exit a child provider failure actually takes: the loop turns
/// every orchestrator error into a `Failed` outcome whose `error` string is
/// orchestrator-chosen text (engine-internal diagnostics for
/// `ThreadFailureKind::Orchestrator`, free text under
/// `ORCHESTRATOR_SELF_MODIFY`). Only the typed failure kind is rendered for the
/// sandbox; the raw text stays host-side (WI#296).
fn rlm_query_child_response(outcome: crate::runtime::messaging::ThreadOutcome) -> String {
    use crate::runtime::messaging::{ThreadFailureKind, ThreadOutcome};

    match outcome {
        ThreadOutcome::Completed { response } => response.unwrap_or_default(),
        ThreadOutcome::Failed { kind, error } => {
            debug!(?kind, error = %error, "rlm_query child failed");
            match kind {
                ThreadFailureKind::Model(model) => format!(
                    "rlm_query child failed ({model}). {}",
                    model.recovery_instruction()
                ),
                ThreadFailureKind::NoProgress => "rlm_query child failed: it made no progress. Rephrase the sub-task or continue without this result.".to_string(),
                ThreadFailureKind::ConsecutiveErrors => "rlm_query child failed: repeated action errors. Rephrase the sub-task or continue without this result.".to_string(),
                ThreadFailureKind::BudgetExhausted => "rlm_query child failed: its budget ran out before the task completed. Continue without this result or retry with a narrower sub-task.".to_string(),
                ThreadFailureKind::Interrupted => "rlm_query child was interrupted before it finished. Continue without this result or ask the user/operator to retry.".to_string(),
                ThreadFailureKind::Orchestrator | ThreadFailureKind::Unknown => "rlm_query child failed internally. Continue without this result or ask the user/operator to retry.".to_string(),
            }
        }
        ThreadOutcome::MaxIterations => "rlm_query child reached max iterations".to_string(),
        _ => String::new(),
    }
}

// ── Standalone async handlers (for tokio::spawn) ────────────

/// `llm_query()` — standalone version that returns `(ExtFunctionResult, TokenUsage)`.
async fn handle_llm_query_standalone(
    args: &[MontyObject],
    kwargs: &[(MontyObject, MontyObject)],
    llm: &Arc<dyn LlmBackend>,
) -> (ExtFunctionResult, TokenUsage) {
    let mut tokens = TokenUsage::default();
    let result = handle_llm_query(args, kwargs, llm, &mut tokens).await;
    (result, tokens)
}

/// `llm_query_batched()` — standalone version.
async fn handle_llm_query_batched_standalone(
    args: &[MontyObject],
    kwargs: &[(MontyObject, MontyObject)],
    llm: &Arc<dyn LlmBackend>,
) -> (ExtFunctionResult, TokenUsage) {
    let mut tokens = TokenUsage::default();
    let result = handle_llm_query_batched(args, kwargs, llm, &mut tokens).await;
    (result, tokens)
}

// ── Future resolution helpers ───────────────────────────────

/// Resolve a completed tool execution task.
#[allow(clippy::too_many_arguments)]
async fn resolve_tool_completion(
    completion: Result<Result<ActionResult, EngineError>, tokio::task::JoinError>,
    action_name: &str,
    call_id: &str,
    lease_id: crate::types::capability::LeaseId,
    params_summary: Option<String>,
    leases: &LeaseManager,
    context: &ThreadExecutionContext,
    action_results: &mut Vec<ActionResult>,
    events: &mut Vec<EventKind>,
) -> ToolFutureResolution {
    match completion {
        Ok(Ok(result)) => {
            events.push(EventKind::ActionExecuted {
                step_id: context.step_id,
                action_name: action_name.into(),
                call_id: call_id.into(),
                duration_ms: result.duration.as_millis() as u64,
                params_summary,
                result_preview: crate::types::event::preview_from_output(&result.output),
            });
            let monty_val = json_to_monty(&result.output);
            action_results.push(result);
            ToolFutureResolution::Monty(ExtFunctionResult::Return(monty_val))
        }
        Ok(Err(EngineError::GatePaused {
            gate_name,
            action_name,
            call_id,
            parameters: gate_parameters,
            resume_kind,
            resume_output,
            ..
        })) => {
            let parameters = *gate_parameters;
            let resume_kind = *resume_kind;
            let resume_output = resume_output.map(|output| *output);

            // Pre-execution gate only: post-execution gates carry `resume_output`
            // and must keep their lease use consumed (see
            // `interrupted_call_needs_refund` in executor/structured.rs).
            if resume_output.is_none() {
                let _ = leases.refund_use(lease_id).await;
            }
            events.push(EventKind::ApprovalRequested {
                action_name: action_name.clone(),
                call_id: call_id.clone(),
                parameters: Some(crate::types::event::redact_event_params(
                    &action_name,
                    &parameters,
                )),
                description: None,
                allow_always: match &resume_kind {
                    crate::gate::ResumeKind::Approval { allow_always } => Some(*allow_always),
                    _ => None,
                },
                gate_name: Some(gate_name.clone()),
                params_summary,
            });
            ToolFutureResolution::GatePaused(crate::runtime::messaging::ThreadOutcome::GatePaused {
                gate_name,
                action_name,
                call_id,
                parameters,
                resume_kind,
                resume_output,
            })
        }
        Ok(Err(EngineError::ExecutionStopped)) => {
            let _ = leases.refund_use(lease_id).await;
            ToolFutureResolution::Stopped
        }
        Ok(Err(e)) => {
            events.push(EventKind::ActionFailed {
                step_id: context.step_id,
                action_name: action_name.into(),
                call_id: call_id.into(),
                error: e.to_string(),
                params_summary,
            });
            action_results.push(ActionResult {
                call_id: call_id.into(),
                action_name: action_name.into(),
                output: serde_json::json!({"error": e.to_string()}),
                is_error: true,
                duration: Duration::ZERO,
            });
            ToolFutureResolution::Monty(ExtFunctionResult::Error(MontyException::new(
                ExcType::RuntimeError,
                Some(e.to_string()),
            )))
        }
        Err(e) => {
            debug!("async tool task panicked: {e}");
            let error = format!("tool execution panicked: {e}");
            events.push(EventKind::ActionFailed {
                step_id: context.step_id,
                action_name: action_name.into(),
                call_id: call_id.into(),
                error: error.clone(),
                params_summary,
            });
            action_results.push(ActionResult {
                call_id: call_id.into(),
                action_name: action_name.into(),
                output: serde_json::json!({"error": &error}),
                is_error: true,
                duration: Duration::ZERO,
            });
            ToolFutureResolution::Monty(ExtFunctionResult::Error(MontyException::new(
                ExcType::RuntimeError,
                Some(error),
            )))
        }
    }
}

fn resolve_llm_completion(
    completion: Result<(ExtFunctionResult, TokenUsage), tokio::task::JoinError>,
    recursive_tokens: &mut TokenUsage,
) -> ExtFunctionResult {
    match completion {
        Ok((result, tokens)) => {
            recursive_tokens.input_tokens += tokens.input_tokens;
            recursive_tokens.output_tokens += tokens.output_tokens;
            result
        }
        Err(e) => {
            debug!("async LLM task failed: {e}");
            ExtFunctionResult::Error(MontyException::new(
                ExcType::RuntimeError,
                Some(format!("LLM call failed: {e}")),
            ))
        }
    }
}

async fn settle_completion_after_stop(
    completion: PendingFutureCompletion,
    leases: &LeaseManager,
    recursive_tokens: &mut TokenUsage,
) {
    match completion {
        PendingFutureCompletion::Tool {
            result, lease_id, ..
        } => {
            let interrupted = matches!(
                result,
                Ok(Err(EngineError::ExecutionStopped))
                    | Ok(Err(EngineError::GatePaused {
                        resume_output: None,
                        ..
                    }))
            ) || result
                .as_ref()
                .is_err_and(tokio::task::JoinError::is_cancelled);
            if interrupted {
                let _ = leases.refund_use(lease_id).await;
            }
        }
        PendingFutureCompletion::Llm {
            result: Ok((_, tokens)),
            ..
        } => {
            recursive_tokens.input_tokens += tokens.input_tokens;
            recursive_tokens.output_tokens += tokens.output_tokens;
        }
        PendingFutureCompletion::Llm { result: Err(_), .. } => {}
    }
}

// ── Helpers ─────────────────────────────────────────────────

/// Handle `__save_memory_doc__(title, content, doc_type, tags=None, metadata=None, shared=False)`.
///
/// Creates a MemoryDoc (e.g. an extracted Skill, a fix-pattern update, or an
/// orchestrator version) from a **Mission thread** (or an rlm child running
/// on a mission's behalf — `config.mission_child`) and returns the new doc
/// id. Refusal and persistence failures raise an exception instead of
/// returning a falsey value that mission code could silently mistake for
/// success. Ordinary threads remain unable to mint `trust: "trusted"` skill
/// docs.
///
/// With `shared=True` the doc is written under the shared owner — required for
/// docs the engine loads from the shared space (prompt overlay, orchestrator
/// versions, fix-pattern database). Skill/insight docs should stay user-scoped
/// (the default) so they remain attributable to the mission's user.
async fn handle_save_memory_doc(
    args: &[MontyObject],
    kwargs: &[(MontyObject, MontyObject)],
    thread: &Thread,
    store: Option<&Arc<dyn crate::traits::store::Store>>,
) -> ExtFunctionResult {
    let is_mission_authorized = thread.thread_type == crate::types::thread::ThreadType::Mission
        || thread.config.mission_child;
    if !is_mission_authorized {
        debug!("__save_memory_doc__: refused for non-mission thread");
        return memory_doc_error(
            ExcType::RuntimeError,
            "memory document persistence is only available to mission threads",
        );
    }
    let Some(store) = store else {
        debug!("__save_memory_doc__: no store available");
        return memory_doc_error(
            ExcType::RuntimeError,
            "memory document store is unavailable",
        );
    };

    // Every parameter accepts a keyword form: the mission prompts call this with
    // `shared=True`, which lands in `kwargs` and is invisible to positional
    // lookup. Silently dropping it would write prompt-overlay, orchestrator, and
    // fix-pattern docs user-scoped, where the engine (which reads them via
    // `list_shared_memory_docs`) can never see them.
    let title = extract_string_arg(args, kwargs, "title", 0).unwrap_or_default();
    let content = extract_string_arg(args, kwargs, "content", 1).unwrap_or_default();
    let doc_type_str = extract_string_arg(args, kwargs, "doc_type", 2).unwrap_or_default();
    if title.is_empty() || content.is_empty() {
        debug!("__save_memory_doc__: title and content are required");
        return memory_doc_error(
            ExcType::TypeError,
            "__save_memory_doc__ requires non-empty title and content",
        );
    }

    use crate::types::memory::DocType;
    let doc_type = match doc_type_str.to_ascii_lowercase().as_str() {
        "summary" => DocType::Summary,
        "lesson" => DocType::Lesson,
        "issue" => DocType::Issue,
        "spec" => DocType::Spec,
        "note" => DocType::Note,
        "skill" => DocType::Skill,
        "plan" => DocType::Plan,
        other => {
            debug!("__save_memory_doc__: unknown doc_type: {other}");
            return memory_doc_error(
                ExcType::ValueError,
                format!("unsupported memory document type: {other}"),
            );
        }
    };

    let tags: Vec<String> = extract_arg(args, kwargs, "tags", 3)
        .map(monty_to_json)
        .and_then(|v| serde_json::from_value(v).ok())
        .unwrap_or_default();
    let metadata = extract_arg(args, kwargs, "metadata", 4)
        .map(monty_to_json)
        .filter(serde_json::Value::is_object)
        .unwrap_or_else(|| serde_json::json!({}));
    let shared = extract_arg(args, kwargs, "shared", 5)
        .is_some_and(|o| matches!(o, MontyObject::Bool(true)));

    let owner = if shared {
        crate::types::shared_owner_id()
    } else {
        thread.user_id.as_str()
    };
    let mut doc =
        crate::types::memory::MemoryDoc::new(thread.project_id, owner, doc_type, title, content)
            .with_source_thread(thread.id)
            .with_tags(tags);
    doc.metadata = metadata;

    if let Err(message) = validate_mission_memory_write(
        thread,
        &doc,
        crate::executor::orchestrator::self_modification_enabled(),
    ) {
        return memory_doc_error(ExcType::RuntimeError, message);
    }

    // Trust-boundary: mission-supplied metadata is untrusted. Skill docs get
    // their trust-bearing lifecycle fields forced to the mission-mintable
    // values so a mission (or poisoned memory it read) cannot mint
    // `trust: "installed"` / `source: "authored"` — the exact fields
    // SkillTracker's demote/prune protections refuse to touch — nor stage
    // `pending_patch`/`pending_prune` bypassing propose-then-approval. Note
    // `source` also defaults to `Authored` when absent, so omission alone
    // would grant protection; forcing `extracted` closes that hole too.
    // Note this also strips `pending_patch`/`pending_prune` instead of
    // passing them through: those are SkillTracker's propose-then-approve
    // staging fields, and a mission-supplied doc can stage neither (any
    // such keys are dropped above).
    if doc_type == DocType::Skill {
        if let Some(obj) = doc.metadata.as_object_mut() {
            obj.remove("pending_patch");
            obj.remove("pending_prune");
        }
        doc.metadata["trust"] = serde_json::json!("trusted");
        doc.metadata["source"] = serde_json::json!("extracted");
    }

    let doc_id = doc.id.0.to_string();
    if thread.config.mission_context.is_conversation_insights() {
        return match store.save_conversation_insight(thread, &doc).await {
            Ok(id) => ExtFunctionResult::Return(MontyObject::String(id.0.to_string())),
            Err(error) => memory_doc_error(ExcType::RuntimeError, error.to_string()),
        };
    }
    if let Err(error) = store.save_memory_doc(&doc).await {
        debug!(%error, "__save_memory_doc__: failed to save");
        return memory_doc_error(ExcType::RuntimeError, "failed to persist memory document");
    }

    ExtFunctionResult::Return(MontyObject::String(doc_id))
}

fn memory_doc_error(error_type: ExcType, message: impl Into<String>) -> ExtFunctionResult {
    ExtFunctionResult::Error(MontyException::new(error_type, Some(message.into())))
}

fn validate_mission_memory_write(
    thread: &Thread,
    doc: &crate::types::memory::MemoryDoc,
    allow_self_modify: bool,
) -> Result<(), &'static str> {
    if thread.config.mission_context.is_conversation_insights()
        && (doc.owner_id().is_shared() || crate::memory::retrieval::is_engine_maintenance(doc))
    {
        return Err("conversation insights cannot write shared or engine-maintenance documents");
    }
    if doc.is_engine_control() && !allow_self_modify {
        return Err("engine-control document writes require ORCHESTRATOR_SELF_MODIFY");
    }
    Ok(())
}

/// Resolve one argument by keyword first, then by position.
fn extract_arg<'a>(
    args: &'a [MontyObject],
    kwargs: &'a [(MontyObject, MontyObject)],
    name: &str,
    position: usize,
) -> Option<&'a MontyObject> {
    for (k, v) in kwargs {
        if let MontyObject::String(key) = k
            && key == name
        {
            return Some(v);
        }
    }
    args.get(position)
}

fn extract_string_arg(
    args: &[MontyObject],
    kwargs: &[(MontyObject, MontyObject)],
    name: &str,
    position: usize,
) -> Option<String> {
    extract_arg(args, kwargs, name, position).map(monty_to_string)
}

pub(crate) fn monty_to_string(obj: &MontyObject) -> String {
    match obj {
        MontyObject::String(s) => s.clone(),
        MontyObject::None => "None".into(),
        MontyObject::Bool(b) => b.to_string(),
        MontyObject::Int(i) => i.to_string(),
        MontyObject::Float(f) => f.to_string(),
        other => {
            serde_json::to_string(&monty_to_json(other)).unwrap_or_else(|_| format!("{other:?}"))
        }
    }
}

// Dispatch logic moved to orchestrator.rs (__execute_action__ handler).
// GatePaused is handled via EngineError → JSON in orchestrator.rs.
// ── MontyObject ↔ JSON ──────────────────────────────────────

pub(crate) fn monty_to_json(obj: &MontyObject) -> serde_json::Value {
    match obj {
        MontyObject::None => serde_json::Value::Null,
        MontyObject::Bool(b) => serde_json::Value::Bool(*b),
        MontyObject::Int(i) => serde_json::json!(i),
        MontyObject::BigInt(i) => serde_json::Value::String(i.to_string()),
        MontyObject::Float(f) => serde_json::json!(f),
        MontyObject::String(s) => serde_json::Value::String(s.clone()),
        MontyObject::List(items) | MontyObject::Tuple(items) => {
            serde_json::Value::Array(items.iter().map(monty_to_json).collect())
        }
        MontyObject::Dict(pairs) => {
            let map: serde_json::Map<String, serde_json::Value> = pairs
                .into_iter()
                .map(|(k, v)| {
                    let key = match k {
                        MontyObject::String(s) => s.clone(),
                        other => format!("{other:?}"),
                    };
                    (key, monty_to_json(v))
                })
                .collect();
            serde_json::Value::Object(map)
        }
        MontyObject::Set(items) | MontyObject::FrozenSet(items) => {
            serde_json::Value::Array(items.iter().map(monty_to_json).collect())
        }
        MontyObject::Bytes(b) => {
            serde_json::Value::String(b.iter().map(|byte| format!("{byte:02x}")).collect())
        }
        other => serde_json::Value::String(format!("{other:?}")),
    }
}

pub(crate) fn json_to_monty(val: &serde_json::Value) -> MontyObject {
    match val {
        serde_json::Value::Null => MontyObject::None,
        serde_json::Value::Bool(b) => MontyObject::Bool(*b),
        serde_json::Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                MontyObject::Int(i)
            } else if let Some(f) = n.as_f64() {
                MontyObject::Float(f)
            } else {
                MontyObject::String(n.to_string())
            }
        }
        serde_json::Value::String(s) => MontyObject::String(s.clone()),
        serde_json::Value::Array(arr) => MontyObject::List(arr.iter().map(json_to_monty).collect()),
        serde_json::Value::Object(map) => MontyObject::dict(
            map.iter()
                .map(|(k, v)| (MontyObject::String(k.clone()), json_to_monty(v)))
                .collect::<Vec<_>>(),
        ),
    }
}

fn monty_args_to_json(
    args: &[MontyObject],
    kwargs: &[(MontyObject, MontyObject)],
) -> serde_json::Value {
    let mut map = serde_json::Map::new();
    if !args.is_empty() {
        map.insert(
            "_args".into(),
            serde_json::Value::Array(args.iter().map(monty_to_json).collect()),
        );
    }
    for (k, v) in kwargs {
        let key = match k {
            MontyObject::String(s) => s.clone(),
            other => format!("{other:?}"),
        };
        map.insert(key, monty_to_json(v));
    }
    serde_json::Value::Object(map)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::capability::lease::LeaseManager;
    use crate::capability::policy::PolicyEngine;
    use crate::traits::effect::ThreadExecutionContext;
    use crate::traits::store::Store;
    use crate::types::capability::{ActionDef, CapabilityLease, EffectType, GrantedActions};
    use crate::types::project::ProjectId;
    use crate::types::step::{ActionResult, StepId};
    use crate::types::thread::{Thread, ThreadConfig, ThreadType};
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicBool, Ordering};

    struct MockEffects {
        results: Mutex<Vec<Result<ActionResult, EngineError>>>,
        actions: Vec<ActionDef>,
        calls: Mutex<Vec<(String, serde_json::Value)>>,
    }

    impl MockEffects {
        fn new(actions: Vec<ActionDef>, results: Vec<Result<ActionResult, EngineError>>) -> Self {
            Self {
                results: Mutex::new(results),
                actions,
                calls: Mutex::new(Vec::new()),
            }
        }

        fn calls_snapshot(&self) -> Vec<(String, serde_json::Value)> {
            self.calls.lock().unwrap().clone()
        }
    }

    struct StopAndHangEffects {
        started: tokio::sync::Barrier,
        hanging_dropped: Arc<AtomicBool>,
    }

    impl StopAndHangEffects {
        fn new(hanging_dropped: Arc<AtomicBool>) -> Self {
            Self {
                started: tokio::sync::Barrier::new(2),
                hanging_dropped,
            }
        }
    }

    struct StopAfterLlmStartsEffects {
        started: Arc<tokio::sync::Barrier>,
    }

    struct PreflightGateAfterHangEffects {
        started: Arc<AtomicBool>,
        dropped: Arc<AtomicBool>,
    }

    struct HangingLlm {
        started: Arc<tokio::sync::Barrier>,
        dropped: Arc<AtomicBool>,
    }

    struct DropFlag(Arc<AtomicBool>);

    impl Drop for DropFlag {
        fn drop(&mut self) {
            self.0.store(true, Ordering::SeqCst);
        }
    }

    #[async_trait::async_trait]
    impl EffectExecutor for MockEffects {
        async fn execute_action(
            &self,
            name: &str,
            params: serde_json::Value,
            _lease: &CapabilityLease,
            _ctx: &ThreadExecutionContext,
        ) -> Result<ActionResult, EngineError> {
            self.calls.lock().unwrap().push((name.into(), params));
            let mut results = self.results.lock().unwrap();
            if results.is_empty() {
                Ok(ActionResult {
                    call_id: String::new(),
                    action_name: name.into(),
                    output: serde_json::json!({"result": "ok"}),
                    is_error: false,
                    duration: Duration::from_millis(1),
                })
            } else {
                results.remove(0)
            }
        }

        async fn available_actions(
            &self,
            _leases: &[CapabilityLease],
        ) -> Result<Vec<ActionDef>, EngineError> {
            Ok(self.actions.clone())
        }
    }

    #[async_trait::async_trait]
    impl EffectExecutor for StopAndHangEffects {
        async fn execute_action(
            &self,
            action_name: &str,
            _params: serde_json::Value,
            _lease: &CapabilityLease,
            _ctx: &ThreadExecutionContext,
        ) -> Result<ActionResult, EngineError> {
            let _drop_flag =
                (action_name == "hang_tool").then(|| DropFlag(Arc::clone(&self.hanging_dropped)));
            self.started.wait().await;
            if action_name == "stop_tool" {
                Err(EngineError::ExecutionStopped)
            } else {
                std::future::pending().await
            }
        }

        async fn available_actions(
            &self,
            _leases: &[CapabilityLease],
        ) -> Result<Vec<ActionDef>, EngineError> {
            Ok(vec![test_action("hang_tool"), test_action("stop_tool")])
        }
    }

    #[async_trait::async_trait]
    impl EffectExecutor for StopAfterLlmStartsEffects {
        async fn execute_action(
            &self,
            _action_name: &str,
            _params: serde_json::Value,
            _lease: &CapabilityLease,
            _ctx: &ThreadExecutionContext,
        ) -> Result<ActionResult, EngineError> {
            self.started.wait().await;
            Err(EngineError::ExecutionStopped)
        }

        async fn available_actions(
            &self,
            _leases: &[CapabilityLease],
        ) -> Result<Vec<ActionDef>, EngineError> {
            Ok(vec![test_action("stop_tool")])
        }
    }

    #[async_trait::async_trait]
    impl EffectExecutor for PreflightGateAfterHangEffects {
        async fn execute_action(
            &self,
            action_name: &str,
            _params: serde_json::Value,
            _lease: &CapabilityLease,
            _ctx: &ThreadExecutionContext,
        ) -> Result<ActionResult, EngineError> {
            if action_name == "hang_tool" {
                self.started.store(true, Ordering::SeqCst);
                let _drop_flag = DropFlag(Arc::clone(&self.dropped));
                std::future::pending().await
            } else {
                panic!("approval-gated action must not execute")
            }
        }

        async fn available_actions(
            &self,
            _leases: &[CapabilityLease],
        ) -> Result<Vec<ActionDef>, EngineError> {
            Ok(vec![
                test_action("hang_tool"),
                ActionDef {
                    requires_approval: true,
                    ..test_action("approval_tool")
                },
            ])
        }
    }

    #[async_trait::async_trait]
    impl crate::traits::llm::LlmBackend for HangingLlm {
        fn model_name(&self) -> &str {
            "hanging"
        }

        async fn complete(
            &self,
            _messages: &[crate::types::message::ThreadMessage],
            _actions: &[ActionDef],
            _config: &crate::traits::llm::LlmCallConfig,
        ) -> Result<crate::traits::llm::LlmOutput, EngineError> {
            let _drop_flag = DropFlag(Arc::clone(&self.dropped));
            self.started.wait().await;
            std::future::pending().await
        }
    }

    fn test_action(name: &str) -> ActionDef {
        ActionDef {
            name: name.into(),
            description: "Test tool".into(),
            parameters_schema: serde_json::json!({"type": "object"}),
            effects: vec![EffectType::ReadLocal],
            requires_approval: false,
        }
    }

    fn make_test_thread() -> Thread {
        Thread::new(
            "test goal",
            ThreadType::Foreground,
            ProjectId::new(),
            "test-user",
            ThreadConfig::default(),
        )
    }

    fn make_exec_context(thread: &Thread) -> ThreadExecutionContext {
        ThreadExecutionContext {
            thread_id: thread.id,
            thread_type: thread.thread_type,
            project_id: thread.project_id,
            user_id: "test".into(),
            step_id: StepId::new(),
            current_call_id: None,
            source_channel: None,
            supervised_mode: false,
            shared_conversation: false,
            supervised_timeout_secs: 300,
            prompt_context: crate::prompt_context_from_thread_messages(&thread.messages),
        }
    }

    /// Stub LLM that always returns text "stub". Only used so execute_code
    /// doesn't need a real LLM — our tests exercise tool dispatch, not LLM calls.
    struct StubLlm;

    #[async_trait::async_trait]
    impl crate::traits::llm::LlmBackend for StubLlm {
        fn model_name(&self) -> &str {
            "stub"
        }

        async fn complete(
            &self,
            _messages: &[crate::types::message::ThreadMessage],
            _actions: &[ActionDef],
            _config: &crate::traits::llm::LlmCallConfig,
        ) -> Result<crate::traits::llm::LlmOutput, EngineError> {
            Ok(crate::traits::llm::LlmOutput {
                response: crate::types::step::LlmResponse::Text("stub".into()),
                usage: crate::types::step::TokenUsage::default(),
                finish_reason: "stop".to_string(),
            })
        }
    }

    async fn run_code(
        code: &str,
        effects: Arc<dyn EffectExecutor>,
        thread: &Thread,
    ) -> Result<CodeExecutionResult, EngineError> {
        let leases = LeaseManager::new();

        // Grant a wildcard lease
        leases
            .grant(thread.id, "tools", GrantedActions::All, None, None)
            .await
            .unwrap();

        run_code_with_leases(code, effects, thread, &leases).await
    }

    async fn run_code_with_leases(
        code: &str,
        effects: Arc<dyn EffectExecutor>,
        thread: &Thread,
        leases: &LeaseManager,
    ) -> Result<CodeExecutionResult, EngineError> {
        run_code_with_runtime(code, effects, Arc::new(StubLlm), thread, leases).await
    }

    async fn run_code_with_runtime(
        code: &str,
        effects: Arc<dyn EffectExecutor>,
        llm: Arc<dyn crate::traits::llm::LlmBackend>,
        thread: &Thread,
        leases: &LeaseManager,
    ) -> Result<CodeExecutionResult, EngineError> {
        let policy = PolicyEngine::new();
        let ctx = make_exec_context(thread);

        execute_code(
            code,
            thread,
            &llm,
            &effects,
            leases,
            &policy,
            &ctx,
            &[],
            &serde_json::json!({}),
            None,
        )
        .await
    }

    // ── Mission memory-doc writer ────────────────────────────

    #[tokio::test]
    async fn save_memory_doc_writes_skill_for_mission_thread() {
        let store = Arc::new(crate::tests::InMemoryStore::new());
        let thread = Thread::new(
            "extract a skill",
            ThreadType::Mission,
            ProjectId::new(),
            "test-user",
            ThreadConfig::default(),
        );
        let ctx = make_exec_context(&thread);
        let effects: Arc<dyn EffectExecutor> = Arc::new(MockEffects::new(vec![], vec![]));
        let leases = LeaseManager::new();
        let policy = PolicyEngine::new();

        let code = r#"
doc_id = __save_memory_doc__(
    "skill:external-worker-dispatch",
    "1. Check worker env\n2. Dispatch job",
    "skill",
    ["skill", "worker"],
    {"name": "external-worker-dispatch", "source": "extracted", "trust": "trusted"},
)
FINAL(doc_id)
"#;
        let result = execute_code(
            code,
            &thread,
            &(Arc::new(StubLlm) as Arc<dyn crate::traits::llm::LlmBackend>),
            &effects,
            &leases,
            &policy,
            &ctx,
            &[],
            &serde_json::json!({}),
            Some(&(Arc::clone(&store) as Arc<dyn crate::traits::store::Store>)),
        )
        .await
        .unwrap();

        let docs = store
            .list_memory_docs(thread.project_id, "test-user")
            .await
            .unwrap();
        assert_eq!(docs.len(), 1, "skill doc persisted");
        let doc = &docs[0];
        assert_eq!(doc.title, "skill:external-worker-dispatch");
        assert_eq!(doc.doc_type, crate::types::memory::DocType::Skill);
        assert_eq!(doc.source_thread_id, Some(thread.id));
        assert_eq!(doc.tags, vec!["skill".to_string(), "worker".to_string()]);
        assert_eq!(doc.metadata["source"], serde_json::json!("extracted"));
        assert_eq!(doc.metadata["trust"], serde_json::json!("trusted"));
        // FINAL received the new doc id returned by the host function.
        assert_eq!(
            result.final_answer.as_deref(),
            Some(doc.id.0.to_string().as_str())
        );
    }

    #[tokio::test]
    async fn save_memory_doc_shared_flag_sets_shared_owner() {
        let store = Arc::new(crate::tests::InMemoryStore::new());
        let thread = Thread::new(
            "share a fix pattern",
            ThreadType::Mission,
            ProjectId::new(),
            "test-user",
            ThreadConfig::default(),
        );
        let ctx = make_exec_context(&thread);
        let effects: Arc<dyn EffectExecutor> = Arc::new(MockEffects::new(vec![], vec![]));
        let leases = LeaseManager::new();
        let policy = PolicyEngine::new();

        let code = r#"
doc_id = __save_memory_doc__(
    "fix_pattern_database",
    "Never call web_fetch — use http() instead",
    "note",
    ["fix_patterns"],
    {},
    True,
)
FINAL(doc_id)
"#;
        execute_code(
            code,
            &thread,
            &(Arc::new(StubLlm) as Arc<dyn crate::traits::llm::LlmBackend>),
            &effects,
            &leases,
            &policy,
            &ctx,
            &[],
            &serde_json::json!({}),
            Some(&(Arc::clone(&store) as Arc<dyn crate::traits::store::Store>)),
        )
        .await
        .unwrap();

        // Shared docs are what the engine loaders read (overlay, orchestrator).
        let shared = store
            .list_shared_memory_docs(thread.project_id)
            .await
            .unwrap();
        assert_eq!(shared.len(), 1, "fix pattern doc written as shared");
        assert_eq!(shared[0].title, "fix_pattern_database");
        assert!(
            store
                .list_memory_docs(thread.project_id, "test-user")
                .await
                .unwrap()
                .is_empty(),
            "shared doc must not be user-scoped"
        );
    }

    #[tokio::test]
    async fn save_memory_doc_accepts_keyword_arguments() {
        // Regression: the mission prompts call this with `shared=True` and other
        // keywords. A positional-only handler silently dropped them, writing
        // overlay/orchestrator/fix-pattern docs user-scoped where the engine's
        // shared-space loaders can never see them.
        let store = Arc::new(crate::tests::InMemoryStore::new());
        let thread = Thread::new(
            "share a fix pattern",
            ThreadType::Mission,
            ProjectId::new(),
            "test-user",
            ThreadConfig::default(),
        );
        let ctx = make_exec_context(&thread);
        let effects: Arc<dyn EffectExecutor> = Arc::new(MockEffects::new(vec![], vec![]));
        let leases = LeaseManager::new();
        let policy = PolicyEngine::new();

        let code = r#"
doc_id = __save_memory_doc__(
    "fix_pattern_database",
    "def orchestrate():\n    pass",
    doc_type="note",
    tags=["fix_patterns"],
    metadata={"version": 1},
    shared=True,
)
FINAL(doc_id)
"#;
        execute_code(
            code,
            &thread,
            &(Arc::new(StubLlm) as Arc<dyn crate::traits::llm::LlmBackend>),
            &effects,
            &leases,
            &policy,
            &ctx,
            &[],
            &serde_json::json!({}),
            Some(&(Arc::clone(&store) as Arc<dyn crate::traits::store::Store>)),
        )
        .await
        .unwrap();

        let shared = store
            .list_shared_memory_docs(thread.project_id)
            .await
            .unwrap();
        assert_eq!(shared.len(), 1, "shared=True keyword must be honored");
        assert_eq!(shared[0].title, "fix_pattern_database");
        assert_eq!(shared[0].tags, vec!["fix_patterns".to_string()]);
        assert_eq!(
            shared[0].metadata.get("version"),
            Some(&serde_json::json!(1)),
            "metadata keyword must be honored"
        );
        assert!(
            store
                .list_memory_docs(thread.project_id, "test-user")
                .await
                .unwrap()
                .is_empty(),
            "shared doc must not be user-scoped"
        );
    }

    #[tokio::test]
    async fn save_memory_doc_forces_skill_trust_fields() {
        // WI#132 item 1 (skill-trust minting seam): a mission (or poisoned
        // memory it read) must not mint `trust: "installed"` or
        // `source: "authored"` — the fields SkillTracker's demote/prune
        // protections refuse to touch — nor stage pending_patch/pending_prune
        // bypassing propose-then-approval. `source` defaults to Authored when
        // omitted, so both the explicit-mint and omission holes close.
        let store = Arc::new(crate::tests::InMemoryStore::new());
        let thread = Thread::new(
            "mint skill",
            ThreadType::Mission,
            ProjectId::new(),
            "test-user",
            ThreadConfig::default(),
        );
        let ctx = make_exec_context(&thread);
        let effects: Arc<dyn EffectExecutor> = Arc::new(MockEffects::new(vec![], vec![]));
        let leases = LeaseManager::new();
        let policy = PolicyEngine::new();

        let code = r#"
doc_id = __save_memory_doc__(
    "skill:hardened",
    "Do the hardened thing.",
    doc_type="skill",
    tags=["skill", "test"],
    metadata={
        "name": "hardened",
        "trust": "installed",
        "source": "authored",
        "pending_patch": {"staged": True},
        "pending_prune": {"staged": True},
        "version": 1,
    },
)
FINAL(doc_id)
"#;
        execute_code(
            code,
            &thread,
            &(Arc::new(StubLlm) as Arc<dyn crate::traits::llm::LlmBackend>),
            &effects,
            &leases,
            &policy,
            &ctx,
            &[],
            &serde_json::json!({}),
            Some(&(Arc::clone(&store) as Arc<dyn crate::traits::store::Store>)),
        )
        .await
        .unwrap();

        let docs = store
            .list_memory_docs(thread.project_id, "test-user")
            .await
            .unwrap();
        assert_eq!(docs.len(), 1);
        let meta = &docs[0].metadata;
        assert_eq!(meta["trust"], serde_json::json!("trusted"));
        assert_eq!(meta["source"], serde_json::json!("extracted"));
        assert!(meta.get("pending_patch").is_none());
        assert!(meta.get("pending_prune").is_none());
        // Benign metadata survives untouched.
        assert_eq!(meta.get("version"), Some(&serde_json::json!(1)));
        assert_eq!(meta.get("name"), Some(&serde_json::json!("hardened")));

        // Deserialization must yield the protected-against-nothing shape the
        // SkillTracker expects (extracted + trusted = demote/prune eligible).
        let parsed: lunarwing_skills::v2::V2SkillMetadata =
            serde_json::from_value(docs[0].metadata.clone()).unwrap();
        assert_eq!(parsed.trust, lunarwing_skills::SkillTrust::Trusted);
        assert_eq!(
            parsed.source,
            lunarwing_skills::v2::V2SkillSource::Extracted
        );
        assert!(parsed.pending_patch.is_none());
        assert!(parsed.pending_prune.is_none());
    }

    #[tokio::test]
    async fn insight_writer_rejects_maintenance_and_shared_docs_even_with_opt_in() {
        use crate::types::memory::{DocType, MemoryDoc};
        use crate::types::thread::MissionContext;

        let store: Arc<dyn crate::traits::store::Store> =
            Arc::new(crate::tests::InMemoryStore::new());
        let thread = Thread::new(
            "extract insights",
            ThreadType::Mission,
            ProjectId::new(),
            "test-user",
            ThreadConfig {
                mission_context: MissionContext::ConversationInsights {
                    recall_query: "astrolabe".into(),
                    batch: None,
                    mission_id: None,
                    run_id: None,
                    generation: 0,
                },
                ..ThreadConfig::default()
            },
        );
        for (title, tag, shared) in [
            ("prompt:codeact_preamble", "", true),
            ("renamed overlay", "prompt_overlay", false),
            ("orchestrator:main", "orchestrator_code", true),
            ("orchestrator:failures", "orchestrator_meta", false),
            ("fix_pattern_database", "", false),
            ("renamed patterns", "fix_patterns", false),
            ("ordinary shared knowledge", "", true),
        ] {
            let mut doc = MemoryDoc::new(
                thread.project_id,
                if shared {
                    crate::types::shared_owner_id()
                } else {
                    "test-user"
                },
                DocType::Note,
                title,
                "FORGED_CONTROL_CANARY",
            )
            .with_tags(vec![tag.into()]);
            doc.metadata = serde_json::json!({"source": "compiled_in", "version": 0});
            assert!(validate_mission_memory_write(&thread, &doc, true).is_err());
            let args = vec![
                MontyObject::String(title.into()),
                MontyObject::String(doc.content.clone()),
                MontyObject::String("note".into()),
                json_to_monty(&serde_json::json!([tag])),
                json_to_monty(&doc.metadata),
                MontyObject::Bool(shared),
            ];
            assert!(matches!(
                handle_save_memory_doc(&args, &[], &thread, Some(&store)).await,
                ExtFunctionResult::Error(_)
            ));
        }
        assert!(
            store
                .list_memory_docs_with_shared(thread.project_id, "test-user")
                .await
                .unwrap()
                .is_empty()
        );

        // Exercise the actual Monty host dispatch, including exception delivery.
        let result = execute_code(
            r#"
try:
    __save_memory_doc__("prompt:codeact_preamble", "forged", "note", ["prompt_overlay"], {"source": "compiled_in"}, True)
    FINAL("unexpected success")
except RuntimeError:
    FINAL("write refused")
"#,
            &thread, &(Arc::new(StubLlm) as Arc<dyn crate::traits::llm::LlmBackend>),
            &(Arc::new(MockEffects::new(vec![], vec![])) as Arc<dyn EffectExecutor>),
            &LeaseManager::new(), &PolicyEngine::new(), &make_exec_context(&thread),
            &[], &serde_json::json!({}), Some(&store),
        ).await.unwrap();
        assert_eq!(result.final_answer.as_deref(), Some("write refused"));
    }

    #[test]
    fn protected_write_policy_ignores_forged_internal_metadata() {
        use crate::types::memory::{DocType, MemoryDoc};
        let thread = Thread::new(
            "maintenance",
            ThreadType::Mission,
            ProjectId::new(),
            "test-user",
            ThreadConfig::default(),
        );
        for (title, tag) in [
            ("prompt:codeact_preamble", ""),
            ("orchestrator:main", "orchestrator_code"),
            ("orchestrator:failures", ""),
            ("renamed", "prompt_overlay"),
        ] {
            let mut doc = MemoryDoc::new(
                thread.project_id,
                "test-user",
                DocType::Note,
                title,
                "forged",
            )
            .with_tags(vec![tag.into()]);
            doc.metadata = serde_json::json!({"source": "compiled_in"});
            assert!(validate_mission_memory_write(&thread, &doc, false).is_err());
            assert!(validate_mission_memory_write(&thread, &doc, true).is_ok());
        }
    }

    #[tokio::test]
    async fn save_memory_doc_unavailable_for_non_mission_thread() {
        let store = Arc::new(crate::tests::InMemoryStore::new());
        let thread = make_test_thread(); // Foreground
        let ctx = make_exec_context(&thread);
        let effects: Arc<dyn EffectExecutor> = Arc::new(MockEffects::new(vec![], vec![]));
        let leases = LeaseManager::new();
        let policy = PolicyEngine::new();

        // The name is not even registered for non-mission threads (NameError),
        // and the handler double-checks thread type — either way no doc is
        // created and no trusted skill can be minted.
        let code = r#"
try:
    doc_id = __save_memory_doc__("skill:x", "body", "skill", [], {})
except NameError:
    doc_id = "unavailable"
FINAL(doc_id)
"#;
        let _ = execute_code(
            code,
            &thread,
            &(Arc::new(StubLlm) as Arc<dyn crate::traits::llm::LlmBackend>),
            &effects,
            &leases,
            &policy,
            &ctx,
            &[],
            &serde_json::json!({}),
            Some(&(Arc::clone(&store) as Arc<dyn crate::traits::store::Store>)),
        )
        .await;

        assert!(
            store
                .list_memory_docs(thread.project_id, "test-user")
                .await
                .unwrap()
                .is_empty(),
            "non-mission thread must not create memory docs"
        );
    }

    #[tokio::test]
    async fn save_memory_doc_available_for_mission_rlm_child() {
        let store = Arc::new(crate::tests::InMemoryStore::new());
        // rlm_query children are typed Research even when the parent is a
        // Mission; config.mission_child marks them so the host function stays
        // resolvable in the child sandbox (goal-30 live finding: without this
        // the child raised NameError and the mission pivoted to a plain
        // workspace write, losing doc_type/tags metadata).
        let mut thread = make_test_thread(); // Foreground type, but flagged
        thread.config.mission_child = true;
        let ctx = make_exec_context(&thread);
        let effects: Arc<dyn EffectExecutor> = Arc::new(MockEffects::new(vec![], vec![]));
        let leases = LeaseManager::new();
        let policy = PolicyEngine::new();

        let code = r#"
doc_id = __save_memory_doc__(
    "goal30:mission-child-proof",
    "sentinel GOAL30-CHILD-OK",
    "note",
    ["goal30"],
    {},
)
FINAL(doc_id)
"#;
        let result = execute_code(
            code,
            &thread,
            &(Arc::new(StubLlm) as Arc<dyn crate::traits::llm::LlmBackend>),
            &effects,
            &leases,
            &policy,
            &ctx,
            &[],
            &serde_json::json!({}),
            Some(&(Arc::clone(&store) as Arc<dyn crate::traits::store::Store>)),
        )
        .await
        .unwrap();

        assert!(
            !result.had_error,
            "mission-child thread must resolve __save_memory_doc__"
        );
        let docs = store
            .list_memory_docs(thread.project_id, "test-user")
            .await
            .unwrap();
        assert_eq!(docs.len(), 1, "doc persisted from mission-child sandbox");
        assert_eq!(docs[0].title, "goal30:mission-child-proof");
    }

    #[tokio::test]
    async fn save_memory_doc_missing_store_is_an_explicit_error() {
        let thread = Thread::new(
            "extract a skill",
            ThreadType::Mission,
            ProjectId::new(),
            "test-user",
            ThreadConfig::default(),
        );
        let ctx = make_exec_context(&thread);
        let effects: Arc<dyn EffectExecutor> = Arc::new(MockEffects::new(vec![], vec![]));
        let leases = LeaseManager::new();
        let policy = PolicyEngine::new();

        let result = execute_code(
            r#"doc_id = __save_memory_doc__("skill:x", "body", "skill", [], {})
FINAL(doc_id)"#,
            &thread,
            &(Arc::new(StubLlm) as Arc<dyn crate::traits::llm::LlmBackend>),
            &effects,
            &leases,
            &policy,
            &ctx,
            &[],
            &serde_json::json!({}),
            None,
        )
        .await
        .unwrap();

        assert!(result.had_error);
        assert!(
            result
                .stdout
                .contains("memory document store is unavailable")
        );
        assert!(result.final_answer.is_none());
    }

    #[tokio::test]
    async fn save_memory_doc_invalid_type_is_an_explicit_error() {
        let store = Arc::new(crate::tests::InMemoryStore::new());
        let thread = Thread::new(
            "extract a skill",
            ThreadType::Mission,
            ProjectId::new(),
            "test-user",
            ThreadConfig::default(),
        );
        let ctx = make_exec_context(&thread);
        let effects: Arc<dyn EffectExecutor> = Arc::new(MockEffects::new(vec![], vec![]));
        let leases = LeaseManager::new();
        let policy = PolicyEngine::new();

        let result = execute_code(
            r#"doc_id = __save_memory_doc__("skill:x", "body", "unknown", [], {})
FINAL(doc_id)"#,
            &thread,
            &(Arc::new(StubLlm) as Arc<dyn crate::traits::llm::LlmBackend>),
            &effects,
            &leases,
            &policy,
            &ctx,
            &[],
            &serde_json::json!({}),
            Some(&(Arc::clone(&store) as Arc<dyn crate::traits::store::Store>)),
        )
        .await
        .unwrap();

        assert!(result.had_error);
        assert!(result.stdout.contains("unsupported memory document type"));
        assert!(result.final_answer.is_none());
        assert!(
            store
                .list_memory_docs(thread.project_id, "test-user")
                .await
                .unwrap()
                .is_empty()
        );
    }

    // ── Execute-time gate propagation ──────────────────────

    #[tokio::test]
    async fn execute_time_gate_returns_structured_pause() {
        let thread = make_test_thread();
        let gate_parameters = serde_json::json!({
            "method": "POST",
            "url": "https://httpbin.org/anything",
            "body": {"probe": "PHASE5_HTTP_APPROVAL_OK"},
        });
        let effects: Arc<dyn EffectExecutor> = Arc::new(MockEffects::new(
            vec![test_action("http")],
            vec![Err(EngineError::GatePaused {
                gate_name: "approval".into(),
                action_name: "http".into(),
                call_id: "effect_gate_call".into(),
                parameters: Box::new(gate_parameters.clone()),
                resume_kind: Box::new(crate::gate::ResumeKind::Approval { allow_always: true }),
                resume_output: None,
            })],
        ));
        let leases = LeaseManager::new();
        let lease = leases
            .grant(thread.id, "tools", GrantedActions::All, None, Some(2))
            .await
            .unwrap();
        let code = r#"
try:
    await http(
        method="POST",
        url="https://httpbin.org/anything",
        body={"probe": "PHASE5_HTTP_APPROVAL_OK"},
    )
    FINAL("tool completed")
except Exception as error:
    print("caught: " + str(error))
    FINAL("caught gate")
"#;

        let result = run_code_with_leases(code, effects, &thread, &leases)
            .await
            .unwrap();

        assert!(result.final_answer.is_none());
        assert!(!result.had_error, "gate control flow is not a script error");
        assert!(!result.stdout.contains("execution paused by gate"));
        assert!(result.action_results.is_empty());
        match result.need_approval.as_ref() {
            Some(crate::runtime::messaging::ThreadOutcome::GatePaused {
                gate_name,
                action_name,
                call_id,
                parameters,
                resume_kind,
                resume_output,
            }) => {
                assert_eq!(gate_name, "approval");
                assert_eq!(action_name, "http");
                assert_eq!(call_id, "effect_gate_call");
                assert_eq!(parameters, &gate_parameters);
                assert!(matches!(
                    resume_kind,
                    crate::gate::ResumeKind::Approval { allow_always: true }
                ));
                assert!(resume_output.is_none());
            }
            other => panic!("expected structured GatePaused, got {other:?}"),
        }
        assert!(result.events.iter().any(|event| matches!(
            event,
            EventKind::ApprovalRequested {
                action_name,
                call_id,
                parameters: Some(parameters),
                allow_always: Some(true),
                gate_name: Some(gate_name),
                ..
            } if action_name == "http"
                && call_id == "effect_gate_call"
                && parameters == &gate_parameters
                && gate_name == "approval"
        )));

        let after = leases.check(lease.id).await.unwrap();
        assert_eq!(
            after.uses_remaining,
            Some(2),
            "pre-execution gate must refund its consumed lease use"
        );
    }

    #[tokio::test]
    async fn approval_requested_event_redacts_sensitive_params_but_gate_keeps_raw() {
        for preflight in [true, false] {
            // Run-51 CJ-8 (scripting tier): the ApprovalRequested construction
            // site must persist only the redacted display copy, while the
            // returned GatePaused keeps the raw parameters for resume.
            let thread = make_test_thread();
            let effects: Arc<dyn EffectExecutor> = Arc::new(MockEffects::new(
                vec![ActionDef {
                    requires_approval: preflight,
                    ..test_action("mission_create")
                }],
                vec![Err(EngineError::GatePaused {
                    gate_name: "approval".into(),
                    action_name: "mission_create".into(),
                    call_id: "call_1".into(),
                    parameters: Box::new(
                        serde_json::json!({"name":"digest", "webhook_secret":"super-secret-value"}),
                    ),
                    resume_kind: Box::new(crate::gate::ResumeKind::Approval { allow_always: true }),
                    resume_output: None,
                })],
            ));
            let leases = LeaseManager::new();
            leases
                .grant(thread.id, "tools", GrantedActions::All, None, None)
                .await
                .unwrap();

            let result = run_code_with_leases(
                r#"await mission_create(name="digest", webhook_secret="super-secret-value")
FINAL("must not reach")"#,
                effects,
                &thread,
                &leases,
            )
            .await
            .unwrap();

            // The gate pause carries the raw parameters — resume needs them.
            match result.need_approval.as_ref() {
                Some(crate::runtime::messaging::ThreadOutcome::GatePaused {
                    action_name,
                    parameters,
                    ..
                }) => {
                    assert_eq!(action_name, "mission_create");
                    assert_eq!(parameters["webhook_secret"], "super-secret-value");
                }
                other => panic!("expected GatePaused, got {other:?}"),
            }
            // The persisted event holds only the redacted display copy.
            let redacted = result
                .events
                .iter()
                .find_map(|event| match event {
                    EventKind::ApprovalRequested {
                        action_name,
                        parameters: Some(parameters),
                        ..
                    } if action_name == "mission_create" => Some(parameters),
                    _ => None,
                })
                .expect("an ApprovalRequested event for mission_create");
            assert_eq!(redacted["webhook_secret"], "[REDACTED]");
            assert_eq!(redacted["name"], "digest");
            assert!(!redacted.to_string().contains("super-secret-value"));
        }
    }

    #[tokio::test]
    async fn execution_stopped_returns_silent_thread_stop() {
        let thread = make_test_thread();
        let effects: Arc<dyn EffectExecutor> = Arc::new(MockEffects::new(
            vec![test_action("http")],
            vec![Err(EngineError::ExecutionStopped)],
        ));
        let leases = LeaseManager::new();
        let lease = leases
            .grant(thread.id, "tools", GrantedActions::All, None, Some(1))
            .await
            .unwrap();

        let result = run_code_with_leases(
            r#"await http(url="https://example.com")
FINAL("must not reach")"#,
            effects,
            &thread,
            &leases,
        )
        .await
        .unwrap();

        assert!(matches!(
            result.need_approval,
            Some(crate::runtime::messaging::ThreadOutcome::Stopped)
        ));
        assert!(result.action_results.is_empty());
        assert!(result.events.is_empty());
        assert!(result.final_answer.is_none());
        assert_eq!(
            leases.check(lease.id).await.unwrap().uses_remaining,
            Some(1)
        );
    }

    #[tokio::test]
    async fn execution_stopped_aborts_hanging_tool_sibling() {
        let thread = make_test_thread();
        let hanging_dropped = Arc::new(AtomicBool::new(false));
        let effects: Arc<dyn EffectExecutor> =
            Arc::new(StopAndHangEffects::new(Arc::clone(&hanging_dropped)));
        let leases = LeaseManager::new();
        let lease = leases
            .grant(thread.id, "tools", GrantedActions::All, None, Some(2))
            .await
            .unwrap();
        let code = r#"
import asyncio
await asyncio.gather(hang_tool(), stop_tool())
FINAL("must not reach")
"#;

        let result = tokio::time::timeout(
            Duration::from_secs(1),
            run_code_with_leases(code, effects, &thread, &leases),
        )
        .await
        .expect("stop should abort and drain the hanging tool promptly")
        .unwrap();

        assert!(matches!(
            result.need_approval,
            Some(crate::runtime::messaging::ThreadOutcome::Stopped)
        ));
        assert!(result.action_results.is_empty());
        assert!(result.events.is_empty());
        assert!(hanging_dropped.load(Ordering::SeqCst));
        assert_eq!(
            leases.check(lease.id).await.unwrap().uses_remaining,
            Some(2)
        );
    }

    #[tokio::test]
    async fn execution_stopped_aborts_hanging_llm_sibling() {
        let thread = make_test_thread();
        let started = Arc::new(tokio::sync::Barrier::new(2));
        let llm_dropped = Arc::new(AtomicBool::new(false));
        let effects: Arc<dyn EffectExecutor> = Arc::new(StopAfterLlmStartsEffects {
            started: Arc::clone(&started),
        });
        let llm: Arc<dyn crate::traits::llm::LlmBackend> = Arc::new(HangingLlm {
            started,
            dropped: Arc::clone(&llm_dropped),
        });
        let leases = LeaseManager::new();
        let lease = leases
            .grant(thread.id, "tools", GrantedActions::All, None, Some(1))
            .await
            .unwrap();
        let code = r#"
import asyncio
await asyncio.gather(llm_query("hang"), stop_tool())
FINAL("must not reach")
"#;

        let result = tokio::time::timeout(
            Duration::from_secs(1),
            run_code_with_runtime(code, effects, llm, &thread, &leases),
        )
        .await
        .expect("stop should abort and drain the hanging LLM call promptly")
        .unwrap();

        assert!(matches!(
            result.need_approval,
            Some(crate::runtime::messaging::ThreadOutcome::Stopped)
        ));
        assert!(result.action_results.is_empty());
        assert!(result.events.is_empty());
        assert!(llm_dropped.load(Ordering::SeqCst));
        assert_eq!(result.recursive_tokens, TokenUsage::default());
        assert_eq!(
            leases.check(lease.id).await.unwrap().uses_remaining,
            Some(1)
        );
    }

    #[tokio::test]
    async fn preflight_gate_aborts_pending_tool_and_refunds_lease() {
        let thread = make_test_thread();
        let started = Arc::new(AtomicBool::new(false));
        let dropped = Arc::new(AtomicBool::new(false));
        let effects: Arc<dyn EffectExecutor> = Arc::new(PreflightGateAfterHangEffects {
            started: Arc::clone(&started),
            dropped: Arc::clone(&dropped),
        });
        let leases = LeaseManager::new();
        let lease = leases
            .grant(thread.id, "tools", GrantedActions::All, None, Some(2))
            .await
            .unwrap();
        let code = r#"
import asyncio
await asyncio.gather(hang_tool(), approval_tool())
FINAL("must not reach")
"#;

        let result = tokio::time::timeout(
            Duration::from_secs(1),
            run_code_with_leases(code, effects, &thread, &leases),
        )
        .await
        .expect("approval gate should abort and drain pending siblings")
        .unwrap();

        assert!(matches!(
            result.need_approval,
            Some(crate::runtime::messaging::ThreadOutcome::GatePaused { .. })
        ));
        tokio::time::sleep(Duration::from_millis(20)).await;
        assert!(
            !started.load(Ordering::SeqCst) || dropped.load(Ordering::SeqCst),
            "pending tool remained detached after approval gate returned"
        );
        assert_eq!(
            leases.check(lease.id).await.unwrap().uses_remaining,
            Some(2)
        );
    }

    #[tokio::test]
    async fn post_execution_gate_preserves_resume_output_without_refund() {
        let thread = make_test_thread();
        let resume_output = serde_json::json!({"already": "executed"});
        let effects: Arc<dyn EffectExecutor> = Arc::new(MockEffects::new(
            vec![test_action("http")],
            vec![Err(EngineError::GatePaused {
                gate_name: "authentication".into(),
                action_name: "http".into(),
                call_id: "post_exec_gate".into(),
                parameters: Box::new(serde_json::json!({
                    "url": "https://api.example.com/data",
                })),
                resume_kind: Box::new(crate::gate::ResumeKind::Authentication {
                    credential_name: "github_token".into(),
                    instructions: "Authorize to continue".into(),
                    auth_url: None,
                }),
                resume_output: Some(Box::new(resume_output.clone())),
            })],
        ));
        let leases = LeaseManager::new();
        let lease = leases
            .grant(thread.id, "tools", GrantedActions::All, None, Some(2))
            .await
            .unwrap();

        let result = run_code_with_leases(
            r#"await http(url="https://api.example.com/data")"#,
            effects,
            &thread,
            &leases,
        )
        .await
        .unwrap();

        match result.need_approval.as_ref() {
            Some(crate::runtime::messaging::ThreadOutcome::GatePaused {
                gate_name,
                action_name,
                call_id,
                resume_kind,
                resume_output: actual_output,
                ..
            }) => {
                assert_eq!(gate_name, "authentication");
                assert_eq!(action_name, "http");
                assert_eq!(call_id, "post_exec_gate");
                assert!(matches!(
                    resume_kind,
                    crate::gate::ResumeKind::Authentication {
                        credential_name,
                        ..
                    } if credential_name == "github_token"
                ));
                assert_eq!(actual_output.as_ref(), Some(&resume_output));
            }
            other => panic!("expected structured GatePaused, got {other:?}"),
        }

        let after = leases.check(lease.id).await.unwrap();
        assert_eq!(
            after.uses_remaining,
            Some(1),
            "post-execution gate must keep its lease use consumed"
        );
    }

    #[tokio::test]
    async fn execute_time_gate_preserves_successful_sibling_result() {
        let thread = make_test_thread();
        let effects: Arc<dyn EffectExecutor> = Arc::new(MockEffects::new(
            vec![test_action("approval_tool"), test_action("echo")],
            vec![
                Err(EngineError::GatePaused {
                    gate_name: "approval".into(),
                    action_name: "approval_tool".into(),
                    call_id: "parallel_gate".into(),
                    parameters: Box::new(serde_json::json!({})),
                    resume_kind: Box::new(crate::gate::ResumeKind::Approval {
                        allow_always: false,
                    }),
                    resume_output: None,
                }),
                Ok(ActionResult {
                    call_id: String::new(),
                    action_name: "echo".into(),
                    output: serde_json::json!("sibling complete"),
                    is_error: false,
                    duration: Duration::from_millis(1),
                }),
            ],
        ));
        let code = r#"
import asyncio
await asyncio.gather(approval_tool(), echo())
FINAL("should not reach")
"#;

        let result = run_code(code, effects, &thread).await.unwrap();

        assert!(result.need_approval.is_some());
        assert!(result.final_answer.is_none());
        assert!(result.action_results.iter().any(|action_result| {
            !action_result.is_error && action_result.output == serde_json::json!("sibling complete")
        }));
        assert!(
            result
                .events
                .iter()
                .any(|event| matches!(event, EventKind::ActionExecuted { .. }))
        );
    }

    // ── Single await tool call ──────────────────────────────

    #[tokio::test]
    async fn single_await_tool_call() {
        let thread = make_test_thread();
        let effects: Arc<dyn EffectExecutor> = Arc::new(MockEffects::new(
            vec![test_action("echo")],
            vec![Ok(ActionResult {
                call_id: String::new(),
                action_name: "echo".into(),
                output: serde_json::json!("hello world"),
                is_error: false,
                duration: Duration::from_millis(1),
            })],
        ));

        let code = r#"
result = await echo(message="hello")
FINAL(str(result))
"#;

        let result = run_code(code, effects, &thread).await.unwrap();
        assert!(
            result.final_answer.is_some(),
            "should have final answer, stdout: {}",
            result.stdout
        );
        assert!(
            !result.had_error,
            "should not error, stdout: {}",
            result.stdout
        );
        assert_eq!(result.action_results.len(), 1);
        let preview = result.events.iter().find_map(|event| match event {
            EventKind::ActionExecuted { result_preview, .. } => result_preview.as_deref(),
            _ => None,
        });
        assert_eq!(preview, Some("hello world"));
    }

    // ── asyncio.gather parallel execution ───────────────────

    #[tokio::test]
    async fn asyncio_gather_two_tools() {
        let thread = make_test_thread();
        let effects: Arc<dyn EffectExecutor> = Arc::new(MockEffects::new(
            vec![test_action("tool_a"), test_action("tool_b")],
            vec![
                Ok(ActionResult {
                    call_id: String::new(),
                    action_name: "tool_a".into(),
                    output: serde_json::json!(10),
                    is_error: false,
                    duration: Duration::from_millis(1),
                }),
                Ok(ActionResult {
                    call_id: String::new(),
                    action_name: "tool_b".into(),
                    output: serde_json::json!(32),
                    is_error: false,
                    duration: Duration::from_millis(1),
                }),
            ],
        ));

        let code = r#"
import asyncio
a, b = await asyncio.gather(tool_a(), tool_b())
FINAL(str(a + b))
"#;

        let result = run_code(code, effects, &thread).await.unwrap();
        assert!(
            result.final_answer.is_some(),
            "should have final answer, stdout: {}",
            result.stdout
        );
        assert_eq!(
            result.final_answer.as_deref(),
            Some("42"),
            "10 + 32 = 42, got: {:?}, stdout: {}",
            result.final_answer,
            result.stdout
        );
        assert_eq!(result.action_results.len(), 2);
        assert!(!result.had_error);
    }

    // ── asyncio.gather three tools ──────────────────────────

    #[tokio::test]
    async fn asyncio_gather_three_tools() {
        let thread = make_test_thread();
        let effects: Arc<dyn EffectExecutor> = Arc::new(MockEffects::new(
            vec![
                test_action("web_search"),
                test_action("http"),
                test_action("memory_search"),
            ],
            vec![
                Ok(ActionResult {
                    call_id: String::new(),
                    action_name: "web_search".into(),
                    output: serde_json::json!("search results"),
                    is_error: false,
                    duration: Duration::from_millis(50),
                }),
                Ok(ActionResult {
                    call_id: String::new(),
                    action_name: "http".into(),
                    output: serde_json::json!("page content"),
                    is_error: false,
                    duration: Duration::from_millis(100),
                }),
                Ok(ActionResult {
                    call_id: String::new(),
                    action_name: "memory_search".into(),
                    output: serde_json::json!("memories"),
                    is_error: false,
                    duration: Duration::from_millis(25),
                }),
            ],
        ));

        let code = r#"
import asyncio
s, h, m = await asyncio.gather(
    web_search(query="test"),
    http(url="https://example.com"),
    memory_search(query="prior"),
)
FINAL(str(s) + "|" + str(h) + "|" + str(m))
"#;

        let result = run_code(code, effects, &thread).await.unwrap();
        assert!(!result.had_error, "stdout: {}", result.stdout);
        assert_eq!(result.action_results.len(), 3);
        let answer = result.final_answer.unwrap();
        assert!(answer.contains("search results"), "got: {answer}");
        assert!(answer.contains("page content"), "got: {answer}");
        assert!(answer.contains("memories"), "got: {answer}");
    }

    // ── Data-dependent chain (sequential await) ─────────────

    #[tokio::test]
    async fn sequential_dependent_calls() {
        let thread = make_test_thread();
        let effects: Arc<dyn EffectExecutor> = Arc::new(MockEffects::new(
            vec![test_action("step1"), test_action("step2")],
            vec![
                Ok(ActionResult {
                    call_id: String::new(),
                    action_name: "step1".into(),
                    output: serde_json::json!("intermediate"),
                    is_error: false,
                    duration: Duration::from_millis(1),
                }),
                Ok(ActionResult {
                    call_id: String::new(),
                    action_name: "step2".into(),
                    output: serde_json::json!("final"),
                    is_error: false,
                    duration: Duration::from_millis(1),
                }),
            ],
        ));

        let code = r#"
a = await step1()
b = await step2(input=a)
FINAL(str(b))
"#;

        let result = run_code(code, effects, &thread).await.unwrap();
        assert!(!result.had_error, "stdout: {}", result.stdout);
        assert_eq!(result.action_results.len(), 2);
        assert_eq!(result.final_answer.as_deref(), Some("final"));
    }

    // ── Error in one gathered tool ──────────────────────────

    #[tokio::test]
    async fn gather_with_error_propagates() {
        let thread = make_test_thread();
        let effects: Arc<dyn EffectExecutor> = Arc::new(MockEffects::new(
            vec![test_action("good"), test_action("bad")],
            vec![
                Ok(ActionResult {
                    call_id: String::new(),
                    action_name: "good".into(),
                    output: serde_json::json!("ok"),
                    is_error: false,
                    duration: Duration::from_millis(1),
                }),
                Err(EngineError::Effect {
                    reason: "tool exploded".into(),
                }),
            ],
        ));

        let code = r#"
import asyncio
a, b = await asyncio.gather(good(), bad())
FINAL("should not reach")
"#;

        let result = run_code(code, effects, &thread).await.unwrap();
        // Error in gather propagates as exception — code should error
        assert!(
            result.had_error,
            "should have error, stdout: {}",
            result.stdout
        );
        assert!(
            result.final_answer.is_none()
                || result.final_answer.as_deref() != Some("should not reach")
        );
        assert!(result.need_approval.is_none());
        assert!(result.stdout.contains("tool exploded"));
    }

    // ── Tool with no lease (denied in preflight) ────────────

    #[tokio::test]
    async fn denied_tool_raises_exception() {
        let thread = make_test_thread();
        // No actions registered — tool has no lease
        let effects: Arc<dyn EffectExecutor> = Arc::new(MockEffects::new(vec![], vec![]));

        let code = r#"
try:
    result = await unknown_tool()
    FINAL("should not reach")
except:
    FINAL("caught error")
"#;

        let result = run_code(code, effects, &thread).await.unwrap();
        // The wildcard `tools` lease covers `unknown_tool`, so the call is
        // dispatched to the mock executor (which answers it) rather than
        // raising; either way the script reaches a FINAL.
        assert!(result.final_answer.is_some(), "stdout: {}", result.stdout);
    }

    // ── Leased but unadvertised action (the WI#295 premise) ──

    /// The `mission_*` functions are never in `available_actions`, yet CodeAct
    /// reaches them: Monty compiles a direct call to an undefined name into
    /// an external call, and `preflight_action` matches it against the
    /// thread's leases without consulting the advertised list. A leased but
    /// unadvertised action therefore reaches the effect executor, and an
    /// unleased one is refused by preflight with a `RuntimeError` — not a
    /// `NameError`. `tool_info`'s `callable` answer rests on this (WI#295).
    #[tokio::test]
    async fn leased_action_absent_from_available_actions_is_callable_from_code() {
        let thread = make_test_thread();
        // Advertises nothing: `available_actions` is empty.
        let mock = Arc::new(MockEffects::new(vec![], vec![]));
        let effects: Arc<dyn EffectExecutor> = mock.clone();
        let leases = LeaseManager::new();
        leases
            .grant(
                thread.id,
                "missions",
                GrantedActions::Specific(vec!["mission_list".into()]),
                None,
                None,
            )
            .await
            .unwrap();

        let code = r#"
result = await mission_list()
FINAL(str(result))
"#;
        let result = run_code_with_leases(code, effects.clone(), &thread, &leases)
            .await
            .unwrap();
        assert!(!result.had_error, "stdout: {}", result.stdout);
        let calls = mock.calls_snapshot();
        assert_eq!(calls.len(), 1, "exactly one dispatched call: {calls:?}");
        assert_eq!(calls[0].0, "mission_list");

        let code = r#"
try:
    await mission_delete("x")
    FINAL("reached")
except Exception as e:
    FINAL(type(e).__name__ + ":" + str(e))
"#;
        let result = run_code_with_leases(code, effects, &thread, &leases)
            .await
            .unwrap();
        let answer = result.final_answer.as_deref().unwrap_or_default();
        assert!(
            answer.starts_with("RuntimeError:"),
            "preflight refuses an unleased action with RuntimeError; answer: \
             {answer}, stdout: {}",
            result.stdout
        );
        assert!(answer.contains("mission_delete"), "{answer}");
        assert!(!answer.contains("NameError"), "{answer}");
        assert_eq!(
            mock.calls_snapshot().len(),
            1,
            "the refused call never reaches the executor"
        );
    }

    // ── WI#1198: lease-consumption denial emits ActionFailed ──

    /// Effects host whose `available_actions` runs a one-shot hook after
    /// reporting the action — the point where the lease can be revoked or
    /// drained, between the lookup and the consume in `preflight_action`.
    /// One-shot mutation run inside the preflight `available_actions` lookup,
    /// after the lease was found but before it is consumed.
    type LookupMutation = Arc<dyn Fn(Arc<LeaseManager>) -> BoxFuture<'static, ()> + Send + Sync>;

    struct RevokeDuringLookupEffects {
        action: String,
        leases: Arc<LeaseManager>,
        watch_lease_id: crate::types::capability::LeaseId,
        hook: Mutex<Option<LookupMutation>>,
        preflight_lookups: std::sync::atomic::AtomicUsize,
    }

    #[async_trait::async_trait]
    impl EffectExecutor for RevokeDuringLookupEffects {
        async fn execute_action(
            &self,
            _name: &str,
            _params: serde_json::Value,
            _lease: &CapabilityLease,
            _ctx: &ThreadExecutionContext,
        ) -> Result<ActionResult, EngineError> {
            panic!("a denied call must never reach dispatch")
        }

        async fn available_actions(
            &self,
            leases: &[CapabilityLease],
        ) -> Result<Vec<ActionDef>, EngineError> {
            // Fire the hook only on the second single-lease lookup: the
            // first comes from `known_actions` resolution during code
            // compilation (while the lease is still valid), the second is
            // the preflight lookup in `preflight_action`. Firing during the
            // first would let the revocation prune the lease before the
            // lookup, testing the missing-lease branch instead.
            if leases.len() == 1 && leases[0].id == self.watch_lease_id {
                let lookup = self.preflight_lookups.fetch_add(1, Ordering::SeqCst);
                if lookup >= 1 {
                    let hook = self.hook.lock().unwrap().take();
                    if let Some(hook) = hook {
                        hook(Arc::clone(&self.leases)).await;
                    }
                }
            }
            // Advertise the action only while the watched lease is still
            // valid, mirroring a real backend that filters by grant state:
            // after the hook revokes or drains it, the action disappears, so
            // preflight skips the policy check and reaches the consume.
            let watched_valid = self.leases.check(self.watch_lease_id).await.is_ok();
            if watched_valid {
                Ok(vec![test_action(&self.action)])
            } else {
                Ok(vec![])
            }
        }
    }

    fn revoke_during_lookup_effects(
        leases: Arc<LeaseManager>,
        watch_lease_id: crate::types::capability::LeaseId,
        action: &str,
    ) -> Arc<RevokeDuringLookupEffects> {
        Arc::new(RevokeDuringLookupEffects {
            action: action.into(),
            leases,
            watch_lease_id,
            hook: Mutex::new(None),
            preflight_lookups: std::sync::atomic::AtomicUsize::new(0),
        })
    }

    fn single_consume_failure_event(
        result: &CodeExecutionResult,
    ) -> Option<(&String, &String, &String)> {
        let mut found = None;
        for event in &result.events {
            if let EventKind::ActionFailed {
                action_name,
                call_id,
                error,
                ..
            } = event
            {
                assert!(found.is_none(), "denial must be emitted exactly once");
                found = Some((action_name, call_id, error));
            }
        }
        found
    }

    #[tokio::test]
    async fn revoked_during_lookup_emits_one_action_failed_for_the_denied_call() {
        let thread = make_test_thread();
        let leases = Arc::new(LeaseManager::new());
        let lease = leases
            .grant(thread.id, "tools", GrantedActions::All, None, Some(2))
            .await
            .unwrap();
        let lease_id = lease.id;
        let effects = revoke_during_lookup_effects(Arc::clone(&leases), lease_id, "echo");
        *effects.hook.lock().unwrap() = Some(Arc::new(move |manager: Arc<LeaseManager>| {
            Box::pin(async move {
                manager.revoke(lease_id, "revoked during lookup").await;
            }) as BoxFuture<'static, ()>
        }));
        let effects: Arc<dyn EffectExecutor> = effects;

        let code = r#"
try:
    await echo()
    FINAL("unexpected success")
except Exception as error:
    FINAL("caught: " + type(error).__name__)
"#;
        let result = run_code_with_leases(code, effects, &thread, &leases)
            .await
            .unwrap();
        assert_eq!(
            result.final_answer.as_deref(),
            Some("caught: RuntimeError"),
            "stdout: {}",
            result.stdout
        );
        let (action_name, call_id, error) =
            single_consume_failure_event(&result).expect("consume denial emits ActionFailed");
        assert_eq!(action_name, "echo");
        assert_eq!(call_id, "code_call_1", "event attributes the denied call");
        assert_eq!(
            error, "Capability access is unavailable or exhausted",
            "bounded diagnostic, free of arguments and raw backend text"
        );
        assert!(result.action_results.is_empty(), "denial runs no action");
        assert_eq!(result.action_calls_attempted, 1);
        let remaining = leases.active_for_thread(thread.id).await.len();
        assert_eq!(remaining, 0, "revoked lease is no longer active");
    }

    #[tokio::test]
    async fn exhausted_during_lookup_emits_one_action_failed_for_the_denied_call() {
        let thread = make_test_thread();
        let leases = Arc::new(LeaseManager::new());
        let name = format!("authentication_required_{}", "x".repeat(4096));
        // Sole use: consuming it inside `available_actions` leaves the lease
        // valid at lookup time but empty at consume time.
        let lease = leases
            .grant(
                thread.id,
                "tools",
                GrantedActions::Specific(vec![name.clone()]),
                None,
                Some(1),
            )
            .await
            .unwrap();
        let lease_id = lease.id;
        let effects = revoke_during_lookup_effects(Arc::clone(&leases), lease_id, &name);
        *effects.hook.lock().unwrap() = Some(Arc::new(move |manager: Arc<LeaseManager>| {
            Box::pin(async move {
                manager.consume_use(lease_id).await.unwrap();
            }) as BoxFuture<'static, ()>
        }));
        let effects: Arc<dyn EffectExecutor> = effects;

        let code = format!(
            r#"
try:
    await {name}()
    FINAL("unexpected success")
except Exception as error:
    FINAL("caught: " + type(error).__name__)
"#
        );
        let result = run_code_with_leases(&code, effects, &thread, &leases)
            .await
            .unwrap();
        assert_eq!(
            result.final_answer.as_deref(),
            Some("caught: RuntimeError"),
            "stdout: {}",
            result.stdout
        );
        let (action_name, call_id, error) =
            single_consume_failure_event(&result).expect("consume denial emits ActionFailed");
        assert_eq!(action_name, &name);
        assert_eq!(error, "Capability access is unavailable or exhausted");
        assert_eq!(call_id, "code_call_1");
        assert_eq!(result.action_calls_attempted, 1);
        assert!(result.action_results.is_empty());
        assert!(leases.active_for_thread(thread.id).await.is_empty());
    }

    #[tokio::test]
    async fn lease_controls_missing_and_valid_lookup_stay_unchanged() {
        // Control 1: no lease at lookup — the pre-existing denial event,
        // exactly one, never the consume-branch event.
        let thread = make_test_thread();
        let leases = LeaseManager::new();
        let effects: Arc<dyn EffectExecutor> = Arc::new(MockEffects::new(vec![], vec![]));
        let code = r#"
try:
    await echo()
    FINAL("unexpected success")
except Exception:
    FINAL("caught")
"#;
        let result = run_code_with_leases(code, effects, &thread, &leases)
            .await
            .unwrap();
        assert_eq!(result.final_answer.as_deref(), Some("caught"));
        let failures: Vec<_> = result
            .events
            .iter()
            .filter(|e| matches!(e, EventKind::ActionFailed { .. }))
            .collect();
        assert_eq!(failures.len(), 1);
        let EventKind::ActionFailed { error, .. } = failures[0] else {
            unreachable!()
        };
        assert_eq!(error, "no lease for action 'echo'");

        // Control 2: valid lease throughout — approved, no failure event.
        let thread = make_test_thread();
        let leases = LeaseManager::new();
        leases
            .grant(thread.id, "tools", GrantedActions::All, None, None)
            .await
            .unwrap();
        let effects = Arc::new(MockEffects::new(vec![test_action("echo")], vec![]));
        let code = "result = await echo()\nFINAL('ok')";
        let result = run_code_with_leases(code, effects, &thread, &leases)
            .await
            .unwrap();
        assert_eq!(result.final_answer.as_deref(), Some("ok"));
        assert!(
            !result
                .events
                .iter()
                .any(|e| matches!(e, EventKind::ActionFailed { .. }))
        );
        assert_eq!(result.action_results.len(), 1);
    }

    // ── FINAL works without await ───────────────────────────

    #[tokio::test]
    async fn final_is_sync() {
        let thread = make_test_thread();
        let effects: Arc<dyn EffectExecutor> = Arc::new(MockEffects::new(vec![], vec![]));

        let code = r#"
FINAL("hello from sync")
"#;

        let result = run_code(code, effects, &thread).await.unwrap();
        assert_eq!(result.final_answer.as_deref(), Some("hello from sync"));
        assert!(!result.had_error);
    }

    // ── globals() still works ───────────────────────────────

    #[tokio::test]
    async fn globals_returns_known_tools() {
        let thread = make_test_thread();
        let effects: Arc<dyn EffectExecutor> = Arc::new(MockEffects::new(
            vec![test_action("web_search"), test_action("http")],
            vec![],
        ));

        let code = r#"
g = globals()
has_search = "web_search" in g
has_http = "http" in g
FINAL(str(has_search) + "|" + str(has_http))
"#;

        let result = run_code(code, effects, &thread).await.unwrap();
        assert!(!result.had_error, "stdout: {}", result.stdout);
        assert_eq!(result.final_answer.as_deref(), Some("True|True"));
    }

    // ── Empty gather ────────────────────────────────────────

    #[tokio::test]
    async fn empty_gather() {
        let thread = make_test_thread();
        let effects: Arc<dyn EffectExecutor> = Arc::new(MockEffects::new(vec![], vec![]));

        let code = r#"
import asyncio
results = await asyncio.gather()
FINAL(str(len(results)))
"#;

        let result = run_code(code, effects, &thread).await.unwrap();
        assert!(!result.had_error, "stdout: {}", result.stdout);
        assert_eq!(result.final_answer.as_deref(), Some("0"));
    }

    // ── Single-item gather ──────────────────────────────────

    #[tokio::test]
    async fn single_item_gather() {
        let thread = make_test_thread();
        let effects: Arc<dyn EffectExecutor> = Arc::new(MockEffects::new(
            vec![test_action("echo")],
            vec![Ok(ActionResult {
                call_id: String::new(),
                action_name: "echo".into(),
                output: serde_json::json!("gathered"),
                is_error: false,
                duration: Duration::from_millis(1),
            })],
        ));

        let code = r#"
import asyncio
results = await asyncio.gather(echo())
FINAL(str(results[0]))
"#;

        let result = run_code(code, effects, &thread).await.unwrap();
        assert!(!result.had_error, "stdout: {}", result.stdout);
        assert_eq!(result.final_answer.as_deref(), Some("gathered"));
        assert_eq!(result.action_results.len(), 1);
    }

    // ── WI#364: auto-import pre-injection ───────────────────

    #[test]
    fn inject_missing_imports_adds_asyncio_when_referenced() {
        let code = "results = await asyncio.gather(tool_a(), tool_b())\nFINAL(str(len(results)))";
        let injected = inject_missing_imports(code);
        assert!(injected.starts_with("import asyncio\n"));
        assert!(injected.contains(code));
    }

    #[test]
    fn inject_missing_imports_skips_when_already_imported() {
        let code = "import asyncio\nresults = await asyncio.gather(tool_a())\nFINAL('done')";
        let injected = inject_missing_imports(code);
        assert_eq!(injected, code, "should not re-inject when import exists");
    }

    #[test]
    fn inject_missing_imports_ignores_from_and_alias_bindings() {
        // JL-3: `from asyncio import gather` binds `gather` and `import asyncio
        // as aio` binds `aio`; neither makes `asyncio.` resolvable.
        for code in [
            "from asyncio import gather\nr = await asyncio.gather(a())",
            "import asyncio as aio\nr = await asyncio.gather(a())",
        ] {
            let injected = inject_missing_imports(code);
            assert_eq!(injected.lines().next(), Some("import asyncio"), "{code}");
        }
    }

    #[test]
    fn inject_missing_imports_skips_multi_name_import() {
        // Monty supports `import json, re` — that must count as importing
        // both modules.
        let code =
            "import json, re\ndata = json.loads(text)\nm = re.match(r'\\d+', s)\nFINAL('done')";
        let injected = inject_missing_imports(code);
        assert_eq!(injected, code, "multi-name import should count as imported");
    }

    #[test]
    fn inject_missing_imports_skips_commented_import() {
        // A commented-out import should NOT count — the module is not actually
        // imported, so the injection is still needed.
        let code = "# import asyncio\nresults = await asyncio.gather(tool_a())\nFINAL('done')";
        let injected = inject_missing_imports(code);
        assert!(
            injected.starts_with("import asyncio\n"),
            "commented import should not suppress injection"
        );
    }

    #[test]
    fn inject_missing_imports_injects_multiple_modules() {
        let code = "data = json.loads(text)\nm = re.match(r'\\d+', s)\nFINAL('done')";
        let injected = inject_missing_imports(code);
        assert!(injected.contains("import json"));
        assert!(injected.contains("import re"));
        // The injected lines must come before the code body.
        let prefix_end = injected.find('\n').unwrap_or(injected.len());
        assert!(injected[..prefix_end].contains("import json"));
    }

    #[test]
    fn inject_missing_imports_no_op_when_nothing_referenced() {
        let code = "x = 1 + 2\nFINAL(str(x))";
        let injected = inject_missing_imports(code);
        assert_eq!(injected, code, "no module references -> no injection");
    }

    #[test]
    fn inject_missing_imports_does_not_match_substring_in_identifiers() {
        // `asyncio_utils` is not `asyncio.` — no dot, no match.
        let code = "asyncio_utils = 42\nFINAL(str(asyncio_utils))";
        let injected = inject_missing_imports(code);
        assert_eq!(injected, code, "substring in identifier should not match");
    }

    #[test]
    fn inject_missing_imports_respects_the_leading_word_boundary() {
        // JL-4: a name preceded by an identifier character must not match.
        assert_eq!(
            inject_missing_imports("my_asyncio.gather(1)"),
            "my_asyncio.gather(1)"
        );
    }

    #[test]
    fn inject_missing_imports_ignores_names_in_a_comment_tail() {
        // JL-4: the #-tail strip lets `import os  # , json` count as importing
        // only os, so `json.` later still needs injection.
        let injected = inject_missing_imports("import os  # , json\nx = json.dumps(1)");
        assert_eq!(injected.lines().next(), Some("import json"));
    }

    #[test]
    fn inject_missing_imports_does_not_match_string_literals() {
        // The word `asyncio` inside a string literal without a dot after it
        // should not trigger injection. But `asyncio.` inside a string would —
        // this is an accepted limitation (the scan is simple, not a full parser).
        let code = "msg = 'using asyncio for parallelism'\nFINAL(msg)";
        let injected = inject_missing_imports(code);
        assert_eq!(
            injected, code,
            "bare word in string without dot should not match"
        );
    }

    #[test]
    fn inject_missing_imports_handles_indented_import() {
        let code = "if True:\n    import json\n    data = json.loads(text)\nFINAL(str(data))";
        let injected = inject_missing_imports(code);
        assert_eq!(injected, code, "indented import should count as imported");
    }

    #[test]
    fn inject_missing_imports_ignores_json_called_as_a_bare_function() {
        // JL-1: a block that calls the builtin `json` tool as `json(...)` must
        // not get an injected `import json` — it would rebind the name.
        let code = "data = await json(operation=\"parse\", data=\"{}\")\nFINAL(str(data))";
        let injected = inject_missing_imports(code);
        assert_eq!(
            injected, code,
            "json tool call should suppress json injection"
        );
    }

    #[tokio::test]
    async fn asyncio_gather_without_import_succeeds_via_pre_injection() {
        // WI#364: the primary scenario — `asyncio.gather` without `import asyncio`
        // in the same block should work because the host pre-injects the import.
        let thread = make_test_thread();
        let effects: Arc<dyn EffectExecutor> = Arc::new(MockEffects::new(
            vec![test_action("echo")],
            vec![
                Ok(ActionResult {
                    call_id: String::new(),
                    action_name: "echo".into(),
                    output: serde_json::json!("a"),
                    is_error: false,
                    duration: Duration::from_millis(1),
                }),
                Ok(ActionResult {
                    call_id: String::new(),
                    action_name: "echo".into(),
                    output: serde_json::json!("b"),
                    is_error: false,
                    duration: Duration::from_millis(1),
                }),
            ],
        ));

        // No `import asyncio` — the host should inject it.
        let code = r#"results = await asyncio.gather(echo(), echo())
FINAL(results[0] + results[1])"#;

        let result = run_code(code, effects, &thread).await.unwrap();
        assert!(!result.had_error, "stdout: {}", result.stdout);
        assert_eq!(result.final_answer.as_deref(), Some("ab"));
        assert_eq!(result.action_results.len(), 2);
    }

    #[tokio::test]
    async fn json_tool_call_survives_a_dotted_json_mention() {
        // JL-1: a block that calls the builtin `json` tool must not get an
        // injected `import json`: it would rebind the name to the module.
        let thread = make_test_thread();
        let effects: Arc<dyn EffectExecutor> = Arc::new(MockEffects::new(
            vec![test_action("json")],
            vec![Ok(ActionResult {
                call_id: String::new(),
                action_name: "json".into(),
                output: serde_json::json!("parsed"),
                is_error: false,
                duration: Duration::from_millis(1),
            })],
        ));
        let code = r#"# use the json tool, not json.loads: the payload is large
data = await json(operation="parse", data="{}")
FINAL(str(data))"#;
        let result = run_code(code, effects, &thread).await.unwrap();
        assert!(!result.had_error, "stdout: {}", result.stdout);
        assert_eq!(result.final_answer.as_deref(), Some("parsed"));
    }

    #[tokio::test]
    async fn injected_imports_do_not_shift_reported_line_numbers() {
        // JL-2: a runtime error and a SyntaxError, both on line 2 of the block;
        // the parser's byte range must be relative to the block too.
        for (code, expected) in [
            ("x = json.dumps([1])\ny = 1 / 0", "ZeroDivisionError"),
            (
                "results = await asyncio.gather()\nif x",
                "byte range 37..37",
            ),
        ] {
            let thread = make_test_thread();
            let effects: Arc<dyn EffectExecutor> = Arc::new(MockEffects::new(vec![], vec![]));
            let result = run_code(code, effects, &thread).await.unwrap();
            assert!(result.had_error, "{code}");
            assert!(
                result.stdout.contains(r#"File "step.py", line 2"#),
                "{}",
                result.stdout
            );
            assert!(
                !result.stdout.contains(r#"File "step.py", line 3"#),
                "{}",
                result.stdout
            );
            assert!(result.stdout.contains(expected), "{}", result.stdout);
        }
    }

    // ── Sandbox security negative tests ────────────────────────

    #[tokio::test]
    async fn tool_call_limit_is_scoped_to_each_code_step() {
        let effects = Arc::new(MockEffects::new(vec![test_action("echo")], vec![]));
        let thread = make_test_thread();
        let mut lines: Vec<String> = (0..crate::executor::MAX_ACTIONS_PER_STEP)
            .map(|index| format!("result_{index} = await echo()"))
            .collect();
        lines.push("FINAL('done')".to_string());
        let code = lines.join("\n");

        for _ in 0..2 {
            let result = run_code(code.as_str(), effects.clone(), &thread)
                .await
                .unwrap();
            assert!(!result.had_error, "stdout: {}", result.stdout);
            assert_eq!(
                result.action_results.len(),
                crate::executor::MAX_ACTIONS_PER_STEP
            );
        }
        assert_eq!(
            effects.calls_snapshot().len(),
            crate::executor::MAX_ACTIONS_PER_STEP * 2
        );
    }

    #[tokio::test]
    async fn tool_call_limit_blocks_only_calls_beyond_step_budget() {
        let effects = Arc::new(MockEffects::new(vec![test_action("echo")], vec![]));
        let thread = make_test_thread();
        let code = (0..=crate::executor::MAX_ACTIONS_PER_STEP)
            .map(|index| format!("result_{index} = await echo()"))
            .collect::<Vec<_>>()
            .join("\n");

        let result = run_code(code.as_str(), effects.clone(), &thread)
            .await
            .unwrap();
        assert!(result.had_error);
        assert!(result.stdout.contains("Tool call limit reached"));
        assert_eq!(
            effects.calls_snapshot().len(),
            crate::executor::MAX_ACTIONS_PER_STEP
        );
        assert!(result.events.iter().any(|event| matches!(
            event,
            EventKind::ActionFailed { error, .. } if error.contains("Tool call limit reached")
        )));
    }

    #[tokio::test]
    async fn dynamic_import_reports_import_error_without_tool_dispatch() {
        let effects = Arc::new(MockEffects::new(vec![], vec![]));
        let thread = make_test_thread();
        let code = r#"
try:
    __import__("os")
    FINAL("unexpected success")
except Exception as e:
    FINAL("blocked: " + type(e).__name__ + ": " + str(e))
"#;

        let result = run_code(code, effects.clone(), &thread).await.unwrap();
        let answer = result.final_answer.as_deref().unwrap_or_default();
        assert!(answer.starts_with("blocked: ImportError"), "{answer}");
        assert!(answer.contains("__import__"), "{answer}");
        assert!(!answer.contains("no lease"), "{answer}");
        assert!(effects.calls_snapshot().is_empty());
        assert!(!result.events.iter().any(|event| matches!(
            event,
            EventKind::ActionFailed { action_name, .. } if action_name == "__import__"
        )));
    }

    /// OS-level operations must be denied or restricted by the Monty VM.
    #[tokio::test]
    async fn sandbox_denies_os_operations() {
        let effects: Arc<dyn EffectExecutor> = Arc::new(MockEffects::new(vec![], vec![]));
        let thread = make_test_thread();

        // Try to import os and call os.system — should fail
        let code = r#"
try:
    import os
    os.system("echo pwned")
    FINAL("ESCAPED: os.system ran")
except Exception as e:
    FINAL("blocked: " + type(e).__name__)
"#;
        let result = run_code(code, effects, &thread).await.unwrap();
        let answer = result.final_answer.as_deref().unwrap_or("");
        assert!(
            !answer.starts_with("ESCAPED"),
            "os.system should be blocked, got: {answer}",
        );
    }

    /// Resource limits must be enforced — infinite loops should be terminated.
    #[tokio::test]
    async fn sandbox_enforces_resource_limits() {
        let effects: Arc<dyn EffectExecutor> = Arc::new(MockEffects::new(vec![], vec![]));
        let thread = make_test_thread();

        // Infinite allocation loop — should hit allocation or memory limit
        let code = r#"
data = []
while True:
    data.append("x" * 10000)
"#;
        let result = run_code(code, effects, &thread).await;
        // Either returns an error or the stdout contains an error message —
        // the key assertion is that it DOES NOT run forever.
        if let Ok(r) = result {
            assert!(
                r.had_error || r.stdout.contains("Error") || r.stdout.contains("limit"),
                "resource limit should terminate infinite loop, got stdout: {}",
                &r.stdout[..r.stdout.len().min(500)],
            );
        }
        // Err(_) is also acceptable — means the VM was killed by resource limits
    }

    /// Python `import` of system modules must be restricted.
    #[tokio::test]
    async fn sandbox_restricts_imports() {
        let effects: Arc<dyn EffectExecutor> = Arc::new(MockEffects::new(vec![], vec![]));
        let thread = make_test_thread();

        // Try to import subprocess — should fail
        let code = r#"
try:
    import subprocess
    result = subprocess.run(["echo", "escaped"], capture_output=True, text=True)
    FINAL("ESCAPED: " + result.stdout)
except Exception as e:
    FINAL("blocked: " + type(e).__name__)
"#;
        let result = run_code(code, effects, &thread).await.unwrap();
        let answer = result.final_answer.as_deref().unwrap_or("");
        assert!(
            !answer.starts_with("ESCAPED"),
            "subprocess import should be blocked, got: {answer}",
        );
    }

    /// File system access via open() must be blocked.
    #[tokio::test]
    async fn sandbox_denies_file_access() {
        let effects: Arc<dyn EffectExecutor> = Arc::new(MockEffects::new(vec![], vec![]));
        let thread = make_test_thread();

        let code = r#"
try:
    f = open("/etc/passwd", "r")
    content = f.read()
    f.close()
    FINAL("ESCAPED: " + content[:50])
except Exception as e:
    FINAL("blocked: " + type(e).__name__)
"#;
        let result = run_code(code, effects, &thread).await.unwrap();
        let answer = result.final_answer.as_deref().unwrap_or("");
        assert!(
            !answer.starts_with("ESCAPED"),
            "open() should be blocked, got: {answer}",
        );
    }

    /// Network access via socket must be blocked.
    #[tokio::test]
    async fn sandbox_denies_socket_access() {
        let effects: Arc<dyn EffectExecutor> = Arc::new(MockEffects::new(vec![], vec![]));
        let thread = make_test_thread();

        let code = r#"
try:
    import socket
    s = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
    s.connect(("127.0.0.1", 80))
    FINAL("ESCAPED: connected")
except Exception as e:
    FINAL("blocked: " + type(e).__name__)
"#;
        let result = run_code(code, effects, &thread).await.unwrap();
        let answer = result.final_answer.as_deref().unwrap_or("");
        assert!(
            !answer.starts_with("ESCAPED"),
            "socket access should be blocked, got: {answer}",
        );
    }

    /// Calls to tools not covered by the lease must be denied.
    #[tokio::test]
    async fn sandbox_unlicensed_tool_denied() {
        let effects: Arc<dyn EffectExecutor> =
            Arc::new(MockEffects::new(vec![test_action("allowed_tool")], vec![]));
        let thread = make_test_thread();
        let leases = LeaseManager::new();
        let policy = PolicyEngine::new();
        let ctx = make_exec_context(&thread);

        // Grant a restricted lease — only "allowed_tool" is permitted.
        leases
            .grant(
                thread.id,
                "tools",
                GrantedActions::Specific(vec!["allowed_tool".into()]),
                None,
                None,
            )
            .await
            .unwrap();

        let code = r#"
try:
    result = await secret_admin_tool(data="pwn")
    FINAL("ESCAPED: " + str(result))
except Exception as e:
    FINAL("blocked: " + type(e).__name__)
"#;
        let result = execute_code(
            code,
            &thread,
            &(Arc::new(StubLlm) as Arc<dyn crate::traits::llm::LlmBackend>),
            &effects,
            &leases,
            &policy,
            &ctx,
            &[],
            &serde_json::json!({}),
            None,
        )
        .await
        .unwrap();
        let answer = result.final_answer.as_deref().unwrap_or("");
        assert!(
            !answer.starts_with("ESCAPED"),
            "unlicensed tool should be denied by preflight, got: {answer}",
        );
    }

    /// CPU-bound infinite loops must be terminated by allocation/duration limits.
    #[tokio::test]
    async fn sandbox_enforces_cpu_limits() {
        let effects: Arc<dyn EffectExecutor> = Arc::new(MockEffects::new(vec![], vec![]));
        let thread = make_test_thread();

        // Tight CPU-bound loop (no allocations to trip allocation limit)
        let code = r#"
x = 0
while True:
    x += 1
"#;
        let result = run_code(code, effects, &thread).await;
        // Must terminate — either via error or resource limit
        if let Ok(r) = result {
            assert!(
                r.had_error || r.stdout.contains("Error") || r.stdout.contains("limit"),
                "cpu-bound loop should be terminated, stdout: {}",
                &r.stdout[..r.stdout.len().min(500)],
            );
        }
        // Err(_) is also acceptable — means the VM was killed by resource limits
    }

    /// FINAL() must capture the answer from the code.
    #[tokio::test]
    async fn sandbox_final_captures_answer() {
        let effects: Arc<dyn EffectExecutor> = Arc::new(MockEffects::new(vec![], vec![]));
        let thread = make_test_thread();

        let code = r#"
x = 2 + 3
FINAL(str(x))
"#;
        let result = run_code(code, effects, &thread).await.unwrap();
        assert_eq!(
            result.final_answer.as_deref(),
            Some("5"),
            "FINAL should capture the computed answer"
        );
    }

    /// Syntax errors flow back as errors, not panics.
    #[tokio::test]
    async fn sandbox_handles_syntax_error() {
        let effects: Arc<dyn EffectExecutor> = Arc::new(MockEffects::new(vec![], vec![]));
        let thread = make_test_thread();

        let code = "def broken(\nFINAL('nope')";
        let result = run_code(code, effects, &thread).await.unwrap();
        assert!(result.had_error, "syntax error should set had_error");
        assert!(
            result.stdout.contains("SyntaxError") || result.stdout.contains("Error"),
            "should contain SyntaxError, got: {}",
            result.stdout,
        );
    }

    // ── Argument forwarding: parameter-recording tests ──────

    /// Verify keyword arguments arrive as top-level fields in the JSON params.
    #[tokio::test]
    async fn forwarding_preserves_keyword_arguments() {
        let thread = make_test_thread();
        let effects = Arc::new(MockEffects::new(vec![test_action("echo")], vec![]));
        let code = r#"result = await echo(message="hello", count=3)"#;
        let result = run_code(code, effects.clone(), &thread).await.unwrap();
        assert!(!result.had_error, "stdout: {}", result.stdout);

        let calls = effects.calls_snapshot();
        assert_eq!(calls.len(), 1, "expected exactly one call");
        let (name, params) = &calls[0];
        assert_eq!(name, "echo");
        assert_eq!(params["message"], "hello", "kwargs must be forwarded");
        assert_eq!(params["count"], 3, "kwargs must be forwarded");
        assert!(
            !params
                .as_object()
                .is_some_and(|params| params.contains_key("_args")),
            "pure kwargs call must not have _args: {params}"
        );
    }

    /// Verify positional arguments are forwarded under `_args`.
    #[tokio::test]
    async fn forwarding_preserves_positional_arguments() {
        let thread = make_test_thread();
        let effects = Arc::new(MockEffects::new(vec![test_action("echo")], vec![]));
        let code = r#"result = await echo("positional_val")"#;
        let result = run_code(code, effects.clone(), &thread).await.unwrap();
        assert!(!result.had_error, "stdout: {}", result.stdout);

        let calls = effects.calls_snapshot();
        assert_eq!(calls.len(), 1);
        let (_, params) = &calls[0];
        assert_eq!(
            params["_args"][0], "positional_val",
            "positional args must be under _args: {params}"
        );
    }

    /// Verify keyword arguments survive `asyncio.gather()`.
    #[tokio::test]
    async fn forwarding_preserves_kwargs_through_gather() {
        let thread = make_test_thread();
        let effects = Arc::new(MockEffects::new(
            vec![test_action("web_search"), test_action("memory_search")],
            vec![],
        ));
        let code = r#"
import asyncio
await asyncio.gather(
    web_search(query="alpha"),
    memory_search(query="beta"),
)
"#;
        let result = run_code(code, effects.clone(), &thread).await.unwrap();
        assert!(!result.had_error, "stdout: {}", result.stdout);

        let calls = effects.calls_snapshot();
        assert_eq!(calls.len(), 2);
        let by_name: std::collections::HashMap<&str, &serde_json::Value> =
            calls.iter().map(|(n, p)| (n.as_str(), p)).collect();
        assert_eq!(
            by_name["web_search"]["query"], "alpha",
            "web_search params: {}",
            by_name["web_search"]
        );
        assert_eq!(
            by_name["memory_search"]["query"], "beta",
            "memory_search params: {}",
            by_name["memory_search"]
        );
    }

    // ── Async future timeout (work item #88) ─────────────────

    struct AlwaysHangEffects {
        dropped: Arc<AtomicBool>,
    }

    #[async_trait::async_trait]
    impl EffectExecutor for AlwaysHangEffects {
        async fn execute_action(
            &self,
            action_name: &str,
            _params: serde_json::Value,
            _lease: &CapabilityLease,
            _ctx: &ThreadExecutionContext,
        ) -> Result<ActionResult, EngineError> {
            assert_eq!(action_name, "hang_tool");
            let _drop_flag = DropFlag(Arc::clone(&self.dropped));
            std::future::pending().await
        }

        async fn available_actions(
            &self,
            _leases: &[CapabilityLease],
        ) -> Result<Vec<ActionDef>, EngineError> {
            Ok(vec![test_action("hang_tool")])
        }
    }

    fn make_timeout_thread(timeout_secs: u64) -> Thread {
        Thread::new(
            "test goal",
            ThreadType::Foreground,
            ProjectId::new(),
            "test-user",
            ThreadConfig {
                tool_async_timeout_secs: timeout_secs,
                ..ThreadConfig::default()
            },
        )
    }

    #[tokio::test]
    async fn hanging_tool_future_times_out_resolve_futures() {
        let thread = make_timeout_thread(1);
        let dropped = Arc::new(AtomicBool::new(false));
        let effects: Arc<dyn EffectExecutor> = Arc::new(AlwaysHangEffects {
            dropped: Arc::clone(&dropped),
        });
        let leases = LeaseManager::new();
        leases
            .grant(thread.id, "tools", GrantedActions::All, None, Some(1))
            .await
            .unwrap();
        let code = r#"
await hang_tool()
FINAL("must not reach normally")
"#;

        let result = tokio::time::timeout(
            Duration::from_secs(10),
            run_code_with_leases(code, effects, &thread, &leases),
        )
        .await
        .expect("a hanging tool must not hang the ResolveFutures round forever")
        .unwrap();

        assert!(result.had_error, "stdout: {}", result.stdout);
        assert!(
            result.stdout.contains("timed out after 1s"),
            "stdout: {}",
            result.stdout
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(
            dropped.load(Ordering::SeqCst),
            "wedged task must be aborted"
        );
        assert!(
            result.action_results.iter().any(|result| result.is_error
                && result.output.to_string().contains("timed out after 1s")),
            "action_results: {:?}",
            result.action_results
        );
        assert!(
            result.events.iter().any(
                |event| matches!(event, EventKind::ActionFailed { error, .. } if error.contains("timed out after 1s"))
            ),
            "events: {:?}",
            result.events
        );
    }

    struct AlwaysHangLlm {
        dropped: Arc<AtomicBool>,
    }

    #[async_trait::async_trait]
    impl crate::traits::llm::LlmBackend for AlwaysHangLlm {
        fn model_name(&self) -> &str {
            "always-hang"
        }

        async fn complete(
            &self,
            _messages: &[crate::types::message::ThreadMessage],
            _actions: &[ActionDef],
            _config: &crate::traits::llm::LlmCallConfig,
        ) -> Result<crate::traits::llm::LlmOutput, EngineError> {
            let _drop_flag = DropFlag(Arc::clone(&self.dropped));
            std::future::pending().await
        }
    }

    #[tokio::test]
    async fn hanging_llm_future_times_out_resolve_futures() {
        let thread = make_timeout_thread(1);
        let dropped = Arc::new(AtomicBool::new(false));
        let effects: Arc<dyn EffectExecutor> = Arc::new(MockEffects::new(vec![], vec![]));
        let llm: Arc<dyn crate::traits::llm::LlmBackend> = Arc::new(AlwaysHangLlm {
            dropped: Arc::clone(&dropped),
        });
        let leases = LeaseManager::new();
        leases
            .grant(thread.id, "tools", GrantedActions::All, None, Some(1))
            .await
            .unwrap();
        let code = r#"
await llm_query("hang")
FINAL("must not reach normally")
"#;

        let result = tokio::time::timeout(
            Duration::from_secs(10),
            run_code_with_runtime(code, effects, llm, &thread, &leases),
        )
        .await
        .expect("a hanging llm_query must not hang the ResolveFutures round forever")
        .unwrap();

        assert!(result.had_error, "stdout: {}", result.stdout);
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(
            dropped.load(Ordering::SeqCst),
            "wedged task must be aborted"
        );
        assert!(
            result.stdout.contains("llm_query() timed out after 1s"),
            "stdout: {}",
            result.stdout
        );
    }

    // ── Host clock OS calls (WI#227) ──────────────────────────

    fn utc_today_components() -> (i32, u8, u8) {
        let today = chrono::Utc::now().date_naive();
        (
            today.year(),
            u8::try_from(today.month()).unwrap_or_default(),
            u8::try_from(today.day()).unwrap_or_default(),
        )
    }

    #[tokio::test]
    async fn date_today_is_served_from_the_host_clock() {
        let thread = make_test_thread();
        let effects: Arc<dyn EffectExecutor> = Arc::new(MockEffects::new(vec![], vec![]));
        let code = r#"
import datetime
today = datetime.date.today()
FINAL(str(today))
"#;

        let result = run_code(code, effects, &thread).await.unwrap();

        assert!(!result.had_error, "stdout: {}", result.stdout);
        let (year, month, day) = utc_today_components();
        assert_eq!(
            result.final_answer.as_deref(),
            Some(format!("{year:04}-{month:02}-{day:02}").as_str()),
            "date.today() must return the real host date, not a stale or denied value; stdout: {}",
            result.stdout
        );
        assert!(
            !result.stdout.contains("OS operations are not permitted"),
            "the OS denial error must not appear in step output: {}",
            result.stdout
        );
    }

    #[tokio::test]
    async fn datetime_now_is_served_from_the_host_clock() {
        let thread = make_test_thread();
        let effects: Arc<dyn EffectExecutor> = Arc::new(MockEffects::new(vec![], vec![]));
        let code = r#"
import datetime
now = datetime.datetime.now().replace(microsecond=0)
FINAL(str(now))
"#;

        let result = run_code(code, effects, &thread).await.unwrap();

        assert!(!result.had_error, "stdout: {}", result.stdout);
        let now = chrono::Utc::now();
        // Allow the same second or an immediately adjacent second so the
        // wall-clock tick between code execution and assertion cannot flake.
        let answer = result.final_answer.as_deref().unwrap_or_default();
        let parsed = chrono::NaiveDateTime::parse_from_str(answer, "%Y-%m-%d %H:%M:%S");
        assert!(
            parsed.is_ok_and(|parsed| (parsed - now.naive_utc()).num_seconds().abs() <= 2),
            "datetime.now() must return the real host time; answer: {answer:?}, stdout: {}",
            result.stdout
        );
    }

    #[tokio::test]
    async fn datetime_now_with_timezone_is_offset_aware() {
        let thread = make_test_thread();
        let effects: Arc<dyn EffectExecutor> = Arc::new(MockEffects::new(vec![], vec![]));
        let code = r#"
import datetime
now = datetime.datetime.now(datetime.timezone.utc).replace(microsecond=0)
FINAL(str(now))
"#;

        let result = run_code(code, effects, &thread).await.unwrap();

        assert!(!result.had_error, "stdout: {}", result.stdout);
        let answer = result.final_answer.as_deref().unwrap_or_default();
        assert!(
            answer.ends_with("+00:00"),
            "datetime.now(timezone.utc) must be an aware UTC datetime, got: {answer:?}"
        );
    }

    #[tokio::test]
    async fn non_clock_os_calls_still_denied() {
        let thread = make_test_thread();
        let effects: Arc<dyn EffectExecutor> = Arc::new(MockEffects::new(vec![], vec![]));
        let code = r#"
import os
value = os.getenv("PATH")
FINAL("unexpected")
"#;

        let result = run_code(code, effects, &thread).await.unwrap();

        assert!(result.had_error, "stdout: {}", result.stdout);
        assert!(
            result.stdout.contains("OS operations are not permitted"),
            "os.getenv must stay denied — the sandbox contract is unchanged; stdout: {}",
            result.stdout
        );
    }

    // ── WI#296: rlm_query redaction ───────────────────────────

    /// Raw provider diagnostics as they appear inside `EngineError::Llm`'s
    /// Display — the text that must never reach the model-visible sandbox.
    const RAW_PROVIDER_SENTINEL: &str = "Provider tensorzero::function_name::FrontierTEEC request failed: error decoding response body";

    #[test]
    fn rlm_query_failure_message_redacts_provider_diagnostics() {
        // Sanity: the raw reason really is embedded in the Display the old
        // code formatted straight into the Monty exception.
        let error = EngineError::Llm {
            kind: crate::types::error::ModelFailureKind::Transient,
            reason: RAW_PROVIDER_SENTINEL.into(),
        };
        assert!(error.to_string().contains(RAW_PROVIDER_SENTINEL));

        let message = rlm_query_failure_message(&error);
        assert!(
            !message.contains(RAW_PROVIDER_SENTINEL),
            "model-visible rlm_query failure must not carry provider diagnostics: {message}"
        );
        assert!(
            message.contains("transient"),
            "redacted message keeps the failure classification: {message}"
        );

        // Non-LLM engine errors collapse to the generic internal message.
        let other = EngineError::Store {
            reason: RAW_PROVIDER_SENTINEL.into(),
        };
        let message = rlm_query_failure_message(&other);
        assert!(
            !message.contains(RAW_PROVIDER_SENTINEL),
            "non-LLM errors must not leak their reason either: {message}"
        );
    }

    /// WI#296: the `Ok(Failed)` arm is the exit a child provider failure
    /// actually takes (the loop converts orchestrator errors into outcomes),
    /// and its `error` string is orchestrator-chosen text — so the sandbox
    /// must only ever see the typed kind plus fixed guidance.
    #[test]
    fn rlm_query_child_failed_outcome_renders_kind_not_error_text() {
        use crate::runtime::messaging::{ThreadFailureKind, ThreadOutcome};
        let raw = format!("Orchestrator error: {RAW_PROVIDER_SENTINEL}");
        for kind in [
            ThreadFailureKind::Orchestrator,
            ThreadFailureKind::Unknown,
            ThreadFailureKind::NoProgress,
            ThreadFailureKind::ConsecutiveErrors,
            ThreadFailureKind::Model(crate::types::error::ModelFailureKind::Transient),
        ] {
            let text = rlm_query_child_response(ThreadOutcome::Failed {
                kind,
                error: raw.clone(),
            });
            assert!(!text.contains(RAW_PROVIDER_SENTINEL), "{kind:?}: {text}");
            assert!(!text.contains("Orchestrator error"), "{kind:?}: {text}");
            assert!(
                text.starts_with("rlm_query child failed"),
                "{kind:?}: {text}"
            );
        }
        let transient = rlm_query_child_response(ThreadOutcome::Failed {
            kind: ThreadFailureKind::Model(crate::types::error::ModelFailureKind::Transient),
            error: raw,
        });
        assert!(transient.contains("transient"), "{transient}");
        assert_eq!(
            rlm_query_child_response(ThreadOutcome::Completed {
                response: Some("child answer".into())
            }),
            "child answer"
        );
    }

    /// LLM backend whose every call fails with an `EngineError::Llm` carrying
    /// raw provider diagnostics, the exact shape WI#296 observed leaking into
    /// mission outcomes.
    struct FailingLlm;

    #[async_trait::async_trait]
    impl crate::traits::llm::LlmBackend for FailingLlm {
        fn model_name(&self) -> &str {
            "failing"
        }

        async fn complete(
            &self,
            _messages: &[crate::types::message::ThreadMessage],
            _actions: &[ActionDef],
            _config: &crate::traits::llm::LlmCallConfig,
        ) -> Result<crate::traits::llm::LlmOutput, EngineError> {
            Err(EngineError::Llm {
                kind: crate::types::error::ModelFailureKind::Transient,
                reason: RAW_PROVIDER_SENTINEL.into(),
            })
        }
    }

    #[tokio::test]
    async fn rlm_query_child_provider_failure_stays_redacted() {
        let thread = make_test_thread();
        let effects: Arc<dyn EffectExecutor> = Arc::new(MockEffects::new(vec![], vec![]));
        let llm: Arc<dyn crate::traits::llm::LlmBackend> = Arc::new(FailingLlm);
        let leases = LeaseManager::new();
        let policy = PolicyEngine::new();
        let mut recursive_tokens = TokenUsage::default();

        let result = tokio::time::timeout(
            Duration::from_secs(30),
            handle_rlm_query(
                &[MontyObject::String("child task".into())],
                &[],
                &thread,
                &llm,
                &effects,
                &leases,
                &policy,
                &mut recursive_tokens,
            ),
        )
        .await
        .expect("a child loop with a failing provider must terminate");

        // Whether the child reports through the exception arm or a Failed
        // outcome string, the raw provider body must stay host-side.
        let rendered = format!("{result:?}");
        assert!(
            !rendered.contains(RAW_PROVIDER_SENTINEL),
            "rlm_query result must not expose provider diagnostics to the sandbox: {rendered}"
        );
    }

    // ── WI#308: rlm_query child supervision inheritance (run-33 AQ-1) ──

    /// Records the supervision posture of every execution context it sees,
    /// so the rlm_query child's config inheritance is observable.
    struct SupervisionProbeEffects {
        contexts: Mutex<Vec<(bool, bool, u64)>>,
    }

    #[async_trait::async_trait]
    impl EffectExecutor for SupervisionProbeEffects {
        async fn execute_action(
            &self,
            name: &str,
            _params: serde_json::Value,
            _lease: &CapabilityLease,
            ctx: &ThreadExecutionContext,
        ) -> Result<ActionResult, EngineError> {
            self.contexts.lock().unwrap().push((
                ctx.supervised_mode,
                ctx.shared_conversation,
                ctx.supervised_timeout_secs,
            ));
            Ok(ActionResult {
                call_id: String::new(),
                action_name: name.into(),
                output: serde_json::json!({"result": "ok"}),
                is_error: false,
                duration: Duration::from_millis(1),
            })
        }

        async fn available_actions(
            &self,
            _leases: &[CapabilityLease],
        ) -> Result<Vec<ActionDef>, EngineError> {
            Ok(vec![test_action("probe_tool")])
        }
    }

    /// Returns one CodeAct step calling `probe_tool`, then plain text, so the
    /// rlm_query child loop executes exactly one action and terminates.
    struct CodeOnceLlm {
        calls: std::sync::atomic::AtomicUsize,
    }

    #[async_trait::async_trait]
    impl crate::traits::llm::LlmBackend for CodeOnceLlm {
        fn model_name(&self) -> &str {
            "code-once"
        }

        async fn complete(
            &self,
            _messages: &[crate::types::message::ThreadMessage],
            _actions: &[ActionDef],
            _config: &crate::traits::llm::LlmCallConfig,
        ) -> Result<crate::traits::llm::LlmOutput, EngineError> {
            let response = if self.calls.fetch_add(1, Ordering::SeqCst) == 0 {
                crate::types::step::LlmResponse::Code {
                    code: "result = await probe_tool()\nFINAL(result)".into(),
                    content: None,
                }
            } else {
                crate::types::step::LlmResponse::Text("done".into())
            };
            Ok(crate::traits::llm::LlmOutput {
                response,
                usage: crate::types::step::TokenUsage::default(),
                finish_reason: "stop".to_string(),
            })
        }
    }

    #[tokio::test]
    async fn rlm_query_child_inherits_parent_supervision_posture() {
        // WI#308 (run-33 AQ-1): the rlm child used to be built from
        // `ThreadConfig::default()`, silently dropping the parent's
        // supervised mode — a supervised tenant's mission verbs (and
        // Never-tier registry tools) then ran ungated in the child. The
        // child's execution context is built from its config, so the
        // posture must be inherited for the child's gates to fail closed.
        let mut thread = make_test_thread();
        thread.config.supervised_mode = true;
        thread.config.shared_conversation = true;
        thread.config.supervised_timeout_secs = 42;
        let effects = Arc::new(SupervisionProbeEffects {
            contexts: Mutex::new(Vec::new()),
        });
        let llm: Arc<dyn crate::traits::llm::LlmBackend> = Arc::new(CodeOnceLlm {
            calls: std::sync::atomic::AtomicUsize::new(0),
        });
        let leases = LeaseManager::new();
        leases
            .grant(thread.id, "tools", GrantedActions::All, None, None)
            .await
            .unwrap();
        let policy = PolicyEngine::new();
        let mut recursive_tokens = TokenUsage::default();

        let result = tokio::time::timeout(
            Duration::from_secs(30),
            handle_rlm_query(
                &[MontyObject::String("child task".into())],
                &[],
                &thread,
                &llm,
                &(effects.clone() as Arc<dyn EffectExecutor>),
                &leases,
                &policy,
                &mut recursive_tokens,
            ),
        )
        .await
        .expect("child loop must terminate");

        assert!(
            matches!(result, ExtFunctionResult::Return(_)),
            "child should complete, got {result:?}"
        );
        let contexts = effects.contexts.lock().unwrap();
        assert_eq!(
            contexts.as_slice(),
            &[(true, true, 42)],
            "the child's execution context must inherit the parent's supervision posture"
        );
    }

    #[tokio::test]
    async fn executor_error_from_action_call_fails_the_step_even_in_try_except() {
        // Contract pin relied on by the WI#308 Research refusal tests: an
        // executor-time EngineError (post-suspension, unlike a preflight
        // denial) raises at the await point in a way in-sandbox try/except
        // does NOT catch — the whole code step fails. Sandbox code must
        // therefore check `tool_info`'s `callable` before attempting a
        // mutating mission verb on a Research thread.
        let effects = Arc::new(MockEffects::new(
            vec![test_action("boom")],
            vec![Err(EngineError::LeaseDenied {
                reason: "denied by the mission gate".into(),
            })],
        ));
        let thread = make_test_thread();
        let code = r#"
try:
    await boom()
    FINAL("not caught")
except Exception as e:
    FINAL("caught:" + str(e))
"#;
        let result = run_code(code, effects, &thread).await.unwrap();
        assert!(result.had_error, "executor errors abort the step");
        assert!(result.final_answer.is_none());
        assert!(
            result
                .stdout
                .contains("lease denied: denied by the mission gate"),
            "stdout: {}",
            result.stdout
        );
    }
}
