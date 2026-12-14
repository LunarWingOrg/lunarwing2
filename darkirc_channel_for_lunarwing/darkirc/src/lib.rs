// SPDX-License-Identifier: MIT
//! DarkIRC WASM channel for LunarWing.
//!
//! Connects to DarkIRC's P2P anonymous IRC network via a local HTTP adapter
//! that translates between IRC (TCP) and HTTP. The adapter handles the raw
//! IRC protocol; this channel handles LunarWing integration.
//!
//! # Architecture
//!
//!   LunarWing host ──(on_poll)──> this WASM ──(HTTP GET /poll)──> adapter ──(IRC)──> DarkIRC
//!   LunarWing host ──(on_response)──> this WASM ──(HTTP POST /send)──> adapter ──(IRC)──> DarkIRC
//!
//! # Features
//!
//! - Poll-based DM receiving via local adapter
//! - DM pairing support (allowlist / pairing code flow)
//! - Response delivery back through adapter
//! - Status updates (approval needed, auth required, etc.)
//!
//! # Security
//!
//! - Adapter secret is injected by host during HTTP requests (WASM never sees it)
//! - HTTP requests restricted to allowlisted adapter endpoint
//! - All LunarWing security layers apply (prompt injection defense, rate limiting)

wit_bindgen::generate!({
    world: "sandboxed-channel",
    path: "../../ic/wit/channel.wit",
});

use serde::{Deserialize, Serialize};

use exports::lunarwing::agent::channel::{
    AgentResponse, ChannelConfig, Guest, IncomingHttpRequest, OutgoingHttpResponse, PollConfig,
    StatusType, StatusUpdate,
};
use lunarwing::agent::channel_host::{self, EmittedMessage};

// === Adapter API Types ===

// Response from GET /poll on the adapter.
#[derive(Debug, Deserialize)]
struct AdapterPollResponse {
    messages: Vec<AdapterMessage>,
    #[serde(default)]
    batch_id: Option<String>,
}

// A single inbound DM from the adapter.
#[derive(Debug, Deserialize)]
struct AdapterMessage {
    // DarkIRC nick of the sender.
    from: String,
    // Message text (control codes already stripped by adapter).
    text: String,
    // ISO8601 timestamp (parsed from the adapter but currently unused).
    #[allow(dead_code)]
    ts: String,
}

// Request body for POST /send on the adapter.
#[derive(Debug, Serialize)]
struct AdapterSendRequest {
    to: String,
    text: String,
}

#[derive(Debug, Serialize)]
struct AdapterAckRequest<'a> {
    batch_id: &'a str,
}

// === Channel Configuration ===

// Configuration from darkirc.capabilities.json, injected by host via on_start.
#[derive(Debug, Deserialize)]
struct DarkircConfig {
    // HTTP URL of the darkirc-http-adapter.
    #[serde(default = "default_adapter_url")]
    adapter_url: String,

    // DM policy: "open", "allowlist", or "pairing" (default).
    #[serde(default = "default_dm_policy")]
    dm_policy: String,

    // Allowlisted DarkIRC nicks.
    #[serde(default, deserialize_with = "deserialize_string_vec_or_empty")]
    allow_from: Vec<String>,

    #[serde(default)]
    poll_interval_ms: Option<u32>,

    #[serde(default)]
    poll_interval_seconds: Option<u32>,

    // Tenant identifier for workspace path isolation (NEW)
    #[serde(default = "default_tenant_id")]
    tenant_id: String,
}

const MIN_POLL_INTERVAL_MS: u32 = 3_000;

impl DarkircConfig {
    fn requested_poll_interval_ms(&self) -> u32 {
        // Existing seconds overrides can coexist with the sidecar's millisecond default.
        self.poll_interval_seconds
            .map(|seconds| seconds.saturating_mul(1_000))
            .or(self.poll_interval_ms)
            .unwrap_or(MIN_POLL_INTERVAL_MS)
            .max(MIN_POLL_INTERVAL_MS)
    }
}

fn default_adapter_url() -> String {
    String::new()
}

fn default_dm_policy() -> String {
    "pairing".to_string()
}

fn default_tenant_id() -> String {
    "default".to_string()
}

fn deserialize_string_vec_or_empty<'de, D>(deserializer: D) -> Result<Vec<String>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum StringVecOrEmpty {
        Vec(Vec<String>),
        String(String),
    }

    Ok(match StringVecOrEmpty::deserialize(deserializer)? {
        StringVecOrEmpty::Vec(values) => values
            .into_iter()
            .map(|value| value.trim().to_string())
            .filter(|value| !value.is_empty())
            .collect(),
        StringVecOrEmpty::String(value) => value
            .split(',')
            .map(|value| value.trim().to_string())
            .filter(|value| !value.is_empty())
            .map(|s| s.to_string())
            .collect(),
    })
}

// === Channel Metadata ===

// Metadata stored with emitted messages for response routing.
// Passed back to on_response so we know who to reply to.
#[derive(Debug, Serialize, Deserialize)]
struct DarkircMessageMetadata {
    // DarkIRC nick of the sender.
    nick: String,
    // Stable, case-folded principal used for pairing and conversation scope.
    #[serde(default)]
    principal: Option<String>,
    // This channel emits DMs only. A future room path must stamp "group".
    // The default keeps legacy response metadata readable; emitted messages
    // always carry the explicit stamp.
    #[serde(default = "default_chat_type")]
    chat_type: String,
}

fn default_chat_type() -> String {
    "private".to_string()
}

fn rfc1459_casefold(value: &str) -> String {
    value
        .chars()
        .map(|character| match character {
            'A'..='Z' => character.to_ascii_lowercase(),
            '[' => '{',
            ']' => '}',
            '\\' => '|',
            '^' => '~',
            other => other,
        })
        .collect()
}

fn darkirc_principal(nick: &str) -> String {
    format!("darkirc:nick:{}", rfc1459_casefold(nick))
}

// === Workspace Paths (Tenant-Aware) ===

const CHANNEL_NAME: &str = "darkirc";

// NEW: Tenant-aware path helpers
fn adapter_url_path(tenant_id: &str) -> String {
    format!("state/{}/adapter_url", tenant_id)
}

fn dm_policy_path(tenant_id: &str) -> String {
    format!("state/{}/dm_policy", tenant_id)
}

fn allow_from_path(tenant_id: &str) -> String {
    format!("state/{}/allow_from", tenant_id)
}

fn pending_ack_path(tenant_id: &str) -> String {
    format!("state/{}/pending_ack_batch_id", tenant_id)
}

fn tenant_id_path() -> String {
    "state/tenant_id".to_string() // Global, not tenant-specific
}

// Max UTF-8 bytes for a single-message status line (conservative under the
// 512-byte IRC frame). IRC chunking of full responses is owned by the
// adapter (`darkirc_adapter.py`), which splits, numbers, and paces chunks
// from its outbox — this constant only sizes `truncate_for_status`.
const MAX_IRC_MESSAGE_BYTES: usize = 400;

// Max UTF-8 bytes per POST /send request body. The adapter caps request
// bodies at 64 KiB (`ADAPTER_MAX_BODY_BYTES`); staying well under that
// (including JSON envelope overhead) keeps every request accepted. The
// adapter re-splits each part into paced IRC chunks, so this split is a
// safety valve for pathologically long responses — NOT IRC chunking.
const ADAPTER_SEND_MAX_BYTES: usize = 30_000;
const MAX_POLL_BATCH: usize = 100;

// === Channel Implementation ===

struct DarkircChannel;

impl Guest for DarkircChannel {
    // Initialize the channel. Persist config to workspace so on_poll/on_response
    // can read it (each callback gets a fresh WASM instance with no shared state).
    fn on_start(config_json: String) -> Result<ChannelConfig, String> {
        // Do NOT log raw config_json. While the current DarkircConfig has no
        // direct secret fields, logging the full JSON is a credential-leak
        // hazard if future config additions (e.g. adapter tokens) are added.
        // Parse and log a safe summary instead.

        let config: DarkircConfig = serde_json::from_str(&config_json)
            .map_err(|e| format!("Failed to parse config: {}", e))?;

        channel_host::log(
            channel_host::LogLevel::Info,
            &format!(
                "DarkIRC channel starting, adapter at {}",
                config.adapter_url
            ),
        );

        // Store tenant_id for use in on_poll/on_response
        let _ = channel_host::workspace_write(&tenant_id_path(), &config.tenant_id);

        // Use tenant-aware paths
        let adapter_url_path = adapter_url_path(&config.tenant_id);
        let dm_policy_path = dm_policy_path(&config.tenant_id);
        let allow_from_path = allow_from_path(&config.tenant_id);

        // Persist config for subsequent callbacks. adapter_url is only written
        // when actually configured (M3: an empty/default value must NOT be
        // persisted, otherwise runtime reads silently fall back and could route
        // a tenant to the wrong adapter).
        if !config.adapter_url.is_empty() {
            let _ = channel_host::workspace_write(&adapter_url_path, &config.adapter_url);
        }
        let _ = channel_host::workspace_write(&dm_policy_path, &config.dm_policy);

        let allow_from_json =
            serde_json::to_string(&config.allow_from).unwrap_or_else(|_| "[]".to_string());
        let _ = channel_host::workspace_write(&allow_from_path, &allow_from_json);

        // Validate adapter connectivity (non-fatal ─ adapter may start later)
        match adapter_health(&config.adapter_url) {
            Ok(true) => {
                channel_host::log(
                    channel_host::LogLevel::Info,
                    "Adapter health OK, IRC connected",
                );
            }
            Ok(false) => {
                channel_host::log(
                    channel_host::LogLevel::Warn,
                    "[health] Adapter reachable but IRC not connected yet (will retry on poll)",
                );
            }
            Err(e) => {
                channel_host::log(
                    channel_host::LogLevel::Warn,
                    &format!("[health] Adapter not reachable (will retry): {}", e),
                );
            }
        }

        Ok(ChannelConfig {
            display_name: "DarkIRC".to_string(),
            // DarkIRC is P2P over Tor ─ no inbound webhooks needed
            http_endpoints: vec![],
            poll: Some(PollConfig {
                interval_ms: config.requested_poll_interval_ms(),
                enabled: true,
            }),
        })
    }

    // No-op: DarkIRC doesn't receive inbound webhooks.
    fn on_http_request(_req: IncomingHttpRequest) -> OutgoingHttpResponse {
        json_response(
            404,
            serde_json::json!({"error": "DarkIRC channel does not accept webhooks"}),
        )
    }

    // Poll the adapter for new DMs and emit them to the agent.
    fn on_poll() {
        // Read tenant_id first
        let tenant_id = channel_host::workspace_read(&tenant_id_path())
            .unwrap_or_else(|| "default".to_string());

        // Read tenant-aware paths
        let adapter_url = channel_host::workspace_read(&adapter_url_path(&tenant_id))
            .filter(|s| !s.is_empty())
            .unwrap_or_default();

        let poll_url = format!("{}/poll", adapter_url);
        let headers_json = serde_json::json!({}).to_string();
        let pending_ack_path = pending_ack_path(&tenant_id);

        // Workspace writes from a poll commit only after host dispatch succeeds.
        // Therefore any stored token represents a batch accepted by the agent queue.
        if let Some(batch_id) =
            channel_host::workspace_read(&pending_ack_path).filter(|batch_id| !batch_id.is_empty())
        {
            match adapter_ack(&adapter_url, &batch_id) {
                Ok(()) => {
                    if let Err(error) = channel_host::workspace_write(&pending_ack_path, "") {
                        channel_host::log(
                            channel_host::LogLevel::Warn,
                            &format!("Failed to clear committed adapter ACK token: {error}"),
                        );
                        return;
                    }
                }
                Err(error) => {
                    channel_host::log(
                        channel_host::LogLevel::Warn,
                        &format!("[health] Adapter /ack failed (will retry next poll): {error}"),
                    );
                    return;
                }
            }
        }

        let response =
            match channel_host::http_request("GET", &poll_url, &headers_json, None, Some(5_000)) {
                Ok(r) => r,
                Err(e) => {
                    channel_host::log(
                        channel_host::LogLevel::Warn,
                        &format!("[health] Adapter poll failed: {}", e),
                    );
                    return;
                }
            };

        if response.status != 200 {
            channel_host::log(
                channel_host::LogLevel::Warn,
                &format!("[health] Adapter /poll returned HTTP {}", response.status),
            );
            return;
        }

        let poll_response: AdapterPollResponse = match serde_json::from_slice(&response.body) {
            Ok(r) => r,
            Err(e) => {
                channel_host::log(
                    channel_host::LogLevel::Error,
                    &format!("[health] Failed to parse poll response: {}", e),
                );
                return;
            }
        };

        if poll_response.messages.is_empty() {
            return;
        }

        let Some(batch_id) = poll_response.batch_id.as_deref() else {
            channel_host::log(
                channel_host::LogLevel::Warn,
                "[health] Adapter poll response omitted batch_id; batch left unprocessed",
            );
            return;
        };
        if poll_response.messages.len() > MAX_POLL_BATCH {
            channel_host::log(
                channel_host::LogLevel::Error,
                &format!(
                    "[health] Adapter returned {} messages; host limit is {}. Batch left unacked",
                    poll_response.messages.len(),
                    MAX_POLL_BATCH
                ),
            );
            return;
        }
        if let Err(error) = channel_host::workspace_write(&pending_ack_path, batch_id) {
            channel_host::log(
                channel_host::LogLevel::Error,
                &format!("[health] Failed to stage adapter ACK token: {error}"),
            );
            return;
        }

        channel_host::log(
            channel_host::LogLevel::Debug,
            &format!(
                "Received {} message(s) from adapter",
                poll_response.messages.len()
            ),
        );

        for msg in &poll_response.messages {
            handle_inbound_dm(msg);
        }
    }

    // Deliver the agent's response back to the DarkIRC user via the adapter.
    fn on_respond(response: AgentResponse) -> Result<(), String> {
        let metadata: DarkircMessageMetadata = serde_json::from_str(&response.metadata_json)
            .map_err(|e| format!("Failed to parse metadata: {}", e))?;

        send_response_to_nick(&metadata.nick, &response.content)
    }

    fn on_broadcast(user_id: String, response: AgentResponse) -> Result<(), String> {
        send_response_to_nick(&user_id, &response.content)
    }

    // Forward actionable status updates to the DarkIRC user.
    // IRC has no typing indicators, so we only send real status messages.
    fn on_status(update: StatusUpdate) {
        match update.status {
            status if is_actionable_irc_status(status) => {
                let message = update.message.trim();
                if message.is_empty() {
                    return;
                }

                let metadata: DarkircMessageMetadata =
                    match serde_json::from_str(&update.metadata_json) {
                        Ok(m) => m,
                        Err(_) => return,
                    };

                let tenant_id = channel_host::workspace_read(&tenant_id_path())
                    .unwrap_or_else(|| "default".to_string());
                let adapter_url = channel_host::workspace_read(&adapter_url_path(&tenant_id))
                    .filter(|s| !s.is_empty())
                    .unwrap_or_default();

                let truncated = truncate_for_status(message);

                let status_text = format!("[status] {}", truncated);

                if let Err(e) = adapter_send(&adapter_url, &metadata.nick, &status_text) {
                    channel_host::log(
                        channel_host::LogLevel::Debug,
                        &format!("Failed to send status to '{}': {}", metadata.nick, e),
                    );
                }
            }
            // Thinking, Done, StreamChunk, etc. ─ no IRC equivalent.
            // Tool* statuses are actionable but only reach the guest when the
            // host `tool_activity` flag routes them.
            _ => {}
        }
    }

    fn on_shutdown() {
        channel_host::log(
            channel_host::LogLevel::Info,
            "DarkIRC channel shutting down",
        );
    }
}

fn is_actionable_irc_status(status: StatusType) -> bool {
    matches!(
        status,
        StatusType::ApprovalNeeded
            | StatusType::AuthRequired
            | StatusType::AuthCompleted
            | StatusType::ExternalWaiting
            | StatusType::JobStarted
            | StatusType::ToolStarted
            | StatusType::ToolCompleted
            | StatusType::ToolResult
    )
}

// === Inbound Message Handling ===

// Process a single inbound DM from DarkIRC. Applies DM policy (open/allowlist/
// pairing) and emits the message to the agent if allowed.
fn handle_inbound_dm(msg: &AdapterMessage) {
    if msg.text.is_empty() {
        return;
    }

    let nick = &msg.from;

    // --- DM policy enforcement ---
    // Read tenant_id first so all state paths resolve to the tenant-scoped keys.
    let tenant_id =
        channel_host::workspace_read(&tenant_id_path()).unwrap_or_else(|| "default".to_string());
    let allow_from_path = allow_from_path(&tenant_id);
    let dm_policy_path = dm_policy_path(&tenant_id);

    let dm_policy =
        channel_host::workspace_read(&dm_policy_path).unwrap_or_else(|| "pairing".to_string());

    if dm_policy != "open" {
        // Build effective allow list: config allow_from + pairing-approved
        let mut allowed: Vec<String> = channel_host::workspace_read(&allow_from_path)
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default();

        if let Ok(store_allowed) = channel_host::pairing_read_allow_from(CHANNEL_NAME) {
            allowed.extend(store_allowed);
        }

        let normalized_nick = rfc1459_casefold(nick);
        let principal = darkirc_principal(nick);
        let is_allowed = allowed.iter().any(|entry| {
            entry == "*" || entry == &principal || rfc1459_casefold(entry) == normalized_nick
        });

        if !is_allowed {
            if dm_policy == "pairing" {
                let meta = serde_json::json!({ "nick": nick, "principal": principal }).to_string();

                match channel_host::pairing_upsert_request(CHANNEL_NAME, &principal, &meta) {
                    Ok(result) => {
                        // The code is never part of a log line: it is eight
                        // bytes, under the daemon log scrubber's 12-byte
                        // literal-match floor, and this record is drained into
                        // a tracing INFO event that reaches the sandbox-visible
                        // log copy. A repeat request re-reads the stored code,
                        // so the lifecycle record carries only the nick and
                        // whether the request was created.
                        channel_host::log(
                            channel_host::LogLevel::Info,
                            &format!(
                                "Pairing request for '{}': created={}",
                                nick, result.created
                            ),
                        );

                        if result.created {
                            let adapter_url =
                                channel_host::workspace_read(&adapter_url_path(&tenant_id))
                                    .filter(|s| !s.is_empty())
                                    .unwrap_or_default();

                            let reply = format!(
                                "To pair with this agent, run: lunarwing pairing approve darkirc {}",
                                result.code
                            );

                            if let Err(e) = adapter_send(&adapter_url, nick, &reply) {
                                channel_host::log(
                                    channel_host::LogLevel::Error,
                                    &format!("Failed to send pairing reply: {}", e),
                                );
                            }
                        }
                    }
                    Err(e) => {
                        channel_host::log(
                            channel_host::LogLevel::Error,
                            &format!("Pairing upsert failed: {}", e),
                        );
                    }
                }
            } else {
                channel_host::log(
                    channel_host::LogLevel::Debug,
                    &format!("Dropping DM from '{}' (not in allowlist)", nick),
                );
            }
            return;
        }
    }

    // --- Emit to agent ---
    let principal = darkirc_principal(nick);
    let metadata = DarkircMessageMetadata {
        nick: nick.clone(),
        principal: Some(principal.clone()),
        chat_type: default_chat_type(),
    };

    let metadata_json = serde_json::to_string(&metadata).unwrap_or_else(|_| "{}".to_string());

    channel_host::emit_message(&EmittedMessage {
        user_id: principal.clone(),
        user_name: Some(nick.clone()),
        content: msg.text.clone(),
        thread_id: Some(format!("darkirc:dm:v2:{}", principal)),
        metadata_json,
        attachments: Vec::new(),
    });

    channel_host::log(
        channel_host::LogLevel::Debug,
        &format!("Emitted DM from '{}' ({} chars)", nick, msg.text.len()),
    );
}

// === Adapter HTTP Helpers ===

// Check adapter health. Returns Ok(irc_connected).
fn adapter_health(adapter_url: &str) -> Result<bool, String> {
    let url = format!("{}/health", adapter_url);
    let headers_json = serde_json::json!({}).to_string();

    let response = channel_host::http_request("GET", &url, &headers_json, None, Some(3_000))?;

    if response.status != 200 {
        return Err(format!("HTTP {}", response.status));
    }

    #[derive(Deserialize)]
    struct HealthResponse {
        irc_connected: Option<bool>,
    }

    let health: HealthResponse =
        serde_json::from_slice(&response.body).map_err(|e| format!("parse error: {}", e))?;

    Ok(health.irc_connected.unwrap_or(false))
}

fn send_response_to_nick(nick: &str, content: &str) -> Result<(), String> {
    let tenant_id =
        channel_host::workspace_read(&tenant_id_path()).unwrap_or_else(|| "default".to_string());
    let adapter_url = channel_host::workspace_read(&adapter_url_path(&tenant_id))
        .filter(|s| !s.is_empty())
        .unwrap_or_default();

    // The adapter owns IRC chunking, numbering, and pacing; hand it the whole
    // response in one request. Splitting here only guards the adapter's HTTP
    // body cap for pathologically long responses. Each /send returns as soon
    // as the adapter has queued the message, so this stays far inside the
    // host's callback timeout even for long replies.
    let parts = split_message(content, ADAPTER_SEND_MAX_BYTES);
    let total = parts.len();

    for (index, part) in parts.iter().enumerate() {
        if let Err(e) = adapter_send(&adapter_url, nick, part) {
            // Report honestly: a failed part means the recipient sees a gap.
            // Partial delivery must surface as an error, not success.
            channel_host::log(
                channel_host::LogLevel::Error,
                &format!(
                    "Failed to queue part {}/{} for '{}': {}",
                    index + 1,
                    total,
                    nick,
                    e
                ),
            );
            return Err(format!(
                "queued {} of {} part(s) to '{}', then failed: {}",
                index, total, nick, e
            ));
        }
    }

    channel_host::log(
        channel_host::LogLevel::Debug,
        &format!(
            "Queued {} part(s) to '{}' ({} chars total)",
            total,
            nick,
            content.len(),
        ),
    );

    Ok(())
}

// Send a DM via the adapter.
fn adapter_send(adapter_url: &str, to: &str, text: &str) -> Result<(), String> {
    let url = format!("{}/send", adapter_url);

    let payload = serde_json::to_vec(&AdapterSendRequest {
        to: to.to_string(),
        text: text.to_string(),
    })
    .map_err(|e| format!("serialize error: {}", e))?;

    let headers_json = serde_json::json!({
        "Content-Type": "application/json"
    })
    .to_string();

    let response =
        channel_host::http_request("POST", &url, &headers_json, Some(&payload), Some(5_000))?;

    match response.status {
        // 200 = queued (outbox adapter) or sent (legacy adapter); 202 kept
        // for forward compatibility with explicit async-accepted semantics.
        200 | 202 => Ok(()),
        429 => Err("adapter outbox full (message rejected, not queued)".to_string()),
        503 => Err("IRC not connected".to_string()),
        status => {
            let body_str = String::from_utf8_lossy(&response.body);
            Err(format!("HTTP {}: {}", status, body_str))
        }
    }
}

fn adapter_ack(adapter_url: &str, batch_id: &str) -> Result<(), String> {
    let url = format!("{}/ack", adapter_url);
    let payload = serde_json::to_vec(&AdapterAckRequest { batch_id })
        .map_err(|e| format!("serialize error: {}", e))?;
    let headers_json = serde_json::json!({"Content-Type": "application/json"}).to_string();
    let response =
        channel_host::http_request("POST", &url, &headers_json, Some(&payload), Some(5_000))?;
    match response.status {
        200 => Ok(()),
        // Previous ACK may have reached the adapter while its workspace clear
        // was withheld after a later dispatch failure. Stale means already done.
        409 => Ok(()),
        status => Err(format!("HTTP {status}")),
    }
}

// === Utilities ===

fn split_message(text: &str, max_bytes: usize) -> Vec<String> {
    // Normalize CRLF → LF and standalone CR → LF (old Mac line endings).
    // .replace('\r', "\n") handles both in one pass; \r\n becomes \n\n,
    // which is harmless ─ newlines are treated as whitespace at split points.
    let normalized = text.replace('\r', "\n");
    let text_ref: &str = &normalized;

    if text_ref.len() <= max_bytes {
        return vec![text_ref.to_string()];
    }

    let mut chunks = Vec::new();
    let mut remaining = text_ref;

    while !remaining.is_empty() {
        if remaining.len() <= max_bytes {
            chunks.push(remaining.to_string());
            break;
        }

        // Find the largest char boundary whose UTF-8 fits in max_bytes
        let mut end = remaining.len();
        while end > 0 {
            // Ensure we're at a char boundary
            if !remaining.is_char_boundary(end) {
                end -= 1;
                continue;
            }
            // Check byte length
            if remaining[..end].len() <= max_bytes {
                break;
            }
            end -= 1;
        }

        if end == 0 {
            // Single character exceeds max_bytes ─ take it anyway
            let first_char_len = remaining.chars().next().map(|c| c.len_utf8()).unwrap_or(1);
            chunks.push(remaining[..first_char_len].to_string());
            remaining = &remaining[first_char_len..];
            continue;
        }

        let chunk = &remaining[..end];

        // Prefer breaking at newline
        if let Some(nl) = chunk.rfind('\n') {
            if nl > 0 {
                chunks.push(remaining[..nl].to_string());
                remaining = remaining[nl + 1..].trim_start_matches('\n').trim_start();
                continue;
            }
        }

        // Then at a space
        if let Some(sp) = chunk.rfind(' ') {
            if sp > 0 {
                chunks.push(remaining[..sp].to_string());
                remaining = remaining[sp + 1..].trim_start();
                continue;
            }
        }

        // No good break point ─ hard cut at the byte limit
        chunks.push(chunk.to_string());
        remaining = &remaining[end..];
    }

    chunks
}

// Truncate a single-line status message to fit MAX_IRC_MESSAGE_BYTES, reserving
// 3 bytes for a "..." ellipsis. Cuts at the nearest valid UTF-8 char boundary
// at or below the target offset, so multibyte characters (emoji, CJK, accents)
// never panic the slice.
fn truncate_for_status(message: &str) -> String {
    if message.len() <= MAX_IRC_MESSAGE_BYTES {
        return message.to_string();
    }
    let cut = message.floor_char_boundary(MAX_IRC_MESSAGE_BYTES - 3);
    format!("{}...", &message[..cut])
}

// Create a JSON HTTP response.
fn json_response(status: u16, value: serde_json::Value) -> OutgoingHttpResponse {
    let body = serde_json::to_vec(&value).unwrap_or_default();
    let headers = serde_json::json!({"Content-Type": "application/json"}).to_string();

    OutgoingHttpResponse {
        status,
        headers_json: headers.to_string(),
        body,
    }
}

// Export the component.
export!(DarkircChannel);

// === Tests ===

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn generic_progress_statuses_are_not_delivered() {
        assert!(is_actionable_irc_status(StatusType::ExternalWaiting));
        assert!(!is_actionable_irc_status(StatusType::Status));
        assert!(!is_actionable_irc_status(StatusType::Thinking));
    }

    #[test]
    fn tool_activity_statuses_are_actionable_when_routed() {
        // The host only forwards these when the global `tool_activity` flag
        // is on; when they arrive, they render as [status] lines.
        assert!(is_actionable_irc_status(StatusType::ToolStarted));
        assert!(is_actionable_irc_status(StatusType::ToolCompleted));
        assert!(is_actionable_irc_status(StatusType::ToolResult));
    }

    // Shared invariants that EVERY test case must satisfy.
    // These are the contracts that make sense for IRC message splitting ─
    // they don't depend on how we choose split points, only that the output
    // is safe and correct.
    fn assert_split_invariants(chunks: &[String], text: &str, max_bytes: usize) {
        // 1. Byte limit: every chunk fits within max_bytes
        //    (unless a single char exceeds it ─ then that chunk is as small as possible)
        for (i, chunk) in chunks.iter().enumerate() {
            let byte_len = chunk.len();
            // A chunk may exceed max_bytes only if it's a single character
            let single_char = chunk.len() == 1;
            assert!(
                byte_len <= max_bytes
                    || (single_char
                        && chunk.chars().next().map(|c| c.len_utf8()).unwrap_or(1) > max_bytes),
                "chunk {} too long: {} bytes (max={}), chunk={:?}",
                i,
                byte_len,
                max_bytes,
                chunk
            );
        }

        // 2. No empty chunks (empty input may produce one empty chunk ─ handled separately)
        if !text.is_empty() {
            for (i, chunk) in chunks.iter().enumerate() {
                assert!(
                    !chunk.is_empty(),
                    "empty chunk at index {} (text was non-empty)",
                    i
                );
            }
        }

        // 3. Char-boundary safe: every char start in every chunk is a valid UTF-8 boundary
        for chunk in chunks {
            for (byte_idx, _) in chunk.char_indices() {
                assert!(
                    chunk.is_char_boundary(byte_idx),
                    "mid-codepoint split at byte {} in chunk {:?}",
                    byte_idx,
                    chunk
                );
            }
        }

        // 4. No stray \r: CRLF normalized
        for chunk in chunks {
            assert!(!chunk.contains('\r'), "stray \\r in chunk: {:?}", chunk);
        }

        // 5. No data loss: all non-whitespace chars from input appear in output, in order
        //    (whitespace consumed at split points may be lost ─ that's fine)
        let filtered_original: String = text.chars().filter(|c| !c.is_whitespace()).collect();
        let filtered_joined: String = chunks
            .concat()
            .chars()
            .filter(|c| !c.is_whitespace())
            .collect();
        assert_eq!(
            filtered_joined,
            filtered_original,
            "data loss or reordering: original has {} non-ws chars, output has {}",
            filtered_original.chars().count(),
            filtered_joined.chars().count()
        );
    }

    // ── Legacy exact-match tests (keep a couple for sanity, but now use invariant-based) ──

    #[test]
    fn test_split_message_short() {
        let text = "hello";
        let chunks = split_message(text, 400);
        assert_eq!(chunks, vec!["hello"]);
        assert_split_invariants(&chunks, text, 400);
    }

    #[test]
    fn test_split_message_no_break() {
        let text = "a".repeat(500);
        let chunks = split_message(&text, 400);
        assert!(
            chunks.len() >= 2,
            "expected hard split, got {} chunks",
            chunks.len()
        );
        assert_split_invariants(&chunks, &text, 400);
    }

    #[test]
    fn test_split_message_empty() {
        let chunks = split_message("", 400);
        // Normalize empty: single empty chunk is fine
        assert!(chunks.len() == 1 && chunks[0].is_empty());
    }

    // ── Invariant-based tests ──

    #[test]
    fn test_split_message_pure_ascii() {
        let text = "the quick brown fox jumps over the lazy dog";
        let chunks = split_message(text, 20);
        assert_split_invariants(&chunks, text, 20);
    }

    #[test]
    fn test_split_message_at_space() {
        let text = "hello world this is a test";
        let chunks = split_message(text, 15);
        assert!(
            chunks.len() >= 2,
            "expected at least 2 chunks, got {}",
            chunks.len()
        );
        assert_split_invariants(&chunks, text, 15);
    }

    #[test]
    fn test_split_message_at_newline() {
        let text = "line one\nline two\nline three";
        let chunks = split_message(text, 15);
        assert_split_invariants(&chunks, text, 15);
    }

    #[test]
    fn test_split_message_2byte_utf8() {
        // "héllo" ─ the 'é' is 2 bytes in UTF-8
        let text = "héllo hélló hélló hélló hélló";
        let chunks = split_message(text, 7);
        assert_split_invariants(&chunks, text, 7);
    }

    #[test]
    fn test_split_message_4byte_emoji() {
        // 🐴 is 4 bytes in UTF-8
        let text = "🐴 🐴 🐴 🐴 🐴";
        let chunks = split_message(text, 9);
        assert_split_invariants(&chunks, text, 9);
    }

    #[test]
    fn test_split_message_mixed() {
        // This used to have a fragile character-count assertion.
        // Now we just assert the 5 invariants ─ any split strategy is valid
        // as long as all contracts hold.
        let text = "Hello 🐴 world!\nThis is a test\nwith mixed ASCII and emoji 🐴 here";
        let chunks = split_message(text, 25);
        assert!(chunks.len() >= 2);
        assert_split_invariants(&chunks, text, 25);
    }

    #[test]
    fn test_split_message_crlf_normalized() {
        let text = "Line one\r\nLine two\r\nLine three";
        let chunks = split_message(text, 400);
        // Explicit CRLF check in output
        let joined: String = chunks.concat();
        assert!(!joined.contains("\r"), "stray \\r in output: {:?}", joined);
        assert_split_invariants(&chunks, text, 400);
    }

    #[test]
    fn test_split_message_standalone_cr_normalized() {
        // Old Mac line endings: standalone \r (not \r\n)
        let text = "Line one\rLine two\rLine three";
        let chunks = split_message(text, 400);
        for chunk in &chunks {
            assert!(!chunk.contains('\r'), "stray \\r in chunk: {:?}", chunk);
        }
        assert_split_invariants(&chunks, text, 400);
    }

    #[test]
    fn test_split_message_unicode_no_split_mid_char() {
        let test_strings = vec![
            "日本語",              // Japanese
            "Привет мир",          // Cyrillic
            "안녕하세요 세계",     // Korean
            "مرحبا بالعالم",       // Arabic
            "🐴 🐴 🐴 🐴",         // Emoji
            "café résumé naïve",   // Latin with accents
            "🦄 🌙 🗡️ ⚔️ 🐴 🏯🌸", // More emoji
        ];
        for text in test_strings {
            let chunks = split_message(text, 10);
            assert_split_invariants(&chunks, text, 10);
        }
    }

    #[test]
    fn test_split_message_edge_cases() {
        // Various edge cases that must not panic and must satisfy invariants
        let long_no_break = "a".repeat(1000);
        let cases = vec![
            ("single space", " ", 10),
            ("multiple spaces", "     ", 10),
            ("tabs", "\t\t\t", 10),
            ("newline span", "\n\n\n\n", 10),
            ("mixed whitespace", "  \t  \n  ", 10),
            ("ascii punctuation", "!#$%&()*+,-./:;<=>?@[\\]{}|", 20),
            ("long no-break string", &long_no_break, 400),
            (
                "alternating spaces",
                "a b c d e f g h i j k l m n o p q r s t u v w x y z",
                10,
            ),
        ];
        for (_name, text, max_bytes) in cases {
            let chunks = split_message(text, max_bytes);
            assert_split_invariants(&chunks, text, max_bytes);
        }
    }

    #[test]
    fn test_split_message_single_giant_char() {
        // A single character that exceeds max_bytes must not panic
        // and must produce a valid (albeit oversized) chunk
        let text = "a"; // Won't exceed, but let's test the guard path exists
        let chunks = split_message(text, 1);
        assert!(!chunks.is_empty());
        assert_split_invariants(&chunks, text, 1);
    }

    // ── Adapter-owned chunking (regression: dropped tails of long replies) ──

    #[test]
    fn responses_under_adapter_body_cap_are_sent_in_one_request() {
        // The WASM layer used to pre-split at the 400-byte IRC budget and POST
        // one request per chunk; combined with the adapter's blocking paced
        // /send, chunks 2+ timed out and long replies lost their tail. IRC
        // chunking is now delegated to the adapter's outbox: anything under
        // ADAPTER_SEND_MAX_BYTES must go out as a single /send request.
        let text = "word ".repeat(1_000); // 5 KB — far over the IRC frame size
        let parts = split_message(&text, ADAPTER_SEND_MAX_BYTES);
        assert_eq!(
            parts.len(),
            1,
            "IRC chunking must be delegated to the adapter"
        );
    }

    #[test]
    fn oversized_responses_split_under_adapter_body_cap() {
        // Safety valve: parts must stay under the adapter's 64 KiB body cap.
        let text = "word ".repeat(20_000); // ~100 KB
        let parts = split_message(&text, ADAPTER_SEND_MAX_BYTES);
        assert!(parts.len() > 1);
        for part in &parts {
            assert!(part.len() <= ADAPTER_SEND_MAX_BYTES);
        }
        assert_split_invariants(&parts, &text, ADAPTER_SEND_MAX_BYTES);
    }

    // ── Status truncation tests (H1 regression: multibyte UTF-8) ──

    #[test]
    fn test_truncate_for_status_passthrough() {
        // Short messages are returned unchanged.
        assert_eq!(truncate_for_status("hello"), "hello");
        // Empty is unchanged.
        assert_eq!(truncate_for_status(""), "");
        // Exactly at the byte limit is NOT truncated.
        let exact = "a".repeat(MAX_IRC_MESSAGE_BYTES);
        assert_eq!(truncate_for_status(&exact), exact);
        assert!(!exact.ends_with("..."));
    }

    #[test]
    fn test_truncate_for_status_ascii_truncates() {
        let text = "a".repeat(MAX_IRC_MESSAGE_BYTES + 5);
        let truncated = truncate_for_status(&text);
        assert!(truncated.ends_with("..."));
        assert!(truncated.len() <= MAX_IRC_MESSAGE_BYTES);
        // 397 ASCII chars kept + "..." = 400 bytes.
        assert_eq!(truncated.len(), MAX_IRC_MESSAGE_BYTES);
    }

    #[test]
    fn test_truncate_for_status_multibyte_no_panic() {
        // Regression for H1: the old code sliced &message[..397], which lands
        // mid-codepoint here (201 × 'é' = 402 bytes; byte 397 is byte 1 of é #199)
        // and panicked the WASM instance.
        let text = "é".repeat(201);
        let truncated = truncate_for_status(&text);
        assert!(truncated.ends_with("..."));
        assert!(truncated.len() <= MAX_IRC_MESSAGE_BYTES);

        // The kept portion (minus "...") must be a char-boundary-aligned prefix
        // of the original message — no split mid-codepoint, no data corruption.
        let kept = &truncated[..truncated.len() - 3];
        assert!(text.starts_with(kept));
        assert!(text.is_char_boundary(kept.len()));
    }

    #[test]
    fn test_truncate_for_status_emoji_no_panic() {
        // 4-byte emoji: 101 × 🐴 = 404 bytes. floor_char_boundary(397) -> 396
        // (start of emoji #100), so 99 emojis are kept.
        let text = "🐴".repeat(101);
        let truncated = truncate_for_status(&text);
        assert!(truncated.ends_with("..."));
        assert!(truncated.len() <= MAX_IRC_MESSAGE_BYTES);
        let kept = &truncated[..truncated.len() - 3];
        assert!(text.starts_with(kept));
        assert!(text.is_char_boundary(kept.len()));
    }

    #[test]
    fn test_truncate_for_status_byte_budget_invariants() {
        // Across scripts of differing byte-widths, the output must always fit
        // the byte budget and keep a char-boundary-aligned prefix.
        let cases: Vec<String> = vec![
            "café résumé naïve".repeat(50),
            "日本語のステータス".repeat(60),
            "🦄🌙🗡️⚔️🐴🏯🌸".repeat(60),
            format!("{}{}", "x".repeat(396), "é赛道🐴"),
        ];
        for text in cases {
            let truncated = truncate_for_status(&text);
            assert!(
                truncated.len() <= MAX_IRC_MESSAGE_BYTES,
                "status over byte budget: {} bytes",
                truncated.len()
            );
            assert!(truncated.ends_with("..."), "missing ellipsis");
            let kept = &truncated[..truncated.len() - 3];
            assert!(text.starts_with(kept), "prefix not preserved");
            assert!(text.is_char_boundary(kept.len()), "split mid-codepoint");
        }
    }

    // ── Config / serialization tests (unchanged) ──

    #[test]
    fn test_parse_poll_response() {
        let json = r#"{
            "batch_id": "opaque-batch-token",
            "messages": [
                {"from": "alice", "text": "hello", "ts": "2026-03-05T12:00:00Z"},
                {"from": "bob", "text": "hey there", "ts": "2026-03-05T12:01:00Z"}
            ]
        }"#;
        let resp: AdapterPollResponse = serde_json::from_str(json).unwrap();
        assert_eq!(resp.messages.len(), 2);
        assert_eq!(resp.messages[0].from, "alice");
        assert_eq!(resp.messages[1].text, "hey there");
        assert_eq!(resp.batch_id.as_deref(), Some("opaque-batch-token"));
    }

    #[test]
    fn test_parse_poll_empty() {
        let json = r#"{
            "messages": []
        }"#;
        let resp: AdapterPollResponse = serde_json::from_str(json).unwrap();
        assert!(resp.messages.is_empty());
        assert!(resp.batch_id.is_none());
    }

    #[test]
    fn legacy_poll_without_batch_id_fails_safe() {
        let resp: AdapterPollResponse =
            serde_json::from_str(r#"{"messages":[{"from":"alice","text":"hello","ts":"now"}]}"#)
                .unwrap();
        assert_eq!(resp.messages.len(), 1);
        assert!(resp.batch_id.is_none());
    }

    #[test]
    fn ack_request_serializes_exact_batch_id() {
        let json = serde_json::to_string(&AdapterAckRequest {
            batch_id: "opaque-batch-token",
        })
        .unwrap();
        assert_eq!(json, r#"{"batch_id":"opaque-batch-token"}"#);
    }

    #[test]
    fn test_config_defaults() {
        let config: DarkircConfig = serde_json::from_str("{}").unwrap();
        assert_eq!(config.adapter_url, "");
        assert_eq!(config.dm_policy, "pairing");
        assert!(config.allow_from.is_empty());
        assert_eq!(config.requested_poll_interval_ms(), 3_000);
    }

    #[test]
    fn test_config_full() {
        let json = r#"{
            "adapter_url": "http://10.0.0.5:7000",
            "dm_policy": "allowlist",
            "allow_from": ["sun", "kageho"],
            "poll_interval_ms": 5500
        }"#;
        let config: DarkircConfig = serde_json::from_str(json).unwrap();
        assert_eq!(config.adapter_url, "http://10.0.0.5:7000");
        assert_eq!(config.dm_policy, "allowlist");
        assert_eq!(config.allow_from, vec!["sun", "kageho"]);
        assert_eq!(config.requested_poll_interval_ms(), 5_500);
    }

    #[test]
    fn test_config_poll_interval_bounds_and_legacy_override() {
        for (json, expected_ms) in [
            (r#"{"poll_interval_ms":0}"#, 3_000),
            (r#"{"poll_interval_seconds":1}"#, 3_000),
            (
                r#"{"poll_interval_seconds":45,"poll_interval_ms":3000}"#,
                45_000,
            ),
            (r#"{"poll_interval_seconds":4294967295}"#, u32::MAX),
        ] {
            let config: DarkircConfig = serde_json::from_str(json).unwrap();
            assert_eq!(config.requested_poll_interval_ms(), expected_ms, "{json}");
        }
    }

    #[test]
    fn test_metadata_roundtrip() {
        let meta = DarkircMessageMetadata {
            nick: "sun".to_string(),
            principal: Some("darkirc:nick:sun".to_string()),
            chat_type: default_chat_type(),
        };
        let json = serde_json::to_string(&meta).unwrap();
        let parsed: DarkircMessageMetadata = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed.nick, "sun");
        assert_eq!(parsed.principal.as_deref(), Some("darkirc:nick:sun"));
        assert!(json.contains(r#""chat_type":"private""#));
        assert_eq!(parsed.chat_type, "private");
    }

    #[test]
    fn rfc1459_principal_is_deterministic_across_case_variants() {
        assert_eq!(darkirc_principal("Alice"), darkirc_principal("aLICE"));
        assert_eq!(
            darkirc_principal("Nick[One]"),
            darkirc_principal("nick{one}")
        );
        assert_ne!(darkirc_principal("alice"), darkirc_principal("bob"));
    }

    #[test]
    fn legacy_metadata_without_principal_still_deserializes() {
        let parsed: DarkircMessageMetadata = serde_json::from_str(r#"{"nick":"sun"}"#)
            .expect("legacy response metadata must remain readable");
        assert_eq!(parsed.nick, "sun");
        assert!(parsed.principal.is_none());
        assert_eq!(parsed.chat_type, "private");
    }

    #[test]
    fn test_send_request_serialization() {
        let req = AdapterSendRequest {
            to: "alice".to_string(),
            text: "hello".to_string(),
        };
        let json = serde_json::to_string(&req).unwrap();
        assert!(json.contains(r#""to":"alice"#));
        assert!(json.contains(r#""text":"hello"#));
    }
}
