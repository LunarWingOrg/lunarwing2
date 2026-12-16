#![allow(dead_code)]

//! WeeChat Relay WASM channel for LunarWing.
//!
//! Connects to WeeChat's API relay protocol (v2) via HTTP polling or WebSocket.
//! This channel bridges LunarWing agents to any IRC network supported by WeeChat.
//!
//! # Architecture
//!
//!   LunarWing host → (on_poll) → this WASM → HTTP GET /api/buffers/*/lines → WeeChat
//!   LunarWing host → (on_respond) → this WASM → HTTP POST /api/input → WeeChat
//!
//! # Connection Modes
//!
//! - **auto** (default): Use WebSocket adapter if running, else fall back to HTTP polling
//! - **websocket**: Always route through ws_adapter.py (error if adapter not running)
//! - **http**: Direct HTTP polling of WeeChat relay every 3-5 seconds
//!
//! The WebSocket adapter (`ws_adapter.py`) runs as a separate process, holds a
//! persistent WebSocket connection to WeeChat, and exposes a local HTTP API that
//! mirrors WeeChat's REST format. The WASM polls the adapter instead of WeeChat
//! directly, getting real-time message delivery at WebSocket latency.
//!
//! # Features
//!
//! - Multi-network IRC support (libera, OFTC, ergo, darkirc, etc.)
//! - DM and group channel support
//! - Message chunking for IRC line length limits
//! - Per-buffer watermarking to avoid replaying history
//! - Network filtering (allowlist/denylist)
//!
//! # Security
//!
//! - Relay password injected by host via config
//! - HTTP requests restricted to configured relay endpoint
//! - All LunarWing security layers apply (prompt injection defense, rate limiting)

wit_bindgen::generate!({
    world: "sandboxed-channel",
    path: "../../ic/wit/channel.wit",
});

use serde::{Deserialize, Serialize};
use std::collections::HashMap;

use exports::lunarwing::agent::channel::{
    AgentResponse, ChannelConfig, Guest, IncomingHttpRequest, OutgoingHttpResponse, PollConfig,
    StatusType, StatusUpdate,
};
use lunarwing::agent::channel_host::{self, EmittedMessage};
use pairing::CHANNEL_NAME;

mod pairing;

// ============================================================================
// WeeChat API Types
// ============================================================================

/// Response from GET /api/version
#[derive(Debug, Deserialize)]
struct VersionResponse {
    weechat_version: Option<String>,
    relay_api_version: Option<String>,
}

/// Response from GET /api/buffers
#[derive(Debug, Deserialize)]
struct BuffersResponse {
    buffers: Option<Vec<BufferInfo>>,
}

/// Single buffer info
#[derive(Debug, Deserialize, Serialize, Clone)]
struct BufferInfo {
    id: Option<i64>,
    #[serde(alias = "name")]
    full_name: Option<String>,
    short_name: Option<String>,
}

/// Response from GET /api/buffers/<name>/lines
#[derive(Debug, Deserialize)]
struct LinesResponse {
    lines: Option<Vec<LineInfo>>,
}

/// Single IRC line
#[derive(Debug, Deserialize)]
struct LineInfo {
    id: Option<i64>,
    date: Option<String>,
    date_printed: Option<String>,
    tags: Option<Vec<String>>,
    prefix: Option<String>,
    message: Option<String>,
}

/// Request body for POST /api/input
#[derive(Debug, Serialize)]
struct InputRequest {
    buffer_name: String,
    command: String,
}

// ============================================================================
// Channel Configuration
// ============================================================================

/// Configuration from weechat.capabilities.json, injected by host via on_start.
#[derive(Debug, Deserialize)]
struct WeechatConfig {
    /// HTTP URL of WeeChat relay (e.g., http://127.0.0.1:9001)
    #[serde(default = "default_relay_url")]
    relay_url: String,

    /// Relay password (plain text, injected by host)
    #[serde(default, alias = "weechat_relay_password")]
    relay_password: String,

    /// Connection mode: "auto" (default), "websocket", or "http"
    /// - auto: use ws_adapter if reachable, else fall back to HTTP polling
    /// - websocket: always use ws_adapter (fails if not running)
    /// - http: direct HTTP polling of WeeChat relay
    #[serde(default = "default_connection_mode")]
    connection_mode: String,

    /// URL of the ws_adapter.py process (default: http://127.0.0.1:6681)
    /// Used when connection_mode is "websocket" or "auto".
    #[serde(default = "default_ws_adapter_url")]
    ws_adapter_url: String,

    /// Networks to monitor (empty = all networks)
    #[serde(default, deserialize_with = "deserialize_string_vec_or_empty")]
    networks: Vec<String>,

    /// Networks to exclude
    #[serde(default, deserialize_with = "deserialize_string_vec_or_empty")]
    exclude_networks: Vec<String>,

    /// Regex filter for buffer names (applied to full_name)
    #[serde(default)]
    buffer_filter: Option<String>,

    /// DM policy: "open", "allowlist", or "pairing" (default "pairing")
    #[serde(default = "default_dm_policy")]
    dm_policy: String,

    /// Whether the host supplied `dm_policy` as an explicit setup override.
    #[serde(default)]
    dm_policy_explicit: bool,

    /// Group policy: "open", "allowlist", or "deny" (default "allowlist")
    #[serde(default = "default_group_policy")]
    group_policy: String,

    /// Allowlisted sender IDs (nick or nick!user@host)
    #[serde(default, deserialize_with = "deserialize_string_vec_or_empty")]
    allow_from: Vec<String>,

    /// Max characters per IRC message chunk
    #[serde(default = "default_max_chunk_length")]
    max_chunk_length: usize,

    /// Poll interval in seconds (minimum 3)
    #[serde(default = "default_poll_interval")]
    poll_interval_seconds: u32,

    /// Log the reason every time a message is silently dropped.
    #[serde(default)]
    verbose_drops: bool,

    /// Emit verbose per-poll diagnostic logging (buffer dumps, config reloads,
    /// per-poll line counts, response metadata). Off by default; this is the
    /// master switch for the chatty diagnostics used while debugging the
    /// adapter/port issues. When enabled it also implies `verbose_drops`.
    #[serde(default)]
    debug_logging: bool,
}

fn default_relay_url() -> String {
    "http://127.0.0.1:9001".to_string()
}

fn default_connection_mode() -> String {
    "auto".to_string()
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
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(ToString::to_string)
            .collect(),
    })
}

fn default_ws_adapter_url() -> String {
    "http://127.0.0.1:6681".to_string()
}

fn default_dm_policy() -> String {
    // New installs default to `pairing`: an unpaired sender gets pairing
    // instructions and does not execute under owner scope. This matches the
    // documented setup prompt and capabilities default. Existing deployments
    // with an explicit `open`/`allowlist`/`pairing` value keep that value
    // because the adapter config and persisted workspace state are honored
    // before this default is used.
    "pairing".to_string()
}

fn is_known_dm_policy(policy: &str) -> bool {
    matches!(policy, "open" | "pairing" | "allowlist")
}

fn resolve_initial_dm_policy(
    configured_policy: &str,
    configured_explicitly: bool,
    persisted_policy: Option<&str>,
) -> String {
    if configured_explicitly {
        return configured_policy.to_string();
    }

    persisted_policy
        .filter(|policy| !policy.trim().is_empty())
        .map(ToString::to_string)
        .unwrap_or_else(|| configured_policy.to_string())
}

fn log_invalid_dm_policy(policy: &str) {
    channel_host::log(
        channel_host::LogLevel::Warn,
        &format!(
            "Unknown dm_policy '{}'; valid values are open, pairing, or allowlist. Rejecting DMs until configuration is fixed",
            policy
        ),
    );
}

fn sender_allowed_by_policy(
    nick: &str,
    hostmask: &str,
    identity: &WeechatSenderIdentity,
    policy: &str,
    allow_from: &[String],
    pairing_allowed: &[String],
) -> Option<bool> {
    let normalized_nick = irc_casefold(nick, identity.case_mapping);
    let normalized_hostmask = irc_casefold(hostmask, identity.case_mapping);
    let paired = pairing_allowed.iter().any(|entry| {
        entry == &identity.principal
            || irc_casefold(entry, identity.case_mapping) == normalized_nick
    });
    let allowlisted = allow_from.iter().any(|entry| {
        entry == "*"
            || entry == &identity.principal
            || identity.account.as_deref().is_some_and(|account| {
                irc_casefold(entry, identity.case_mapping)
                    == irc_casefold(account, identity.case_mapping)
            })
            || if entry.contains('!') {
                irc_casefold(entry, identity.case_mapping) == normalized_hostmask
            } else {
                irc_casefold(entry, identity.case_mapping) == normalized_nick
            }
    });

    match policy {
        "open" => Some(true),
        "pairing" => Some(paired),
        "allowlist" => Some(allowlisted || paired),
        _ => None,
    }
}

fn startup_log_summary(config: &WeechatConfig) -> String {
    let connection_mode = match config.connection_mode.as_str() {
        "auto" => "auto",
        "http" => "http",
        "websocket" => "websocket",
        _ => "invalid",
    };

    format!(
        "WeeChat Relay channel starting (relay configured: {}, ws adapter configured: {}, connection mode: {})",
        !config.relay_url.trim().is_empty(),
        !config.ws_adapter_url.trim().is_empty(),
        connection_mode
    )
}

fn default_group_policy() -> String {
    "allowlist".to_string()
}

fn default_max_chunk_length() -> usize {
    420
}

fn default_poll_interval() -> u32 {
    3
}

// ============================================================================
// Channel Metadata
// ============================================================================

/// Metadata stored with emitted messages for response routing.
#[derive(Debug, Serialize, Deserialize)]
struct WeechatMessageMetadata {
    /// Full buffer name (e.g., "irc.libera.#openclaw")
    buffer: String,
    /// Network name (e.g., "libera")
    network: String,
    /// Target (channel or DM nick)
    target: String,
    /// Sender nick
    nick: String,
    /// Is this a DM or group channel?
    is_dm: bool,
    /// Conversation shape (`"group"` or `"private"`) for the host's
    /// `IncomingMessage::is_shared_conversation()` privacy predicates.
    /// Derived from `is_dm`; absent on legacy metadata.
    #[serde(default)]
    chat_type: String,
    /// Versioned sender principal used for pairing and conversation scope.
    #[serde(default)]
    sender_principal: Option<String>,
    /// Authenticated IRC account when supplied by the relay tags.
    #[serde(default)]
    account: Option<String>,
    /// IRC case mapping used to normalize the principal.
    #[serde(default)]
    case_mapping: Option<String>,
}

/// Conversation-shape stamp emitted for a DM buffer.
const CHAT_TYPE_PRIVATE: &str = "private";
/// Conversation-shape stamp emitted for a group/channel buffer.
const CHAT_TYPE_GROUP: &str = "group";

/// Map `is_dm` onto the host-side conversation-shape stamp.
///
/// Kept as a single function so the emitted JSON and the host predicate
/// (`is_shared_conversation()`) can never disagree about which buffers are
/// shared.
fn chat_type_for(is_dm: bool) -> &'static str {
    if is_dm {
        CHAT_TYPE_PRIVATE
    } else {
        CHAT_TYPE_GROUP
    }
}

/// Build the metadata stamped onto an emitted inbound message.
///
/// Group buffers must stamp `chat_type: "group"` so the host applies its
/// shared-conversation gates (private-only tools, approval-required tools,
/// tool-result images) to IRC rooms.
fn emitted_metadata(
    buffer_name: &str,
    network: &str,
    target: &str,
    nick: &str,
    is_dm: bool,
    identity: &WeechatSenderIdentity,
) -> WeechatMessageMetadata {
    WeechatMessageMetadata {
        buffer: buffer_name.to_string(),
        network: network.to_string(),
        target: target.to_string(),
        nick: nick.to_string(),
        is_dm,
        chat_type: chat_type_for(is_dm).to_string(),
        sender_principal: Some(identity.principal.clone()),
        account: identity.account.clone(),
        case_mapping: Some(identity.case_mapping.name().to_string()),
    }
}

/// Validated network-qualified target for proactive WeeChat delivery.
#[derive(Debug, PartialEq, Eq)]
struct WeechatProactiveTarget {
    buffer: String,
    network: String,
    target: String,
    is_dm: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum IrcCaseMapping {
    Ascii,
    Rfc1459,
    StrictRfc1459,
}

impl IrcCaseMapping {
    fn from_name(name: &str) -> Option<Self> {
        match name.to_ascii_lowercase().as_str() {
            "ascii" => Some(Self::Ascii),
            "rfc1459" => Some(Self::Rfc1459),
            "strict-rfc1459" => Some(Self::StrictRfc1459),
            _ => None,
        }
    }

    fn name(self) -> &'static str {
        match self {
            Self::Ascii => "ascii",
            Self::Rfc1459 => "rfc1459",
            Self::StrictRfc1459 => "strict-rfc1459",
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
struct WeechatSenderIdentity {
    principal: String,
    account: Option<String>,
    case_mapping: IrcCaseMapping,
}

fn irc_casefold(value: &str, mapping: IrcCaseMapping) -> String {
    value
        .chars()
        .map(|character| match character {
            'A'..='Z' => character.to_ascii_lowercase(),
            '[' if mapping != IrcCaseMapping::Ascii => '{',
            ']' if mapping != IrcCaseMapping::Ascii => '}',
            '\\' if mapping != IrcCaseMapping::Ascii => '|',
            '^' if mapping == IrcCaseMapping::Rfc1459 => '~',
            other => other,
        })
        .collect()
}

fn case_mapping_from_tags(tags: &[String]) -> IrcCaseMapping {
    tags.iter()
        .find_map(|tag| tag.strip_prefix("casemapping_"))
        .and_then(IrcCaseMapping::from_name)
        .unwrap_or(IrcCaseMapping::Rfc1459)
}

fn extract_account_from_tags(tags: &[String]) -> Option<&str> {
    tags.iter()
        .find_map(|tag| {
            tag.strip_prefix("account_")
                .or_else(|| tag.strip_prefix("account="))
                .or_else(|| tag.strip_prefix("irc_account_"))
        })
        .filter(|account| !account.is_empty() && *account != "*")
}

fn weechat_sender_identity(network: &str, nick: &str, tags: &[String]) -> WeechatSenderIdentity {
    let case_mapping = case_mapping_from_tags(tags);
    let network = network.to_ascii_lowercase();
    let account = extract_account_from_tags(tags).map(str::to_string);
    let principal = if let Some(account) = account.as_deref() {
        format!("account:{network}:{}", irc_casefold(account, case_mapping))
    } else {
        format!("nick:{network}:{}", irc_casefold(nick, case_mapping))
    };

    WeechatSenderIdentity {
        principal,
        account,
        case_mapping,
    }
}

fn parse_proactive_target(value: &str) -> Result<WeechatProactiveTarget, String> {
    let value = value.trim();
    if value.is_empty() {
        return Err("WeeChat proactive target is empty".to_string());
    }
    if value
        .chars()
        .any(|ch| ch.is_control() || ch.is_whitespace())
    {
        return Err(
            "WeeChat proactive target must not contain whitespace or control characters"
                .to_string(),
        );
    }

    let mut parts = value.splitn(3, '.');
    let prefix = parts.next();
    let network = parts.next().unwrap_or_default();
    let target = parts.next().unwrap_or_default();
    if prefix != Some("irc") || network.is_empty() || target.is_empty() || network == "server" {
        return Err(
            "WeeChat proactive target must use irc.<network>.<nick-or-channel>".to_string(),
        );
    }
    if !network
        .chars()
        .all(|ch| ch.is_ascii_alphanumeric() || ch == '-' || ch == '_')
    {
        return Err("WeeChat proactive target contains an invalid network name".to_string());
    }

    let is_dm = is_dm_target(target);
    if is_dm && (target.starts_with('-') || target.starts_with('/') || target.contains(',')) {
        return Err("WeeChat proactive DM target contains unsafe command syntax".to_string());
    }

    Ok(WeechatProactiveTarget {
        buffer: value.to_string(),
        network: network.to_string(),
        target: target.to_string(),
        is_dm,
    })
}

// ============================================================================
// Workspace Paths
// ============================================================================

const RELAY_URL_PATH: &str = "state/relay_url";
const RELAY_PASSWORD_PATH: &str = "state/relay_password";
const CONNECTION_MODE_PATH: &str = "state/connection_mode";
const NETWORKS_PATH: &str = "state/networks";
const EXCLUDE_NETWORKS_PATH: &str = "state/exclude_networks";
const BUFFER_FILTER_PATH: &str = "state/buffer_filter";
const DM_POLICY_PATH: &str = "state/dm_policy";
const GROUP_POLICY_PATH: &str = "state/group_policy";
const ALLOW_FROM_PATH: &str = "state/allow_from";
const MAX_CHUNK_LENGTH_PATH: &str = "state/max_chunk_length";
const LAST_SEEN_DATES_PATH: &str = "state/last_seen_dates"; // JSON: {buffer: timestamp_ms} (unused, kept for migration)
const LAST_SEEN_IDS_PATH: &str = "state/last_seen_ids"; // JSON: {buffer: last_line_id}
const BUFFER_LIST_PATH: &str = "state/buffer_list"; // JSON: [BufferInfo]
const WS_ADAPTER_URL_PATH: &str = "state/ws_adapter_url";
const VERBOSE_DROPS_PATH: &str = "state/verbose_drops";
const DEBUG_LOGGING_PATH: &str = "state/debug_logging";
const EVENT_CURSOR_PATH: &str = "state/event_cursor"; // global /api/wait cursor (longpoll mode)
const INGEST_MODE_PATH: &str = "state/ingest_mode"; // "longpoll" | "poll"

// Long-poll timing — must satisfy: wait < HTTP timeout < host callback_timeout (30s).
const WAIT_TIMEOUT_SECS: u32 = 20;
const WAIT_HTTP_TIMEOUT_MS: u32 = 25_000;

// ============================================================================
// Channel Implementation
// ============================================================================

struct WeechatRelayChannel;

impl Guest for WeechatRelayChannel {
    fn on_broadcast(user_id: String, response: AgentResponse) -> Result<(), String> {
        if !response.attachments.is_empty() {
            return Err(
                "WeeChat proactive delivery does not support attachments; none were sent"
                    .to_string(),
            );
        }
        if response.content.is_empty() {
            return Err("WeeChat proactive message is empty; nothing was sent".to_string());
        }

        let route = parse_proactive_target(&user_id)?;
        let relay_url =
            channel_host::workspace_read(RELAY_URL_PATH).unwrap_or_else(default_relay_url);
        let relay_password = channel_host::workspace_read(RELAY_PASSWORD_PATH).unwrap_or_default();
        let max_chunk = channel_host::workspace_read(MAX_CHUNK_LENGTH_PATH)
            .and_then(|value| value.parse::<usize>().ok())
            .unwrap_or_else(default_max_chunk_length);
        let chunks: Vec<String> = outbound_lines(&response.content)
            .iter()
            .flat_map(|line| split_message(line, max_chunk))
            .collect();

        let report = deliver_chunk_batch(&route.buffer, &chunks, |chunk| {
            if route.is_dm {
                send_dm(
                    &relay_url,
                    &relay_password,
                    &route.buffer,
                    &route.network,
                    &route.target,
                    chunk,
                )
            } else {
                send_message(&relay_url, &relay_password, &route.buffer, chunk)
            }
        });

        // Partial delivery is reported, never replayed: re-sending the accepted
        // chunks would duplicate them in the buffer. A fully delivered batch
        // stays quiet — only actual failures produce a warning.
        if report.delivered > 0 {
            if !report.failures.is_empty() {
                channel_host::log(
                    channel_host::LogLevel::Warn,
                    &format!(
                        "Partially delivered proactive message to '{}': {} of {} chunk(s) sent; {} failed at positions [{}]; categories: {}",
                        route.buffer,
                        report.delivered,
                        report.total,
                        report.failures.len(),
                        report.failure_positions(),
                        report.category_counts(),
                    ),
                );
            }
            Ok(())
        } else {
            Err(report.error_message(&route.buffer))
        }
    }
    /// Initialize the channel. Persist config to workspace and verify connectivity.
    fn on_start(config_json: String) -> Result<ChannelConfig, String> {
        // Do NOT log raw config_json: it contains host-injected secrets
        // (e.g. relay_password). Log a sanitized summary instead.

        let config: WeechatConfig = serde_json::from_str(&config_json)
            .map_err(|e| format!("Failed to parse config: {}", e))?;
        let persisted_dm_policy = channel_host::workspace_read(DM_POLICY_PATH);
        let dm_policy = resolve_initial_dm_policy(
            &config.dm_policy,
            config.dm_policy_explicit,
            persisted_dm_policy.as_deref(),
        );
        if !is_known_dm_policy(&dm_policy) {
            log_invalid_dm_policy(&dm_policy);
        }

        channel_host::log(channel_host::LogLevel::Info, &startup_log_summary(&config));

        // Normalize relay URL (strip trailing slashes, /api suffix)
        let relay_url = normalize_relay_url(&config.relay_url);

        // Persist config for subsequent callbacks.
        // LunarWing passes {} as config_json so all values here are serde defaults.
        // The actual allow_from/dm_policy/group_policy will be loaded from the
        // ws_adapter's /api/config endpoint on the first poll.
        let _ = channel_host::workspace_write(RELAY_URL_PATH, &relay_url);
        let _ = channel_host::workspace_write(RELAY_PASSWORD_PATH, &config.relay_password);
        let _ = channel_host::workspace_write(CONNECTION_MODE_PATH, &config.connection_mode);
        let _ = channel_host::workspace_write(WS_ADAPTER_URL_PATH, &config.ws_adapter_url);
        let _ = channel_host::workspace_write(DM_POLICY_PATH, &dm_policy);
        let _ = channel_host::workspace_write(GROUP_POLICY_PATH, &config.group_policy);
        let _ = channel_host::workspace_write(
            MAX_CHUNK_LENGTH_PATH,
            &config.max_chunk_length.to_string(),
        );
        // debug_logging is the master switch and implies verbose_drops.
        let _ = channel_host::workspace_write(
            DEBUG_LOGGING_PATH,
            if config.debug_logging {
                "true"
            } else {
                "false"
            },
        );
        let _ = channel_host::workspace_write(
            VERBOSE_DROPS_PATH,
            if config.verbose_drops || config.debug_logging {
                "true"
            } else {
                "false"
            },
        );

        let networks_json =
            serde_json::to_string(&config.networks).unwrap_or_else(|_| "[]".to_string());
        let _ = channel_host::workspace_write(NETWORKS_PATH, &networks_json);

        let exclude_json =
            serde_json::to_string(&config.exclude_networks).unwrap_or_else(|_| "[]".to_string());
        let _ = channel_host::workspace_write(EXCLUDE_NETWORKS_PATH, &exclude_json);

        let allow_from_json =
            serde_json::to_string(&config.allow_from).unwrap_or_else(|_| "[]".to_string());
        let _ = channel_host::workspace_write(ALLOW_FROM_PATH, &allow_from_json);

        if let Some(filter) = &config.buffer_filter {
            let _ = channel_host::workspace_write(BUFFER_FILTER_PATH, filter);
        }

        // Validate relay connectivity
        match check_relay_health(&relay_url, &config.relay_password) {
            Ok(version_info) => {
                channel_host::log(
                    channel_host::LogLevel::Info,
                    &format!(
                        "Connected to WeeChat {} (API v{})",
                        version_info.0, version_info.1
                    ),
                );
            }
            Err(e) => {
                channel_host::log(
                    channel_host::LogLevel::Warn,
                    &format!("Relay not reachable (will retry on poll): {}", e),
                );
            }
        }

        // Determine poll URL — use adapter if running so seed_watermarks respects ?limit=1.
        // WeeChat direct ignores limit and returns all lines (potentially large).
        let poll_url = resolve_poll_url(
            &config.connection_mode,
            &relay_url,
            &config.ws_adapter_url,
            &config.relay_password,
        );

        // Initialize buffer list and watermarks
        if let Ok(buffers) = fetch_buffer_list(&poll_url, &config.relay_password) {
            let irc_buffers = filter_irc_buffers(&buffers);
            channel_host::log(
                channel_host::LogLevel::Info,
                &format!("Found {} IRC buffers", irc_buffers.len()),
            );

            // Save buffer list
            if let Ok(json) = serde_json::to_string(&irc_buffers) {
                let _ = channel_host::workspace_write(BUFFER_LIST_PATH, &json);
            }

            // Seed watermarks via poll_url so ?limit=1 is respected
            seed_watermarks(&poll_url, &config.relay_password, &irc_buffers);
        }

        // Choose ingestion path: long-poll (/api/wait) when the adapter supports
        // it (near real-time), else per-buffer polling. Seeds the event cursor so
        // buffered history isn't replayed.
        detect_and_seed_ingest_mode(
            &config.connection_mode,
            &config.ws_adapter_url,
            &config.relay_password,
        );

        // In websocket/auto mode the adapter buffers messages, so we poll it
        // frequently to drain the queue. HTTP mode polls WeeChat directly.
        // All modes use the same interval — the adapter just responds faster.
        let interval_ms = (config.poll_interval_seconds.max(3) * 1000).max(3000);

        channel_host::log(
            channel_host::LogLevel::Info,
            &format!("Polling interval: {}ms", interval_ms),
        );

        Ok(ChannelConfig {
            display_name: "WeeChat Relay".to_string(),
            http_endpoints: vec![], // No inbound webhooks needed
            poll: Some(PollConfig {
                interval_ms,
                enabled: true,
            }),
        })
    }

    /// No-op: WeeChat doesn't receive inbound webhooks.
    fn on_http_request(_req: IncomingHttpRequest) -> OutgoingHttpResponse {
        json_response(
            404,
            serde_json::json!({"error": "WeeChat channel does not accept webhooks"}),
        )
    }

    /// Poll for new IRC messages and emit them to the agent.
    ///
    /// In "auto" mode: tries the WebSocket adapter first, falls back to direct
    /// HTTP polling if the adapter is not reachable.
    /// In "websocket" mode: always uses the adapter (logs warning if unavailable).
    /// In "http" mode: polls WeeChat relay directly (classic behavior).
    fn on_poll() {
        let relay_url =
            channel_host::workspace_read(RELAY_URL_PATH).unwrap_or_else(default_relay_url);
        let relay_password = channel_host::workspace_read(RELAY_PASSWORD_PATH).unwrap_or_default();
        let connection_mode = channel_host::workspace_read(CONNECTION_MODE_PATH)
            .unwrap_or_else(default_connection_mode);
        let adapter_url = channel_host::workspace_read(WS_ADAPTER_URL_PATH)
            .unwrap_or_else(default_ws_adapter_url);

        // Long-poll mode (adapter supports /api/wait) gives near-real-time
        // delivery; otherwise fall back to per-buffer polling.
        if channel_host::workspace_read(INGEST_MODE_PATH).as_deref() == Some("longpoll") {
            do_longpoll(&adapter_url, &relay_password);
        } else {
            let poll_url =
                resolve_poll_url(&connection_mode, &relay_url, &adapter_url, &relay_password);
            do_poll(&poll_url, &relay_url, &relay_password);
        }
    }

    /// Deliver the agent's response back to IRC via WeeChat relay.
    fn on_respond(response: AgentResponse) -> Result<(), String> {
        debug_log(&format!(
            "on_respond metadata_json={}",
            response.metadata_json
        ));
        let metadata: WeechatMessageMetadata = serde_json::from_str(&response.metadata_json)
            .map_err(|e| format!("Failed to parse metadata: {}", e))?;

        let relay_url =
            channel_host::workspace_read(RELAY_URL_PATH).unwrap_or_else(default_relay_url);
        let relay_password = channel_host::workspace_read(RELAY_PASSWORD_PATH).unwrap_or_default();

        let max_chunk = channel_host::workspace_read(MAX_CHUNK_LENGTH_PATH)
            .and_then(|s| s.parse::<usize>().ok())
            .unwrap_or(420);

        // Split response into IRC-friendly chunks, one input call per source
        // line: WeeChat truncates non-multiline buffer input at the first
        // newline, so embedded '\n' would silently drop the rest of the text.
        let chunks: Vec<String> = outbound_lines(&response.content)
            .iter()
            .flat_map(|line| split_message(line, max_chunk))
            .collect();

        let report = deliver_chunk_batch(&metadata.buffer, &chunks, |chunk| {
            if metadata.is_dm {
                send_dm(
                    &relay_url,
                    &relay_password,
                    &metadata.buffer,
                    &metadata.network,
                    &metadata.target,
                    chunk,
                )
            } else {
                send_message(&relay_url, &relay_password, &metadata.buffer, chunk)
            }
        });

        channel_host::log(
            channel_host::LogLevel::Debug,
            &format!(
                "Sent {} of {} chunk(s) to '{}' ({} chars total)",
                report.delivered,
                report.total,
                metadata.buffer,
                response.content.len(),
            ),
        );

        // Partial delivery is reported, never replayed: re-sending the accepted
        // chunks would duplicate them in the buffer.
        if report.delivered > 0 {
            if !report.failures.is_empty() {
                channel_host::log(
                    channel_host::LogLevel::Warn,
                    &format!(
                        "Partially delivered response to '{}': {} of {} chunk(s) sent; {} failed at positions [{}]; categories: {}",
                        metadata.buffer,
                        report.delivered,
                        report.total,
                        report.failures.len(),
                        report.failure_positions(),
                        report.category_counts(),
                    ),
                );
            }
            Ok(())
        } else {
            Err(report.error_message(&metadata.buffer))
        }
    }

    /// Forward actionable status updates to IRC.
    fn on_status(update: StatusUpdate) {
        match update.status {
            status if is_actionable_irc_status(status) => {
                let message = update.message.trim();
                if message.is_empty() {
                    return;
                }

                let metadata: WeechatMessageMetadata =
                    match serde_json::from_str(&update.metadata_json) {
                        Ok(m) => m,
                        Err(_) => return,
                    };

                // Suppress auth-status delivery in group buffers. These
                // messages can carry setup instructions and OAuth URLs that
                // must not leak into shared channels. Approval prompts and
                // job-started notices are unaffected and remain allowed in
                // groups. Do not log the auth URL itself.
                if should_suppress_auth_status(update.status, metadata.is_dm) {
                    channel_host::log(
                        channel_host::LogLevel::Debug,
                        &auth_status_suppression_log(update.status, &metadata.buffer),
                    );
                    return;
                }
                if should_suppress_external_waiting(update.status, metadata.is_dm) {
                    channel_host::log(
                        channel_host::LogLevel::Debug,
                        &format!(
                            "Suppressing external-waiting status in group buffer '{}'",
                            metadata.buffer
                        ),
                    );
                    return;
                }

                let relay_url =
                    channel_host::workspace_read(RELAY_URL_PATH).unwrap_or_else(default_relay_url);
                let relay_password =
                    channel_host::workspace_read(RELAY_PASSWORD_PATH).unwrap_or_default();

                // Flatten to a single IRC-safe line before truncation: an
                // embedded newline would make WeeChat drop everything after
                // the first line of this status.
                let flattened = outbound_lines(message).join(" ");
                if flattened.is_empty() {
                    return;
                }
                let truncated = truncate_for_status(&flattened);

                let status_text = format!("[status] {}", truncated);

                let send_result = if metadata.is_dm {
                    send_dm(
                        &relay_url,
                        &relay_password,
                        &metadata.buffer,
                        &metadata.network,
                        &metadata.target,
                        &status_text,
                    )
                } else {
                    send_message(&relay_url, &relay_password, &metadata.buffer, &status_text)
                };
                if let Err(e) = send_result {
                    channel_host::log(
                        channel_host::LogLevel::Debug,
                        &format!("Failed to send status to '{}': {}", metadata.buffer, e),
                    );
                }
            }
            _ => {}
        }
    }

    fn on_shutdown() {
        channel_host::log(
            channel_host::LogLevel::Info,
            "WeeChat Relay channel shutting down",
        );
    }
}

// ============================================================================
// Drop Logging
// ============================================================================

fn drop_log(verbose: bool, reason: &str) {
    if verbose {
        channel_host::log(channel_host::LogLevel::Warn, &format!("[drop] {}", reason));
    }
}

/// Returns true when verbose per-poll diagnostic logging is enabled.
///
/// Controlled by the `debug_logging` config flag (persisted to
/// `DEBUG_LOGGING_PATH`). Off by default so normal operation stays quiet.
fn debug_logging_enabled() -> bool {
    channel_host::workspace_read(DEBUG_LOGGING_PATH)
        .map(|s| s == "true")
        .unwrap_or(false)
}

/// Emit an Info-level diagnostic log only when `debug_logging` is enabled.
fn debug_log(message: &str) {
    if debug_logging_enabled() {
        channel_host::log(channel_host::LogLevel::Info, message);
    }
}

// ============================================================================
// Poll URL Resolution
// ============================================================================

/// Determine which URL to use for polling based on connection mode.
///
/// - "http": always relay_url (direct WeeChat HTTP polling)
/// - "websocket": always adapter_url (adapter must be running)
/// - "auto": probe adapter; use it if healthy, else fall back to relay_url
fn resolve_poll_url(mode: &str, relay_url: &str, adapter_url: &str, password: &str) -> String {
    match mode {
        "http" => relay_url.to_string(),
        "websocket" => {
            if adapter_url.is_empty() {
                channel_host::log(
                    channel_host::LogLevel::Warn,
                    "connection_mode=websocket but ws_adapter_url is empty; falling back to HTTP polling",
                );
                relay_url.to_string()
            } else {
                if !is_adapter_healthy(adapter_url, password) {
                    channel_host::log(
                        channel_host::LogLevel::Warn,
                        "WebSocket adapter is not reachable (mode=websocket, no fallback)",
                    );
                }
                adapter_url.to_string()
            }
        }
        _ => {
            // "auto": try adapter, fall back silently to HTTP polling
            if !adapter_url.is_empty() && is_adapter_healthy(adapter_url, password) {
                channel_host::log(
                    channel_host::LogLevel::Debug,
                    "auto mode: adapter healthy, using it",
                );
                adapter_url.to_string()
            } else {
                channel_host::log(
                    channel_host::LogLevel::Debug,
                    "auto mode: adapter health check failed, using relay_url directly",
                );
                relay_url.to_string()
            }
        }
    }
}

/// Quick health check against the adapter's /api/version endpoint.
fn is_adapter_healthy(adapter_url: &str, password: &str) -> bool {
    let url = format!("{}/api/version", adapter_url);
    // Local adapter: keep this short so a hung adapter can't add seconds to
    // every poll cycle (the probe runs on each poll in auto/websocket mode).
    http_get(&url, password, 1_500)
        .map(|r| r.status == 200)
        .unwrap_or(false)
}

// ============================================================================
// Polling Implementation
// ============================================================================

/// Poll poll_url for new lines across all IRC buffers and emit them to the agent.
///
/// poll_url is either the WeeChat relay URL (HTTP mode) or the ws_adapter URL
/// (websocket/auto mode). In both cases the HTTP API shape is identical.
/// relay_url is always used for sending responses (POST /api/input).
/// Refresh dm/group/allow_from/networks policy from the adapter's /api/config.
/// Shared by the per-buffer poll path and the long-poll path.
fn refresh_policy_config() {
    let adapter_url =
        channel_host::workspace_read(WS_ADAPTER_URL_PATH).unwrap_or_else(default_ws_adapter_url);
    let cfg_url = format!("{}/api/config", normalize_relay_url(&adapter_url));
    if let Ok(resp) = http_get(&cfg_url, "", 2_000) {
        if resp.status == 200 {
            if let Ok(cfg) = serde_json::from_slice::<serde_json::Value>(&resp.body) {
                if let Some(v) = cfg["dm_policy"].as_str() {
                    if !is_known_dm_policy(v) {
                        log_invalid_dm_policy(v);
                    }
                    let _ = channel_host::workspace_write(DM_POLICY_PATH, v);
                }
                if let Some(v) = cfg["group_policy"].as_str() {
                    let _ = channel_host::workspace_write(GROUP_POLICY_PATH, v);
                }
                if let Some(arr) = cfg["allow_from"].as_array() {
                    if let Ok(json) = serde_json::to_string(arr) {
                        let _ = channel_host::workspace_write(ALLOW_FROM_PATH, &json);
                    }
                }
                if let Some(arr) = cfg["networks"].as_array() {
                    if let Ok(json) = serde_json::to_string(arr) {
                        let _ = channel_host::workspace_write(NETWORKS_PATH, &json);
                    }
                }
                debug_log(&format!(
                    "Loaded config from adapter: dm_policy={:?} group_policy={:?} allow_from={:?}",
                    cfg["dm_policy"], cfg["group_policy"], cfg["allow_from"]
                ));
            }
        }
    }
}

fn do_poll(poll_url: &str, relay_url: &str, relay_password: &str) {
    // Pick up dm/group/allow_from/networks changes from the adapter each poll.
    refresh_policy_config();

    // Load buffer list
    let buffers: Vec<BufferInfo> = channel_host::workspace_read(BUFFER_LIST_PATH)
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default();

    if buffers.is_empty() {
        channel_host::log(
            channel_host::LogLevel::Warn,
            "poll: buffer list empty, refreshing",
        );
        // Try to refresh buffer list
        match fetch_buffer_list(poll_url, relay_password) {
            Ok(new_buffers) => {
                debug_log(&format!(
                    "Fetched {} total buffers: {:?}",
                    new_buffers.len(),
                    new_buffers
                        .iter()
                        .filter_map(|b| b.full_name.as_deref())
                        .collect::<Vec<_>>()
                ));
                let irc_buffers = filter_irc_buffers(&new_buffers);
                debug_log(&format!("Filtered to {} IRC buffers", irc_buffers.len()));
                if !irc_buffers.is_empty() {
                    if let Ok(json) = serde_json::to_string(&irc_buffers) {
                        let _ = channel_host::workspace_write(BUFFER_LIST_PATH, &json);
                    }
                }
            }
            Err(e) => {
                channel_host::log(
                    channel_host::LogLevel::Warn,
                    &format!("Failed to fetch buffer list: {}", e),
                );
            }
        }
        return;
    }

    channel_host::log(
        channel_host::LogLevel::Debug,
        &format!("Polling {} buffers", buffers.len()),
    );

    // Load watermarks (line-ID based)
    let mut last_seen_ids: HashMap<String, i64> = channel_host::workspace_read(LAST_SEEN_IDS_PATH)
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default();

    let mut updated = false;

    // Poll each buffer
    for buffer in &buffers {
        if let Some(full_name) = &buffer.full_name {
            // Track whether this buffer has been seen before. On first sighting we
            // normally seed the watermark WITHOUT emitting, to avoid replaying
            // history (e.g. channel backlog loaded on join). A DM/query buffer is
            // the exception: it is created BY its first incoming message, so there
            // is no history to replay — emit it, otherwise the first DM of a new
            // conversation is silently swallowed.
            let first_time = !last_seen_ids.contains_key(full_name);
            let dm_buffer = is_dm_buffer(full_name);

            match poll_buffer(poll_url, relay_password, full_name, &last_seen_ids) {
                Ok(new_lines) => {
                    if !new_lines.is_empty() {
                        let note = if !first_time {
                            ""
                        } else if dm_buffer {
                            " (new DM buffer: emitting first batch)"
                        } else {
                            " (new channel buffer: seeding watermark, not emitting)"
                        };
                        debug_log(&format!(
                            "Buffer {}: {} new lines{}",
                            full_name,
                            new_lines.len(),
                            note
                        ));
                    }
                    for (line, line_id) in new_lines {
                        // Update watermark always
                        if line_id > *last_seen_ids.get(full_name).unwrap_or(&-1) {
                            last_seen_ids.insert(full_name.clone(), line_id);
                            updated = true;
                        }
                        // Emit on subsequent polls; on first sighting emit only for
                        // DM/query buffers (created by the incoming message, so no
                        // history to replay). Channel buffers may load join backlog,
                        // so keep seeding those without emitting.
                        if !first_time || dm_buffer {
                            handle_inbound_line(full_name, &line);
                        }
                    }
                }
                Err(e) => {
                    channel_host::log(
                        channel_host::LogLevel::Warn,
                        &format!("Failed to poll {}: {}", full_name, e),
                    );
                }
            }
        }
    }

    // Save updated watermarks
    if updated {
        if let Ok(json) = serde_json::to_string(&last_seen_ids) {
            let _ = channel_host::workspace_write(LAST_SEEN_IDS_PATH, &json);
        }
    }

    // Periodically refresh buffer list (every 30 polls = ~90s at 3s interval)
    let poll_count = channel_host::workspace_read("state/poll_count")
        .and_then(|s| s.parse::<u64>().ok())
        .unwrap_or(0)
        .wrapping_add(1);
    let _ = channel_host::workspace_write("state/poll_count", &poll_count.to_string());
    if poll_count.is_multiple_of(30) {
        if let Ok(new_buffers) = fetch_buffer_list(poll_url, relay_password) {
            let irc_buffers = filter_irc_buffers(&new_buffers);
            if let Ok(json) = serde_json::to_string(&irc_buffers) {
                let _ = channel_host::workspace_write(BUFFER_LIST_PATH, &json);
            }
        }
    }

    // Suppress unused variable warning — relay_url is used by on_respond, not here
    let _ = relay_url;
}

/// Poll a single buffer for new lines.
/// Parse a WeeChat line JSON object into LineInfo. Shared by the per-buffer
/// poll path and the long-poll path.
fn line_from_value(v: &serde_json::Value) -> LineInfo {
    LineInfo {
        id: v["id"].as_i64(),
        date: v["date"].as_str().map(String::from),
        date_printed: v["date_printed"].as_str().map(String::from),
        tags: v["tags"].as_array().map(|a| {
            a.iter()
                .filter_map(|t| t.as_str().map(String::from))
                .collect()
        }),
        prefix: v["prefix"].as_str().map(String::from),
        message: v["message"].as_str().map(String::from),
    }
}

/// Parse an /api/wait response body into `(cursor, [(full_name, line)])`.
/// Returns `None` if the body isn't a valid response (e.g. missing `cursor`) so
/// the caller can fall back to per-buffer polling.
fn parse_wait_response(body: &[u8]) -> Option<(i64, Vec<(String, LineInfo)>)> {
    let v: serde_json::Value = serde_json::from_slice(body).ok()?;
    let cursor = v["cursor"].as_i64()?;
    let mut events = Vec::new();
    if let Some(arr) = v["events"].as_array() {
        for ev in arr {
            let full_name = ev["full_name"].as_str().unwrap_or("");
            if full_name.is_empty() {
                continue;
            }
            events.push((full_name.to_string(), line_from_value(&ev["line"])));
        }
    }
    Some((cursor, events))
}

/// Long-poll the adapter's /api/wait for new lines across all buffers and emit
/// them via handle_inbound_line. Near-real-time delivery; used when the adapter
/// advertises support (see detect_and_seed_ingest_mode). Falls back to
/// per-buffer polling if /api/wait turns out to be unavailable.
///
/// Also updates per-buffer `last_seen_ids` watermarks so that if the adapter
/// restarts, the cursor resets, or the poll path falls back to per-buffer
/// polling, already-seen events are not re-emitted as duplicate messages.
fn do_longpoll(adapter_url: &str, relay_password: &str) {
    // Pick up dm/group/allow_from/networks changes (cheap, ~once per wait).
    refresh_policy_config();

    let cursor: i64 = channel_host::workspace_read(EVENT_CURSOR_PATH)
        .and_then(|s| s.parse().ok())
        .unwrap_or(0);
    let base = normalize_relay_url(adapter_url);
    let url = format!(
        "{}/api/wait?cursor={}&timeout={}",
        base, cursor, WAIT_TIMEOUT_SECS
    );

    // Load current per-buffer watermarks so long-poll can keep them in sync.
    let mut last_seen_ids: HashMap<String, i64> = channel_host::workspace_read(LAST_SEEN_IDS_PATH)
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default();

    // For drop_log when a duplicate line is detected (only active in debug).
    let verbose = channel_host::workspace_read(VERBOSE_DROPS_PATH)
        .map(|s| s == "true")
        .unwrap_or(false);

    match http_get(&url, relay_password, WAIT_HTTP_TIMEOUT_MS) {
        Ok(resp) if resp.status == 200 => match parse_wait_response(&resp.body) {
            Some((new_cursor, events)) => {
                if !events.is_empty() {
                    debug_log(&format!("/api/wait: {} new event(s)", events.len()));
                }
                let mut watermarks_updated = false;
                for (full_name, line) in &events {
                    // In-memory dedup within this long-poll tick: skip events
                    // the adapter may have re-sent (e.g. after partial restart
                    // that replays the cursor window). Already-seen lines are
                    // filtered before handle_inbound_line so the agent never
                    // sees them.
                    let line_id = line.id.unwrap_or(-1);
                    {
                        let current = last_seen_ids.get(full_name).copied().unwrap_or(-1);
                        if line_id <= current {
                            drop_log(
                                verbose,
                                &format!(
                                    "longpoll: skipping already-seen line id {} (watermark {}) in {}",
                                    line_id, current, full_name
                                ),
                            );
                            continue;
                        }
                    }
                    handle_inbound_line(full_name, line);
                    // Track per-buffer watermark so poll-path dedup works
                    // if long-poll falls back or the adapter resets.
                    if line_id > -1 {
                        last_seen_ids.insert(full_name.clone(), line_id);
                        watermarks_updated = true;
                    }
                }
                if watermarks_updated {
                    if let Ok(json) = serde_json::to_string(&last_seen_ids) {
                        let _ = channel_host::workspace_write(LAST_SEEN_IDS_PATH, &json);
                    }
                }
                let _ = channel_host::workspace_write(EVENT_CURSOR_PATH, &new_cursor.to_string());
            }
            None => {
                channel_host::log(
                    channel_host::LogLevel::Warn,
                    "/api/wait: unparseable response; falling back to polling",
                );
                let _ = channel_host::workspace_write(INGEST_MODE_PATH, "poll");
            }
        },
        Ok(resp) if resp.status == 404 => {
            channel_host::log(
                channel_host::LogLevel::Warn,
                "/api/wait not found; falling back to per-buffer polling",
            );
            let _ = channel_host::workspace_write(INGEST_MODE_PATH, "poll");
        }
        Ok(resp) if resp.status == 401 => {
            // The host pauses polling and reports the credential error once.
        }
        Ok(resp) => {
            channel_host::log(
                channel_host::LogLevel::Warn,
                &format!("/api/wait: HTTP {}", resp.status),
            );
        }
        Err(e) => {
            channel_host::log(
                channel_host::LogLevel::Warn,
                &format!("/api/wait request failed: {}", e),
            );
        }
    }
}

/// Probe the adapter's /api/health for long-poll support. If it advertises an
/// `event_cursor`, switch to long-poll mode and seed the cursor to the current
/// value (so buffered history isn't replayed). Otherwise use per-buffer polling.
fn detect_and_seed_ingest_mode(mode: &str, adapter_url: &str, password: &str) {
    if mode == "http" || adapter_url.is_empty() {
        let _ = channel_host::workspace_write(INGEST_MODE_PATH, "poll");
        return;
    }
    let url = format!("{}/api/health", normalize_relay_url(adapter_url));
    if let Ok(resp) = http_get(&url, password, 3_000) {
        if resp.status == 200 {
            if let Ok(v) = serde_json::from_slice::<serde_json::Value>(&resp.body) {
                if let Some(cursor) = v["event_cursor"].as_i64() {
                    let _ = channel_host::workspace_write(INGEST_MODE_PATH, "longpoll");
                    let _ = channel_host::workspace_write(EVENT_CURSOR_PATH, &cursor.to_string());
                    channel_host::log(
                        channel_host::LogLevel::Info,
                        &format!("WeeChat ingest mode: longpoll (seeded cursor {})", cursor),
                    );
                    return;
                }
            }
        }
    }
    let _ = channel_host::workspace_write(INGEST_MODE_PATH, "poll");
    channel_host::log(
        channel_host::LogLevel::Info,
        "WeeChat ingest mode: poll (adapter has no /api/wait)",
    );
}

fn poll_buffer(
    relay_url: &str,
    relay_password: &str,
    buffer_name: &str,
    last_seen_ids: &HashMap<String, i64>,
) -> Result<Vec<(LineInfo, i64)>, String> {
    let encoded_name = encode_buffer_name(buffer_name);
    let url = format!("{}/api/buffers/{}/lines?limit=10", relay_url, encoded_name);

    // Per-buffer fetch against the local adapter; tight timeout so one slow
    // buffer can't push the whole poll cycle toward the 30s callback timeout.
    let response = http_get(&url, relay_password, 2_000)?;

    if response.status != 200 {
        return Err(format!("HTTP {}", response.status));
    }

    // Response is a bare JSON array of line objects
    let line_values: Vec<serde_json::Value> =
        serde_json::from_slice(&response.body).unwrap_or_default();
    let lines: Vec<LineInfo> = line_values.iter().map(line_from_value).collect();

    if lines.is_empty() {
        return Ok(vec![]);
    }

    let verbose = channel_host::workspace_read(VERBOSE_DROPS_PATH)
        .map(|s| s == "true")
        .unwrap_or(false);

    let last_seen_id = last_seen_ids.get(buffer_name).copied().unwrap_or(-1);
    let mut new_lines = Vec::new();

    // Process chronologically (reverse API order which is newest-first)
    for line in lines.into_iter().rev() {
        let line_id = line.id.unwrap_or(-1);

        // Skip already-seen lines by ID
        if line_id <= last_seen_id {
            drop_log(
                verbose,
                &format!(
                    "line skipped (id watermark): id {} <= last_seen {} in {}",
                    line_id, last_seen_id, buffer_name
                ),
            );
            continue;
        }

        // Filter for PRIVMSG only
        if let Some(tags) = &line.tags {
            if !tags.iter().any(|t| t == "irc_privmsg") {
                drop_log(
                    verbose,
                    &format!(
                        "line skipped (not irc_privmsg): tags={:?} in {}",
                        tags, buffer_name
                    ),
                );
                continue;
            }
            if tags.iter().any(|t| t == "self_msg" || t == "no_log") {
                drop_log(
                    verbose,
                    &format!("line skipped (self_msg or no_log) in {}", buffer_name),
                );
                continue;
            }
        }

        new_lines.push((line, line_id));
    }

    Ok(new_lines)
}

// ============================================================================
// Inbound Message Handling
// ============================================================================

/// Whether `network` passes the networks allowlist.
///
/// An empty list means "allow all" (the documented convention). The literal
/// entries `"all"` and `"*"` are also treated as wildcards meaning every
/// network, so an operator who sets `networks=all` (a very natural way to say
/// "all networks") gets the obvious behavior instead of every message being
/// dropped because `"all"` matched no real network name.
fn network_allowed(networks: &[String], network: &str) -> bool {
    networks.is_empty()
        || networks.iter().any(|n| n == "all" || n == "*")
        || networks.iter().any(|n| n == network)
}

/// Whether an IRC `target` (the part after `irc.<network>.`) is a DM/query
/// rather than a channel, based on the RFC 2811 channel prefixes.
fn is_dm_target(target: &str) -> bool {
    !target.starts_with(['#', '&', '!', '+'])
}

/// Whether a buffer `full_name` (`irc.<network>.<target>`) is a DM/query buffer.
/// Non-IRC or malformed names are treated as non-DM (conservative).
fn is_dm_buffer(full_name: &str) -> bool {
    let parts: Vec<&str> = full_name.split('.').collect();
    if parts.len() < 3 || parts[0] != "irc" {
        return false;
    }
    is_dm_target(&parts[2..].join("."))
}

/// Whether a status update must be suppressed before any relay send or
/// URL-bearing log emission because it carries auth secrets into a group
/// buffer. `AuthRequired` and `AuthCompleted` carry setup instructions and
/// OAuth URLs that must never leak into shared channels. Approval prompts
/// and job-started notices remain deliverable to groups.
///
/// Pure (no host bindings) so it can be unit-tested without WASM.
fn should_suppress_auth_status(status: StatusType, is_dm: bool) -> bool {
    if is_dm {
        return false;
    }
    matches!(status, StatusType::AuthRequired | StatusType::AuthCompleted)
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

fn should_suppress_external_waiting(status: StatusType, is_dm: bool) -> bool {
    !is_dm && matches!(status, StatusType::ExternalWaiting)
}

/// Safe debug log line emitted when a group auth status is suppressed.
/// Contains only the status variant and buffer name — never the message
/// body, OAuth URL, or state token. Pure string format so it can be
/// asserted on in unit tests without host log capture.
fn auth_status_suppression_log(status: StatusType, buffer: &str) -> String {
    let label = match status {
        StatusType::AuthRequired => "auth-required",
        StatusType::AuthCompleted => "auth-completed",
        _ => "auth",
    };
    format!("Suppressing {label} status in group buffer '{buffer}'")
}

/// Whether a line's tags permit ingestion. The line must be a real PRIVMSG and
/// must not be our own (`self_msg`) or a `no_log` line. Lines with no tags are
/// permitted (lenient — matches historical poll behavior). Centralized so the
/// poll and long-poll paths filter identically; a self_msg slipping through to
/// the agent is a mirror loop.
fn tags_allow_ingest(tags: Option<&Vec<String>>) -> bool {
    match tags {
        Some(tags) => {
            tags.iter().any(|t| t == "irc_privmsg")
                && !tags.iter().any(|t| t == "self_msg" || t == "no_log")
        }
        None => true,
    }
}

/// Process a single inbound IRC line and emit to agent if policy allows.
fn handle_inbound_line(buffer_name: &str, line: &LineInfo) {
    let verbose = channel_host::workspace_read(VERBOSE_DROPS_PATH)
        .map(|s| s == "true")
        .unwrap_or(false);

    // Tag filter — MUST run on every path. poll_buffer also applies this, but
    // do_longpoll feeds events here directly, so this is the single choke point
    // that protects both. A self_msg reaching the agent is a mirror loop (it
    // answers its own replies, which arrive as new lines, forever).
    if !tags_allow_ingest(line.tags.as_ref()) {
        drop_log(
            verbose,
            &format!(
                "line dropped (tag filter: not irc_privmsg, or self_msg/no_log): {}",
                buffer_name
            ),
        );
        return;
    }

    // Parse buffer name: irc.<network>.<target>
    let parts: Vec<&str> = buffer_name.split('.').collect();
    if parts.len() < 3 || parts[0] != "irc" {
        drop_log(
            verbose,
            &format!("line dropped (invalid buffer name format): {}", buffer_name),
        );
        return;
    }

    let network = parts[1];
    let target = parts[2..].join(".");

    // Check network filters
    let networks: Vec<String> = channel_host::workspace_read(NETWORKS_PATH)
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default();

    if !network_allowed(&networks, network) {
        drop_log(
            verbose,
            &format!(
                "line dropped (network not in allowlist): network={}, allowed={:?}",
                network, networks
            ),
        );
        return;
    }

    let exclude_networks: Vec<String> = channel_host::workspace_read(EXCLUDE_NETWORKS_PATH)
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default();

    if exclude_networks.iter().any(|n| n == network) {
        drop_log(
            verbose,
            &format!("line dropped (network excluded): network={}", network),
        );
        return;
    }

    // Extract message details
    let tags = line.tags.as_deref().unwrap_or(&[]);

    let nick = extract_nick_from_tags(tags)
        .or(line.prefix.as_deref())
        .unwrap_or("unknown");

    let host = extract_host_from_tags(tags).unwrap_or("");
    let hostmask = if !host.is_empty() {
        format!("{}!{}", nick, host)
    } else {
        nick.to_string()
    };
    let identity = weechat_sender_identity(network, nick, tags);

    let message = line.message.as_deref().unwrap_or("");
    let text = strip_irc_formatting(message);

    if text.trim().is_empty() {
        drop_log(
            verbose,
            &format!(
                "line dropped (empty message after formatting strip): {}",
                buffer_name
            ),
        );
        return;
    }

    let is_dm = is_dm_target(&target);

    // Apply DM/group policy
    if is_dm {
        let dm_policy =
            channel_host::workspace_read(DM_POLICY_PATH).unwrap_or_else(default_dm_policy);

        if !check_sender_allowed(nick, &hostmask, &identity, &dm_policy) {
            drop_log(
                verbose,
                &format!(
                    "line held (sender not allowed, triggering pairing): nick={}",
                    nick
                ),
            );
            handle_pairing_request(buffer_name, nick, &identity.principal);
            return;
        }
    } else {
        let group_policy = channel_host::workspace_read(GROUP_POLICY_PATH)
            .unwrap_or_else(|| "allowlist".to_string());

        if group_policy == "deny" {
            drop_log(
                verbose,
                &format!("line dropped (group policy=deny): {}", buffer_name),
            );
            return;
        }

        let allow_from: Vec<String> = channel_host::workspace_read(ALLOW_FROM_PATH)
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default();

        if group_policy == "allowlist"
            && !check_sender_allowed(nick, &hostmask, &identity, "allowlist")
        {
            drop_log(
                verbose,
                &format!(
                    "line dropped (group allowlist): nick={} not in {:?}",
                    nick, allow_from
                ),
            );
            channel_host::log(
                channel_host::LogLevel::Debug,
                &format!(
                    "Dropping group message from '{}' in {} (not in allowlist)",
                    nick, buffer_name
                ),
            );
            return;
        }
    }

    // Emit to agent
    let metadata = emitted_metadata(buffer_name, network, &target, nick, is_dm, &identity);

    let metadata_json = serde_json::to_string(&metadata).unwrap_or_else(|_| "{}".to_string());

    let user_id = identity.principal.clone();
    let thread_id = if is_dm {
        format!("weechat:dm:v2:{}", identity.principal)
    } else {
        format!("weechat:group:{}:{}", network, target)
    };

    channel_host::emit_message(&EmittedMessage {
        user_id,
        user_name: Some(nick.to_string()),
        content: text,
        thread_id: Some(thread_id),
        metadata_json,
        attachments: vec![],
    });

    channel_host::log(
        channel_host::LogLevel::Debug,
        &format!(
            "Emitted message from '{}' in {} ({} chars)",
            nick,
            buffer_name,
            message.len()
        ),
    );
}

/// Check if sender is allowed based on policy.
///
/// Unknown policy strings fail closed (reject the sender) rather than
/// defaulting to `open`, so a typo or stale config never grants unintended
/// access.
fn check_sender_allowed(
    nick: &str,
    hostmask: &str,
    identity: &WeechatSenderIdentity,
    policy: &str,
) -> bool {
    if policy == "open" {
        return true;
    }
    if !is_known_dm_policy(policy) {
        log_invalid_dm_policy(policy);
        return false;
    }

    let pairing_allowed = channel_host::pairing_read_allow_from(CHANNEL_NAME).unwrap_or_default();
    let allow_from = if policy == "allowlist" {
        channel_host::workspace_read(ALLOW_FROM_PATH)
            .and_then(|value| serde_json::from_str(&value).ok())
            .unwrap_or_default()
    } else {
        Vec::new()
    };

    sender_allowed_by_policy(
        nick,
        hostmask,
        identity,
        policy,
        &allow_from,
        &pairing_allowed,
    )
    .unwrap_or(false)
}

/// Handle pairing request for unknown sender.
fn handle_pairing_request(buffer_name: &str, nick: &str, principal: &str) {
    pairing::request(buffer_name, nick, principal, |reply| {
        let relay_url =
            channel_host::workspace_read(RELAY_URL_PATH).unwrap_or_else(default_relay_url);
        let relay_password = channel_host::workspace_read(RELAY_PASSWORD_PATH).unwrap_or_default();
        // Extract network from buffer name (irc.<network>.<nick>).
        let network = buffer_name.split('.').nth(1).unwrap_or("");
        let result = if network.is_empty() {
            send_message(&relay_url, &relay_password, buffer_name, reply)
        } else {
            send_dm(
                &relay_url,
                &relay_password,
                buffer_name,
                network,
                nick,
                reply,
            )
        };
        if let Err(error) = &result {
            if error.failure == SendFailure::CredentialRejected {
                channel_host::log(
                    channel_host::LogLevel::Warn,
                    &format!(
                        "{} weechat relay rejected the configured credential while sending the pairing reply to '{}'; credential rotation required",
                        CREDENTIAL_REJECTED_HEALTH_PREFIX, buffer_name,
                    ),
                );
            }
        }
        result.map_err(|error| error.to_string())
    });
}

// ============================================================================
// WeeChat HTTP API Helpers
// ============================================================================

/// Check WeeChat relay health and version.
fn check_relay_health(relay_url: &str, relay_password: &str) -> Result<(String, String), String> {
    let url = format!("{}/api/version", relay_url);
    let response = http_get(&url, relay_password, 3_000)?;

    if response.status != 200 {
        return Err(format!("HTTP {}", response.status));
    }

    let version: VersionResponse =
        serde_json::from_slice(&response.body).map_err(|e| format!("parse error: {}", e))?;

    let weechat_version = version
        .weechat_version
        .unwrap_or_else(|| "unknown".to_string());
    let api_version = version
        .relay_api_version
        .unwrap_or_else(|| "unknown".to_string());

    Ok((weechat_version, api_version))
}

/// Fetch list of all buffers from WeeChat.
fn fetch_buffer_list(relay_url: &str, relay_password: &str) -> Result<Vec<BufferInfo>, String> {
    let url = format!("{}/api/buffers", relay_url);
    let response = http_get(&url, relay_password, 5_000)?;

    if response.status != 200 {
        return Err(format!("HTTP {}", response.status));
    }

    // WeeChat API v2 returns a bare array; parse via serde_json::Value for resilience
    let values: Vec<serde_json::Value> =
        serde_json::from_slice(&response.body).map_err(|e| format!("parse error: {}", e))?;
    let buffers = values
        .into_iter()
        .map(|v| {
            let id = v["id"].as_i64();
            let full_name = v["name"]
                .as_str()
                .or_else(|| v["full_name"].as_str())
                .map(String::from);
            let short_name = v["short_name"].as_str().map(String::from);
            BufferInfo {
                id,
                full_name,
                short_name,
            }
        })
        .collect();
    Ok(buffers)
}

/// Marker the host recognizes on a Warn/Error guest log line: the relay
/// rejected the credential this channel sends with. Kept in sync with
/// `SEND_AUTH_HEALTH_PREFIX` in `ic/src/channels/wasm/wrapper.rs`.
const CREDENTIAL_REJECTED_HEALTH_PREFIX: &str = "[health] credential-rejected:";

/// Why a single relay send failed.
///
/// Classified per chunk, before aggregation, so a mixed batch reports the
/// positions that actually failed and a permanently-wrong credential is never
/// reported as a transient relay outage (WI#1187).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SendFailure {
    /// The relay answered 401 with an invalid-password indication. Re-sending
    /// the same password cannot succeed; the credential has to be rotated.
    CredentialRejected,
    /// The relay answered 401 without a password indication (or 403, its
    /// documented insufficient-permissions code). Actionable, but not
    /// necessarily a password problem.
    AuthRejected,
    /// The target buffer does not exist; the DM fallback may still deliver.
    BufferNotFound,
    /// The relay answered with a server-side status (5xx) — transient.
    RelayUnavailable,
    /// Any other non-success status.
    Rejected,
    /// No HTTP answer at all (transport, timeout, serialization).
    Transport,
}

impl SendFailure {
    /// Stable, secret-free category name for diagnostics.
    fn category(self) -> &'static str {
        match self {
            Self::CredentialRejected => "credential_rejected",
            Self::AuthRejected => "auth_rejected",
            Self::BufferNotFound => "buffer_not_found",
            Self::RelayUnavailable => "relay_unavailable",
            Self::Rejected => "relay_rejected",
            Self::Transport => "transport",
        }
    }
}

/// Classify a relay response status. The response body is deliberately not
/// logged: it is relay-controlled and must stay out of diagnostics. A 401 is
/// only recognized as a password mismatch when the body carries the relay's
/// documented invalid-password condition (WI#1187 BBO-3); every other
/// authorization failure stays its own category so it is not diagnosed as a
/// password problem.
fn classify_status(status: u16, body: Option<&str>) -> SendFailure {
    match status {
        401 if body.is_some_and(indicates_invalid_password) => SendFailure::CredentialRejected,
        401 | 403 => SendFailure::AuthRejected,
        404 => SendFailure::BufferNotFound,
        500..=599 => SendFailure::RelayUnavailable,
        _ => SendFailure::Rejected,
    }
}

/// Whether a relay response body reports the documented invalid-password
/// condition. Only the condition is recognized here — the body itself is never
/// copied into a diagnostic.
fn indicates_invalid_password(body: &str) -> bool {
    let Ok(parsed) = serde_json::from_str::<serde_json::Value>(body) else {
        return false;
    };
    parsed
        .get("error")
        .and_then(|value| value.as_str())
        .is_some_and(|error| error.eq_ignore_ascii_case("invalid password"))
}

/// A classified send failure with a safe, body-free description.
#[derive(Debug, Clone, PartialEq, Eq)]
struct SendError {
    failure: SendFailure,
    /// Numeric relay status, kept for 5xx diagnostics (WI#1187 BBO-6).
    status: Option<u16>,
    detail: String,
}

impl SendError {
    fn from_status(status: u16) -> Self {
        Self::from_status_with_body(status, None)
    }

    fn from_status_with_body(status: u16, body: Option<&str>) -> Self {
        Self {
            failure: classify_status(status, body),
            status: if (500..=599).contains(&status) {
                Some(status)
            } else {
                None
            },
            detail: format!("HTTP {}", status),
        }
    }

    fn transport(detail: String) -> Self {
        Self {
            failure: SendFailure::Transport,
            status: None,
            detail,
        }
    }
}

impl std::fmt::Display for SendError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} ({})", self.failure.category(), self.detail)
    }
}

/// One failed chunk with its real 1-based position in the batch.
#[derive(Debug, Clone, PartialEq, Eq)]
struct ChunkFailure {
    position: usize,
    failure: SendFailure,
    /// Numeric 5xx status for a `relay_unavailable` failure, so an aggregate
    /// never loses the distinction between 500 and 503 (WI#1187 BBO-6).
    status: Option<u16>,
}

/// Aggregate outcome of one outbound batch.
#[derive(Debug, Clone, PartialEq, Eq)]
struct ChunkReport {
    total: usize,
    delivered: usize,
    failures: Vec<ChunkFailure>,
}

/// Fold per-chunk results into a report. Positions come from the chunk index,
/// not from a running success count, so a failure that follows another failure
/// is not reported at the wrong position.
fn aggregate_chunk_results(results: Vec<Result<(), SendError>>) -> ChunkReport {
    let total = results.len();
    let mut delivered = 0;
    let mut failures = Vec::new();
    for (index, result) in results.into_iter().enumerate() {
        match result {
            Ok(()) => delivered += 1,
            Err(error) => failures.push(ChunkFailure {
                position: index + 1,
                failure: error.failure,
                status: error.status,
            }),
        }
    }
    ChunkReport {
        total,
        delivered,
        failures,
    }
}

impl ChunkReport {
    fn credential_rejected(&self) -> bool {
        self.failures
            .iter()
            .any(|failure| failure.failure == SendFailure::CredentialRejected)
    }

    fn failure_positions(&self) -> String {
        self.failures
            .iter()
            .map(|failure| failure.position.to_string())
            .collect::<Vec<_>>()
            .join(", ")
    }

    /// Body-free per-position numeric status detail for 5xx failures, so an
    /// all-failed aggregate keeps telling 500 from 503 (WI#1187 BBO-6). No
    /// response body, no transport detail, and no non-5xx status is copied.
    fn failure_statuses(&self) -> String {
        self.failures
            .iter()
            .filter_map(|failure| {
                failure
                    .status
                    .map(|status| format!("chunk {}: HTTP {}", failure.position, status))
            })
            .collect::<Vec<_>>()
            .join(", ")
    }

    fn category_counts(&self) -> String {
        let mut counts: Vec<(&'static str, usize)> = Vec::new();
        for failure in &self.failures {
            match counts
                .iter_mut()
                .find(|(name, _)| *name == failure.failure.category())
            {
                Some((_, count)) => *count += 1,
                None => counts.push((failure.failure.category(), 1)),
            }
        }
        counts
            .into_iter()
            .map(|(name, count)| format!("{}={}", name, count))
            .collect::<Vec<_>>()
            .join(", ")
    }

    /// Host-visible health marker naming the failed positions without the
    /// relay body.
    fn health_line(&self, buffer: &str) -> String {
        format!(
            "{} weechat relay rejected the configured credential; {} of {} chunk(s) to '{}' failed at positions [{}]; categories: {}; credential rotation required",
            CREDENTIAL_REJECTED_HEALTH_PREFIX,
            self.failures.len(),
            self.total,
            buffer,
            self.failure_positions(),
            self.category_counts(),
        )
    }

    /// Error returned to the host when nothing was delivered.
    fn error_message(&self, buffer: &str) -> String {
        if self.failures.is_empty() {
            return format!("Failed to send any chunks to '{}'", buffer);
        }
        let statuses = self.failure_statuses();
        if statuses.is_empty() {
            format!(
                "Failed to send any chunks to '{}': {} of {} chunk(s) failed at positions [{}]; categories: {}",
                buffer,
                self.failures.len(),
                self.total,
                self.failure_positions(),
                self.category_counts(),
            )
        } else {
            // The numeric 5xx status rides along with its chunk position so a
            // failed broadcast keeps naming the real relay status without
            // copying any response body (WI#1187 BBO-6).
            format!(
                "Failed to send any chunks to '{}': {} of {} chunk(s) failed at positions [{}]; categories: {}; {}",
                buffer,
                self.failures.len(),
                self.total,
                self.failure_positions(),
                self.category_counts(),
                statuses,
            )
        }
    }
}

/// Send every chunk of one outbound batch, logging each failure at its real
/// position and marking the channel unhealthy when the relay rejects the
/// credential. Returns the aggregate report; the caller decides whether a
/// partially delivered batch is an error (it must not be replayed).
fn deliver_chunk_batch<F>(buffer: &str, chunks: &[String], mut send: F) -> ChunkReport
where
    F: FnMut(&str) -> Result<(), SendError>,
{
    let mut results = Vec::with_capacity(chunks.len());
    for (index, chunk) in chunks.iter().enumerate() {
        let result = send(chunk);
        if let Err(error) = &result {
            channel_host::log(
                channel_host::LogLevel::Warn,
                &format!(
                    "Failed to send chunk {} of {} to '{}': {}",
                    index + 1,
                    chunks.len(),
                    buffer,
                    error,
                ),
            );
        }
        results.push(result);
    }

    let report = aggregate_chunk_results(results);
    if report.credential_rejected() {
        channel_host::log(channel_host::LogLevel::Warn, &report.health_line(buffer));
    }
    report
}

/// Send a message to a DM nick, falling back to core.weechat + /msg -server if the DM buffer is missing.
fn send_dm(
    relay_url: &str,
    relay_password: &str,
    buffer_name: &str,
    network: &str,
    nick: &str,
    text: &str,
) -> Result<(), SendError> {
    match send_message(relay_url, relay_password, buffer_name, text) {
        Err(ref error) if error.failure == SendFailure::BufferNotFound => {
            // Use the server buffer with /msg <nick> <text> — IRC commands must run
            // in the context of a connected server buffer, not core.weechat.
            // `text` goes verbatim as the /msg argument, so it must NOT be
            // slash-escaped here (escaping is only for buffer input parsing).
            let server_buffer = format!("irc.server.{}", network);
            let msg_cmd = format!("/msg {} {}", nick, text);
            debug_log(&format!(
                "DM buffer '{}' not found, routing via '{}'",
                buffer_name, server_buffer
            ));
            send_input(relay_url, relay_password, &server_buffer, &msg_cmd)
        }
        other => other,
    }
}

/// Send input (message) to a WeeChat buffer.
fn send_input(
    relay_url: &str,
    relay_password: &str,
    buffer_name: &str,
    text: &str,
) -> Result<(), SendError> {
    let url = format!("{}/api/input", relay_url);

    let payload = serde_json::to_vec(&InputRequest {
        buffer_name: buffer_name.to_string(),
        command: text.to_string(),
    })
    .map_err(|e| SendError::transport(format!("serialize error: {}", e)))?;

    let response =
        http_post(&url, relay_password, &payload, 5_000).map_err(SendError::transport)?;

    // WeeChat returns 204 No Content on success; also accept 200
    if response.status != 200 && response.status != 204 {
        return Err(SendError::from_status_with_body(
            response.status,
            invalid_password_body(&response),
        ));
    }

    Ok(())
}

/// Extract the response body as text only when the relay answered 401, the one
/// status whose password-mismatch indication must be recognized to tell a
/// rotated password apart from another authorization failure. The body itself
/// is never logged or carried into a diagnostic (WI#1187 BBO-3).
fn invalid_password_body(response: &channel_host::HttpResponse) -> Option<&str> {
    if response.status == 401 {
        std::str::from_utf8(&response.body).ok()
    } else {
        None
    }
}

/// Send a single-line message to a WeeChat buffer.
///
/// Unlike `send_input` (raw passthrough, used for intentional commands such
/// as the `/msg` DM fallback), this applies `escape_command_prefix` so text
/// that happens to start with '/' is delivered verbatim instead of being
/// executed as a WeeChat command. `text` must already be a single line (see
/// `outbound_lines`) — WeeChat truncates non-multiline buffer input at the
/// first newline.
fn send_message(
    relay_url: &str,
    relay_password: &str,
    buffer_name: &str,
    text: &str,
) -> Result<(), SendError> {
    send_input(
        relay_url,
        relay_password,
        buffer_name,
        &escape_command_prefix(text),
    )
}

/// Seed watermarks for all IRC buffers to avoid replaying history.
fn seed_watermarks(relay_url: &str, relay_password: &str, buffers: &[BufferInfo]) {
    let mut watermarks = HashMap::new();

    for buffer in buffers {
        if let Some(full_name) = &buffer.full_name {
            let encoded_name = encode_buffer_name(full_name);
            let url = format!("{}/api/buffers/{}/lines?limit=1", relay_url, encoded_name);

            if let Ok(response) = http_get(&url, relay_password, 3_000) {
                if response.status == 200 {
                    // Response is a bare JSON array
                    if let Ok(lines) =
                        serde_json::from_slice::<Vec<serde_json::Value>>(&response.body)
                    {
                        if let Some(line) = lines.first() {
                            let line_id = line["id"].as_i64().unwrap_or(-1);
                            watermarks.insert(full_name.clone(), line_id);
                        }
                    }
                }
            }
        }
    }

    if !watermarks.is_empty() {
        if let Ok(json) = serde_json::to_string(&watermarks) {
            let _ = channel_host::workspace_write(LAST_SEEN_IDS_PATH, &json);
        }

        channel_host::log(
            channel_host::LogLevel::Info,
            &format!("Seeded ID watermarks for {} buffers", watermarks.len()),
        );
    }
}

fn make_auth_headers(password: &str) -> String {
    if password.is_empty() {
        return serde_json::json!({}).to_string();
    }
    let token = base64_encode(&format!("plain:{}", password));
    serde_json::json!({
        "Authorization": format!("Basic {}", token)
    })
    .to_string()
}

/// Perform HTTP GET request.
fn http_get(
    url: &str,
    password: &str,
    timeout_ms: u32,
) -> Result<channel_host::HttpResponse, String> {
    let headers_json = make_auth_headers(password);
    channel_host::http_request("GET", url, &headers_json, None, Some(timeout_ms))
}

/// Perform HTTP POST request.
fn http_post(
    url: &str,
    password: &str,
    body: &[u8],
    timeout_ms: u32,
) -> Result<channel_host::HttpResponse, String> {
    let mut headers: serde_json::Value = serde_json::from_str(&make_auth_headers(password))
        .unwrap_or_else(|_| serde_json::json!({}));
    headers["Content-Type"] = serde_json::json!("application/json");
    let headers_json = headers.to_string();

    channel_host::http_request("POST", url, &headers_json, Some(body), Some(timeout_ms))
}

// ============================================================================
// Utilities
// ============================================================================

/// Normalize WeeChat relay URL.
fn normalize_relay_url(url: &str) -> String {
    url.trim_end_matches('/')
        .trim_end_matches("/api")
        .replace("ws://", "http://")
        .replace("wss://", "https://")
}

/// Filter buffer list to IRC buffers only.
fn filter_irc_buffers(buffers: &[BufferInfo]) -> Vec<BufferInfo> {
    buffers
        .iter()
        .filter(|b| {
            if let Some(name) = &b.full_name {
                let parts: Vec<&str> = name.split('.').collect();
                // Must be irc.<network>.<target>, exclude irc.server.*
                parts.len() >= 3 && parts[0] == "irc" && parts[1] != "server"
            } else {
                false
            }
        })
        .cloned()
        .collect()
}

/// Encode buffer name for URL (escape #).
fn encode_buffer_name(name: &str) -> String {
    name.replace('#', "%23")
}

/// Extract nick from IRC tags.
fn extract_nick_from_tags(tags: &[String]) -> Option<&str> {
    tags.iter()
        .find(|t| t.starts_with("nick_"))
        .map(|t| &t[5..])
}

/// Extract host from IRC tags.
fn extract_host_from_tags(tags: &[String]) -> Option<&str> {
    tags.iter()
        .find(|t| t.starts_with("host_"))
        .map(|t| &t[5..])
}

/// Strip IRC formatting codes.
fn strip_irc_formatting(text: &str) -> String {
    // IRC format codes: bold (\x02), italic (\x1d), underline (\x1f),
    // reverse (\x16), reset (\x0f), color (\x03...)
    let mut result = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();

    while let Some(ch) = chars.next() {
        match ch {
            '\x02' | '\x1d' | '\x1f' | '\x16' | '\x0f' => {
                // Skip formatting char
            }
            '\x03' => {
                // Color code - skip color numbers
                while let Some(&next) = chars.peek() {
                    if next.is_ascii_digit() || next == ',' {
                        chars.next();
                    } else {
                        break;
                    }
                }
            }
            '\x04' => {
                // Hex color - skip 6 or 12 hex digits
                for _ in 0..6 {
                    if let Some(&next) = chars.peek() {
                        if next.is_ascii_hexdigit() {
                            chars.next();
                        } else {
                            break;
                        }
                    }
                }
            }
            _ => result.push(ch),
        }
    }

    result
}

/// Maximum total byte budget for a status line sent to IRC, including the
/// `[status] ` prefix and the `...` ellipsis (when truncation is needed).
/// Matches the DarkIRC adapter's byte budget.
const MAX_STATUS_BYTES: usize = 400;

/// Truncate a status message to fit within the IRC byte budget, preserving the
/// `[status] ` prefix and leaving room for the `...` ellipsis.
///
/// Truncation happens on UTF-8 character boundaries, so multibyte content
/// (emoji, CJK, etc.) never traps the WASM callback. The retained text is a
/// valid prefix of the original followed by `...` when truncated.
fn truncate_for_status(message: &str) -> String {
    if message.is_empty() {
        return String::new();
    }
    // Budget for the message body inside `[status] <body>`:
    // total budget minus the `[status] ` prefix (9 bytes) minus `...` (3 bytes,
    // reserved only when we actually truncate).
    const PREFIX_LEN: usize = 9; // "[status] "
    const ELLIPSIS_LEN: usize = 3; // "..."
    let body_budget = MAX_STATUS_BYTES
        .saturating_sub(PREFIX_LEN)
        .saturating_sub(ELLIPSIS_LEN);

    if message.len() <= body_budget {
        return message.to_string();
    }

    // Walk back to the nearest UTF-8 character boundary at or below the budget.
    let cut = message.floor_char_boundary(body_budget);
    format!("{}...", &message[..cut])
}

/// Split message into chunks at word boundaries.
fn split_message(text: &str, max_len: usize) -> Vec<String> {
    let text = text.trim_matches(|character| matches!(character, '\r' | '\n'));
    if text.is_empty() {
        return Vec::new();
    }

    if text.len() <= max_len {
        return vec![text.to_string()];
    }

    let mut chunks = Vec::new();
    let mut remaining = text;

    while !remaining.is_empty() {
        if remaining.len() <= max_len {
            chunks.push(remaining.to_string());
            break;
        }

        // Find char boundary
        let mut end = max_len;
        while end > 0 && !remaining.is_char_boundary(end) {
            end -= 1;
        }
        if end == 0 {
            let first_char_len = remaining.chars().next().map(|c| c.len_utf8()).unwrap_or(1);
            chunks.push(remaining[..first_char_len].to_string());
            remaining = &remaining[first_char_len..];
            continue;
        }

        // Try to break at newline or space
        let chunk = &remaining[..end];
        let break_at = chunk
            .rfind('\n')
            .or_else(|| chunk.rfind(' '))
            .unwrap_or(end);

        let break_at = if break_at == 0 { end } else { break_at };

        chunks.push(remaining[..break_at].to_string());
        remaining = remaining[break_at..].trim_start_matches('\n').trim_start();
    }

    chunks
}

/// Split outbound text into individual IRC-safe lines.
///
/// WeeChat's relay API feeds the `/api/input` command string through the same
/// input path as typed user input, and for non-multiline buffers WeeChat
/// truncates the string at the first '\n' — everything after the first line
/// is silently dropped. Multi-line tool output must therefore be sent as one
/// input call per line. Carriage returns, NUL bytes, and other control
/// characters (except tab) are stripped: they are forbidden or display-
/// corrupting in IRC messages. Empty lines are dropped because an empty
/// PRIVMSG cannot be sent.
fn outbound_lines(text: &str) -> Vec<String> {
    text.split('\n')
        .map(|line| {
            line.chars()
                .filter(|&c| c == '\t' || (!c.is_control() && c != '\u{7f}'))
                .collect::<String>()
        })
        .filter(|line| !line.is_empty())
        .collect()
}

/// Escape a single outbound line for WeeChat's input parser.
///
/// WeeChat treats input beginning with '/' as a command (its paste heuristics
/// only exempt "/ ", "/*", and "/path"-shaped text). A tool-output line like
/// "/msg bob hi" would be *executed* — corrupting the output and potentially
/// running arbitrary WeeChat commands in the operator's client. Prefixing one
/// extra '/' makes WeeChat send the line verbatim: its input parser strips
/// exactly one leading '/' and treats the rest as plain text.
fn escape_command_prefix(line: &str) -> String {
    if line.starts_with('/') {
        format!("/{}", line)
    } else {
        line.to_string()
    }
}

/// Parse ISO8601 timestamp to milliseconds.
fn parse_iso8601_to_ms(date_str: &str) -> i64 {
    // Simple parser for WeeChat's ISO8601 format: "2026-03-15T12:34:56Z"
    // For production, use chrono crate, but keeping dependencies minimal for WASM

    if date_str.is_empty() {
        return 0;
    }

    // Basic extraction (not RFC3339 compliant, but works for WeeChat format)
    // This is a simplified version - for production use a proper parser

    // For now, use a simple heuristic: treat as seconds since epoch
    // WeeChat API should provide timestamps in a more parseable format

    // TODO: Implement proper ISO8601 parsing or add chrono dependency
    0
}

/// Simple pseudo-random check (returns true with given probability).
fn rand_check(_probability: f64) -> bool {
    // Without std::rand, use a simple heuristic based on current state
    // This is deterministic but varies across calls due to workspace state
    // For production, consider adding a lightweight PRNG

    // Simple approach: hash some changing state and check threshold
    // For now, just return false (disable random features)
    false
}

/// Base64 encode (simple implementation for Basic auth).
fn base64_encode(input: &str) -> String {
    // Simple base64 implementation for WASM (no std::base64)
    const CHARS: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

    let bytes = input.as_bytes();
    let mut result = String::new();

    let mut i = 0;
    while i + 2 < bytes.len() {
        let b1 = bytes[i];
        let b2 = bytes[i + 1];
        let b3 = bytes[i + 2];

        result.push(CHARS[(b1 >> 2) as usize] as char);
        result.push(CHARS[(((b1 & 0x03) << 4) | (b2 >> 4)) as usize] as char);
        result.push(CHARS[(((b2 & 0x0f) << 2) | (b3 >> 6)) as usize] as char);
        result.push(CHARS[(b3 & 0x3f) as usize] as char);

        i += 3;
    }

    // Handle remaining bytes
    match bytes.len() - i {
        1 => {
            let b1 = bytes[i];
            result.push(CHARS[(b1 >> 2) as usize] as char);
            result.push(CHARS[((b1 & 0x03) << 4) as usize] as char);
            result.push('=');
            result.push('=');
        }
        2 => {
            let b1 = bytes[i];
            let b2 = bytes[i + 1];
            result.push(CHARS[(b1 >> 2) as usize] as char);
            result.push(CHARS[(((b1 & 0x03) << 4) | (b2 >> 4)) as usize] as char);
            result.push(CHARS[((b2 & 0x0f) << 2) as usize] as char);
            result.push('=');
        }
        _ => {}
    }

    result
}

/// Create JSON HTTP response.
fn json_response(status: u16, value: serde_json::Value) -> OutgoingHttpResponse {
    let body = serde_json::to_vec(&value).unwrap_or_default();
    let headers = serde_json::json!({"Content-Type": "application/json"});

    OutgoingHttpResponse {
        status,
        headers_json: headers.to_string(),
        body,
    }
}

// Export the component
export!(WeechatRelayChannel);

// ============================================================================
// Tests
// ============================================================================

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_startup_log_summary_excludes_secret_bearing_values() {
        const RELAY_PASSWORD_SENTINEL: &str = "chpar-001-relay-password-sentinel";
        const RELAY_URL_SENTINEL: &str = "chpar-001-relay-url-sentinel";
        const ADAPTER_URL_SENTINEL: &str = "chpar-001-adapter-url-sentinel";

        let config_json = serde_json::json!({
            "relay_url": format!("http://127.0.0.1:9001/{RELAY_URL_SENTINEL}"),
            "relay_password": RELAY_PASSWORD_SENTINEL,
            "connection_mode": "websocket",
            "ws_adapter_url": format!("http://127.0.0.1:6681/{ADAPTER_URL_SENTINEL}")
        })
        .to_string();
        let mut config: WeechatConfig =
            serde_json::from_str(&config_json).expect("sentinel config should parse");

        let summary = startup_log_summary(&config);
        assert_eq!(
            summary,
            "WeeChat Relay channel starting (relay configured: true, ws adapter configured: true, connection mode: websocket)"
        );
        for sentinel in [
            RELAY_PASSWORD_SENTINEL,
            RELAY_URL_SENTINEL,
            ADAPTER_URL_SENTINEL,
        ] {
            assert!(
                !summary.contains(sentinel),
                "startup summary exposed a secret-bearing config value"
            );
        }

        config.connection_mode = RELAY_PASSWORD_SENTINEL.to_string();
        let invalid_mode_summary = startup_log_summary(&config);
        assert!(invalid_mode_summary.contains("connection mode: invalid"));
        assert!(!invalid_mode_summary.contains(RELAY_PASSWORD_SENTINEL));
    }

    #[test]
    fn test_response_routing_metadata_roundtrip() {
        let metadata = WeechatMessageMetadata {
            buffer: "irc.libera.#lunarwing".to_string(),
            network: "libera".to_string(),
            target: "#lunarwing".to_string(),
            nick: "alice".to_string(),
            is_dm: false,
            chat_type: CHAT_TYPE_GROUP.to_string(),
            sender_principal: Some("nick:libera:alice".to_string()),
            account: None,
            case_mapping: Some("rfc1459".to_string()),
        };
        let encoded = serde_json::to_string(&metadata).expect("metadata should serialize");
        let decoded: WeechatMessageMetadata =
            serde_json::from_str(&encoded).expect("metadata should deserialize");

        assert_eq!(decoded.buffer, "irc.libera.#lunarwing");
        assert_eq!(decoded.network, "libera");
        assert_eq!(decoded.target, "#lunarwing");
        assert_eq!(decoded.nick, "alice");
        assert!(!decoded.is_dm);
    }

    #[test]
    fn emitted_metadata_stamps_chat_type_for_group_and_dm() {
        let identity = WeechatSenderIdentity {
            principal: "nick:libera:alice".to_string(),
            account: None,
            case_mapping: IrcCaseMapping::Rfc1459,
        };

        for target in ["#lunarwing", "+modeless"] {
            let buffer = format!("irc.libera.{target}");
            let group = emitted_metadata(
                &buffer,
                "libera",
                target,
                "alice",
                is_dm_target(target),
                &identity,
            );
            assert_eq!(group.chat_type, "group", "{buffer}");
            let group_json = serde_json::to_value(&group).expect("metadata should serialize");
            assert_eq!(group_json["chat_type"], "group", "{buffer}");
        }

        let dm = emitted_metadata(
            "irc.libera.alice",
            "libera",
            "alice",
            "alice",
            true,
            &identity,
        );
        assert_eq!(dm.chat_type, "private");
        let dm_json = serde_json::to_value(&dm).expect("metadata should serialize");
        assert_eq!(dm_json["chat_type"], "private");
    }

    #[test]
    fn test_parse_proactive_group_target() {
        let target = parse_proactive_target("irc.libera.#lunarwing")
            .expect("network-qualified group target should parse");
        assert_eq!(target.buffer, "irc.libera.#lunarwing");
        assert_eq!(target.network, "libera");
        assert_eq!(target.target, "#lunarwing");
        assert!(!target.is_dm);
    }

    #[test]
    fn test_parse_proactive_dm_target() {
        let target = parse_proactive_target("irc.darkirc.alice")
            .expect("network-qualified DM target should parse");
        assert_eq!(target.buffer, "irc.darkirc.alice");
        assert_eq!(target.network, "darkirc");
        assert_eq!(target.target, "alice");
        assert!(target.is_dm);
    }

    #[test]
    fn test_parse_proactive_target_preserves_dots_in_recipient() {
        let target = parse_proactive_target("irc.libera.alice.example")
            .expect("dots after the network belong to the recipient");
        assert_eq!(target.target, "alice.example");
        assert!(target.is_dm);
    }

    #[test]
    fn test_parse_proactive_target_rejects_ambiguous_or_malformed_values() {
        for value in [
            "",
            "alice",
            "#lunarwing",
            "irc.libera",
            "irc..alice",
            "irc.server.libera",
            "irc.libera.alice bob",
            "irc.libera.alice\n/msg bob leaked",
            "irc.libera!.alice",
            "irc.libera.-server",
            "irc.libera./join",
            "irc.libera.alice,bob",
        ] {
            assert!(
                parse_proactive_target(value).is_err(),
                "target should be rejected: {value:?}"
            );
        }
    }

    #[test]
    fn test_on_broadcast_rejects_empty_content_before_network_access() {
        let response = AgentResponse {
            message_id: "test-message".to_string(),
            content: String::new(),
            thread_id: None,
            metadata_json: "{}".to_string(),
            attachments: vec![],
        };
        let error = WeechatRelayChannel::on_broadcast("irc.libera.alice".to_string(), response)
            .expect_err("empty proactive content must be rejected");
        assert!(error.contains("empty"));
    }

    #[test]
    fn test_on_broadcast_rejects_attachments_before_network_access() {
        let response = AgentResponse {
            message_id: "test-message".to_string(),
            content: "hello".to_string(),
            thread_id: None,
            metadata_json: "{}".to_string(),
            attachments: vec![exports::lunarwing::agent::channel::Attachment {
                filename: "test.txt".to_string(),
                mime_type: "text/plain".to_string(),
                data: b"test".to_vec(),
            }],
        };
        let error = WeechatRelayChannel::on_broadcast("irc.libera.alice".to_string(), response)
            .expect_err("unsupported proactive attachments must be rejected");
        assert!(error.contains("attachments"));
    }

    #[test]
    fn test_split_message_multibyte_utf8_safe() {
        // Build a string whose byte boundary near the chunk limit lands inside
        // a multibyte character. Fill with ASCII up to byte 418, then append a
        // two-byte char ('é' = c3 a9), then more text so chunking at 420 would
        // split the multibyte char if not handled correctly.
        let mut input = "a".repeat(418);
        input.push('\u{00E9}'); // é — 2 bytes
        input.push_str("tail");

        let chunks = split_message(&input, 420);

        // Every chunk must be valid UTF-8 (no split multibyte chars).
        for chunk in &chunks {
            assert!(
                chunk.is_ascii() || chunk.chars().count() > 0,
                "chunk contains invalid UTF-8: {chunk:?}"
            );
        }

        // Concatenating the trimmed chunks must preserve the full payload
        // (whitespace at chunk boundaries may be trimmed, but the printable
        // content remains in order).
        let mut assembled = String::new();
        for (i, chunk) in chunks.iter().enumerate() {
            if i > 0 {
                assembled.push(' ');
            }
            assembled.push_str(chunk);
        }
        assert!(
            assembled.contains("tail"),
            "chunked payload lost content: {assembled:?}"
        );
        assert!(assembled.starts_with("a"), "chunk order not preserved");
    }

    #[test]
    fn test_is_dm_target_classifies_channel_vs_nick() {
        // Channel sigils → not DM.
        assert!(!is_dm_target("#lunarwing"));
        assert!(!is_dm_target("&local"));
        assert!(!is_dm_target("!chan"));
        // Nick targets → DM.
        assert!(is_dm_target("alice"));
        assert!(is_dm_target("alice.example"));
        assert!(is_dm_target("NickServ"));
        // Edge: empty is treated as DM (no sigil prefix).
        assert!(is_dm_target(""));
    }

    #[test]
    fn test_split_message_emoji_safe() {
        // Four-byte emoji: '🦆' = f0 9f a6 86. Verify chunks never split a code point.
        let input = "🦆".repeat(200); // 800 bytes
        let chunks = split_message(&input, 100);
        for chunk in &chunks {
            assert!(
                std::str::from_utf8(chunk.as_bytes()).is_ok(),
                "emoji chunk is not valid UTF-8: {chunk:?}"
            );
        }
        // All emoji preserved across chunks.
        let assembled: String = chunks.concat();
        assert_eq!(assembled.chars().count(), 200);
    }

    // ---- CHPAR-002: proactive delivery target parsing, classification, chunking ----

    #[test]
    fn test_parse_proactive_target_classifies_dm_vs_group() {
        let group = parse_proactive_target("irc.libera.#lunarwing")
            .expect("network-qualified group target should parse");
        assert_eq!(group.buffer, "irc.libera.#lunarwing");
        assert_eq!(group.network, "libera");
        assert_eq!(group.target, "#lunarwing");
        assert!(!group.is_dm, "group target must not be classified as DM");

        let dm = parse_proactive_target("irc.darkirc.alice")
            .expect("network-qualified DM target should parse");
        assert_eq!(dm.buffer, "irc.darkirc.alice");
        assert_eq!(dm.network, "darkirc");
        assert_eq!(dm.target, "alice");
        assert!(dm.is_dm, "DM target must be classified as DM");
    }

    #[test]
    fn test_on_broadcast_rejects_invalid_target_before_workspace_access() {
        // An invalid target must return an error BEFORE any workspace access
        // occurs (parse_proactive_target runs first in on_broadcast).
        let response = AgentResponse {
            message_id: "test-message".to_string(),
            content: "hello".to_string(),
            thread_id: None,
            metadata_json: "{}".to_string(),
            attachments: vec![],
        };

        for invalid in ["", "alice", "#lunarwing", "irc.libera", "irc..alice"] {
            let error = WeechatRelayChannel::on_broadcast(invalid.to_string(), response.clone())
                .expect_err("invalid target must be rejected: {invalid:?}");
            assert!(
                error.contains("irc.<network>")
                    || error.contains("empty")
                    || error.contains("whitespace")
                    || error.contains("ambiguous")
                    || error.contains("invalid"),
                "unexpected error message for invalid target {invalid:?}: {error}"
            );
        }
    }

    #[test]
    fn test_on_broadcast_rejects_ambiguous_target_before_workspace_access() {
        // A bare nick without network is ambiguous across networks and must be
        // rejected before any workspace or network access.
        let response = AgentResponse {
            message_id: "test-message".to_string(),
            content: "hello".to_string(),
            thread_id: None,
            metadata_json: "{}".to_string(),
            attachments: vec![],
        };

        let error = WeechatRelayChannel::on_broadcast("alice".to_string(), response)
            .expect_err("bare nick without network must be rejected");
        assert!(
            error.contains("irc.<network>"),
            "error must mention irc.<network>.<target> grammar: {error}"
        );
    }

    #[test]
    fn test_pairing_instructions_uses_lunarwing_binary() {
        let msg = pairing::pairing_instructions("XN1234");
        assert!(
            msg.contains("lunarwing pairing approve"),
            "expected lunarwing binary: {}",
            msg
        );
        assert!(
            !msg.contains("ironclaw"),
            "stale ironclaw reference: {}",
            msg
        );
        assert!(msg.contains("XN1234"));
    }

    #[test]
    fn test_split_message_short() {
        let chunks = split_message("hello", 420);
        assert_eq!(chunks, vec!["hello"]);
    }

    #[test]
    fn test_split_message_trims_protocol_line_boundaries() {
        assert_eq!(split_message("\r\nhello\r\n", 420), vec!["hello"]);
        assert!(split_message("\r\n", 420).is_empty());
    }

    #[test]
    fn test_split_message_at_space() {
        let text = "hello world this is a test message that is quite long";
        let chunks = split_message(text, 20);
        assert!(chunks[0].len() <= 20);
        assert!(chunks.len() >= 2);
    }

    #[test]
    fn test_outbound_lines_splits_on_newlines() {
        let lines = outbound_lines("first\nsecond\nthird");
        assert_eq!(lines, vec!["first", "second", "third"]);
        // No line may ever contain a newline: WeeChat truncates non-multiline
        // buffer input at the first '\n', silently dropping the rest.
        assert!(lines.iter().all(|l| !l.contains('\n')));
    }

    #[test]
    fn test_outbound_lines_strips_cr_and_control_chars() {
        // CRLF line endings from HTTP tool output must not leak '\r' into IRC.
        assert_eq!(outbound_lines("a\r\nb\r"), vec!["a", "b"]);
        // NUL and other control chars (ANSI escape, etc.) are stripped; tab
        // is preserved. The ESC introducer is dropped but its parameter bytes
        // remain as plain visible text.
        assert_eq!(
            outbound_lines("x\u{0}y\u{1b}[32mz\u{7f}\tq"),
            vec!["xy[32mz\tq"]
        );
        // The IRC color introducer is stripped; its parameter digit remains
        // as harmless literal text (no formatting can be injected).
        assert_eq!(outbound_lines("a\u{3}4b"), vec!["a4b"]);
    }

    #[test]
    fn test_outbound_lines_drops_empty_lines() {
        assert_eq!(outbound_lines("a\n\n\nb"), vec!["a", "b"]);
        assert!(outbound_lines("\n\r\n").is_empty());
        assert!(outbound_lines("").is_empty());
    }

    #[test]
    fn test_outbound_lines_preserves_multibyte_content() {
        let lines = outbound_lines("héllo 🐴\n日本語");
        assert_eq!(lines, vec!["héllo 🐴", "日本語"]);
    }

    #[test]
    fn test_escape_command_prefix_escapes_leading_slash() {
        // WeeChat executes "/msg bob hi" as a command; the escaped form is
        // delivered verbatim (WeeChat strips exactly one leading '/').
        assert_eq!(escape_command_prefix("/msg bob hi"), "//msg bob hi");
        assert_eq!(escape_command_prefix("/quit"), "//quit");
        // Already-escaped text round-trips: '///x' displays as '//x'.
        assert_eq!(escape_command_prefix("//x"), "///x");
    }

    #[test]
    fn test_escape_command_prefix_leaves_plain_text_untouched() {
        assert_eq!(escape_command_prefix("hello"), "hello");
        assert_eq!(escape_command_prefix("[status] done"), "[status] done");
        assert_eq!(
            escape_command_prefix("see https://example.com/a"),
            "see https://example.com/a"
        );
    }

    #[test]
    fn test_normalize_relay_url() {
        assert_eq!(
            normalize_relay_url("http://127.0.0.1:9001/"),
            "http://127.0.0.1:9001"
        );
        assert_eq!(
            normalize_relay_url("http://127.0.0.1:9001/api"),
            "http://127.0.0.1:9001"
        );
        assert_eq!(
            normalize_relay_url("ws://localhost:9001"),
            "http://localhost:9001"
        );
    }

    #[test]
    fn test_network_allowed() {
        // Empty list = allow all networks (documented convention).
        let none: Vec<String> = vec![];
        assert!(network_allowed(&none, "sobes"));

        // Regression: "all"/"*" must be wildcards, not literal network names.
        // Previously networks=["all"] dropped every message.
        assert!(network_allowed(&["all".to_string()], "sobes"));
        assert!(network_allowed(&["*".to_string()], "anything"));

        // Explicit allowlist: match by name, drop otherwise.
        assert!(network_allowed(
            &["libera".to_string(), "sobes".to_string()],
            "sobes"
        ));
        assert!(!network_allowed(&["libera".to_string()], "sobes"));
    }

    #[test]
    fn test_is_dm_buffer() {
        // DM/query buffers (no channel sigil) → true. These are created by an
        // incoming message, so do_poll emits their first batch.
        assert!(is_dm_buffer("irc.sobes.sun"));
        assert!(is_dm_buffer("irc.libera.NickServ"));
        // Channel buffers → false (may load join backlog; first batch seeded only).
        assert!(!is_dm_buffer("irc.libera.#chan"));
        assert!(!is_dm_buffer("irc.libera.&local"));
        assert!(!is_dm_buffer("irc.libera.!chan"));
        assert!(!is_dm_buffer("irc.libera.+modeless"));
        // Non-IRC / malformed → false (conservative).
        assert!(!is_dm_buffer("core.weechat"));
        assert!(!is_dm_buffer("irc.libera"));
    }

    #[test]
    fn test_parse_wait_response() {
        let body = br#"{
            "cursor": 42,
            "events": [
                {"seq": 41, "full_name": "irc.sobes.sun",
                 "line": {"id": 100, "tags": ["irc_privmsg"], "prefix": "sun", "message": "hi"}},
                {"seq": 42, "full_name": "irc.sobes.#chan",
                 "line": {"id": 101, "tags": ["irc_privmsg"], "prefix": "bob", "message": "yo"}},
                {"seq": 43, "full_name": "",
                 "line": {"id": 102, "message": "drop: no full_name"}}
            ]
        }"#;
        let (cursor, events) = parse_wait_response(body).expect("valid response");
        assert_eq!(cursor, 42);
        // The empty-full_name event is dropped.
        assert_eq!(events.len(), 2);
        assert_eq!(events[0].0, "irc.sobes.sun");
        assert_eq!(events[0].1.message.as_deref(), Some("hi"));
        assert!(events[0]
            .1
            .tags
            .as_ref()
            .unwrap()
            .iter()
            .any(|t| t == "irc_privmsg"));
        assert_eq!(events[1].0, "irc.sobes.#chan");

        // Empty events list is valid (heartbeat).
        let (c, e) = parse_wait_response(br#"{"cursor": 7, "events": []}"#).unwrap();
        assert_eq!(c, 7);
        assert!(e.is_empty());

        // Missing cursor or bad JSON → None so the caller falls back to polling.
        assert!(parse_wait_response(br#"{"events": []}"#).is_none());
        assert!(parse_wait_response(b"not json").is_none());
    }

    #[test]
    fn test_tags_allow_ingest() {
        let mk = |ts: &[&str]| ts.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        // A real inbound PRIVMSG is ingested.
        assert!(tags_allow_ingest(Some(&mk(&["irc_privmsg", "nick_sun"]))));
        // Our own reply (self_msg) is blocked — this is the mirror-loop guard.
        assert!(!tags_allow_ingest(Some(&mk(&[
            "irc_privmsg",
            "self_msg",
            "nick_bore"
        ]))));
        // no_log is blocked.
        assert!(!tags_allow_ingest(Some(&mk(&["irc_privmsg", "no_log"]))));
        // Non-PRIVMSG (e.g. server notice) is blocked.
        assert!(!tags_allow_ingest(Some(&mk(&["irc_notice"]))));
        // Absent tags are lenient (passed through, matching poll_buffer).
        assert!(tags_allow_ingest(None));
    }

    #[test]
    fn test_encode_buffer_name() {
        assert_eq!(
            encode_buffer_name("irc.libera.#openclaw"),
            "irc.libera.%23openclaw"
        );
    }

    #[test]
    fn test_strip_irc_formatting() {
        assert_eq!(strip_irc_formatting("\x02bold\x02 normal"), "bold normal");
        assert_eq!(strip_irc_formatting("\x0312blue\x03 normal"), "blue normal");
    }

    #[test]
    fn test_filter_irc_buffers() {
        let buffers = vec![
            BufferInfo {
                id: Some(1),
                full_name: Some("irc.libera.#openclaw".to_string()),
                short_name: None,
            },
            BufferInfo {
                id: Some(2),
                full_name: Some("irc.server.libera".to_string()),
                short_name: None,
            },
            BufferInfo {
                id: Some(3),
                full_name: Some("core.weechat".to_string()),
                short_name: None,
            },
        ];

        let filtered = filter_irc_buffers(&buffers);
        assert_eq!(filtered.len(), 1);
        assert_eq!(
            filtered[0].full_name.as_ref().unwrap(),
            "irc.libera.#openclaw"
        );
    }

    #[test]
    fn test_base64_encode() {
        assert_eq!(base64_encode("hello"), "aGVsbG8=");
        assert_eq!(base64_encode("plain:password"), "cGxhaW46cGFzc3dvcmQ=");
    }

    // ---- CHPAR-003: UTF-8-safe status truncation ----

    #[test]
    fn test_truncate_for_status_short_passthrough() {
        // Short text is returned unchanged.
        assert_eq!(truncate_for_status("hello"), "hello");
        assert_eq!(truncate_for_status(""), "");
    }

    #[test]
    fn test_truncate_for_status_ascii_long() {
        // ASCII at and above the limit is truncated with an ellipsis and the
        // full `[status] <body>` form fits the IRC byte budget.
        let long = "a".repeat(500);
        let truncated = truncate_for_status(&long);
        assert!(truncated.ends_with("..."));
        let full = format!("[status] {}", truncated);
        assert!(
            full.len() <= MAX_STATUS_BYTES,
            "full status line {} bytes exceeds budget {}",
            full.len(),
            MAX_STATUS_BYTES
        );
    }

    #[test]
    fn test_truncate_for_status_multibyte_boundary_safe() {
        // Build a string whose byte 389 (= body_budget = 400 - 8 - 3) falls
        // inside a multibyte character. Two-byte UTF-8: fill with ASCII up to
        // byte 388, then append a two-byte char ('é' = c3 a9), then more text.
        let mut input = "a".repeat(388);
        input.push('\u{00E9}'); // é — 2 bytes: c3 a9, byte 389/390
        input.push_str("tail");
        // The old `&message[..397]` byte slice would land inside a multibyte
        // char for many inputs; the new helper must never panic and must return
        // a valid UTF-8 string prefix + ellipsis.
        let truncated = truncate_for_status(&input);
        let full = format!("[status] {}", truncated);
        assert!(
            full.len() <= MAX_STATUS_BYTES,
            "multibyte truncated line exceeds budget: {} bytes",
            full.len()
        );
        // No partial char: the retained body is a valid prefix of the input.
        if let Some(body) = truncated.strip_suffix("...") {
            assert!(input.starts_with(body), "body must be a prefix of input");
        }
    }

    #[test]
    fn test_truncate_for_status_emoji_safe() {
        // Four-byte emoji: '🦆' = f0 9f a6 86. Repeating it pushes byte 389
        // into the middle of a code point. This must not panic.
        let input = "🦆".repeat(200); // 800 bytes
        let truncated = truncate_for_status(&input);
        let full = format!("[status] {}", truncated);
        assert!(full.len() <= MAX_STATUS_BYTES);
        if truncated.ends_with("...") {
            let body = &truncated[..truncated.len() - 3];
            assert!(input.starts_with(body));
        }
    }

    #[test]
    fn test_truncate_for_status_cjk_safe() {
        // Three-byte CJK ('漢' = e6 bc a2). Byte 389 splits a code point.
        let input = "漢".repeat(200); // 600 bytes
        let truncated = truncate_for_status(&input);
        let full = format!("[status] {}", truncated);
        assert!(full.len() <= MAX_STATUS_BYTES);
        if truncated.ends_with("...") {
            let body = &truncated[..truncated.len() - 3];
            assert!(input.starts_with(body));
        }
    }

    #[test]
    fn test_truncate_for_status_preserves_prefix_content() {
        // The retained prefix must keep the leading characters intact.
        let input = format!("{}Z", "a".repeat(500));
        let truncated = truncate_for_status(&input);
        assert!(truncated.starts_with("aaaa"));
        assert!(truncated.ends_with("..."));
    }

    // ---- CHPAR-004: prevent auth status leaking into WeeChat groups ----

    #[test]
    fn external_waiting_is_actionable_but_dm_only() {
        assert!(is_actionable_irc_status(StatusType::ExternalWaiting));
        assert!(!should_suppress_external_waiting(
            StatusType::ExternalWaiting,
            true
        ));
        assert!(should_suppress_external_waiting(
            StatusType::ExternalWaiting,
            false
        ));
    }

    #[test]
    fn unknown_generic_and_stream_statuses_remain_ignored() {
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

    #[test]
    fn test_should_suppress_auth_status_group_auth_required() {
        // Group + AuthRequired must suppress: setup instructions and OAuth
        // URLs cannot leak into shared channels.
        assert!(should_suppress_auth_status(StatusType::AuthRequired, false));
    }

    #[test]
    fn test_should_suppress_auth_status_group_auth_completed() {
        // Group + AuthCompleted must suppress: completion notices may echo
        // back credential state and URLs.
        assert!(should_suppress_auth_status(
            StatusType::AuthCompleted,
            false
        ));
    }

    #[test]
    fn test_should_suppress_auth_status_dm_auth_required_allowed() {
        // DM + AuthRequired must NOT suppress: the user needs the auth prompt
        // delivered to their private buffer to complete the flow.
        assert!(!should_suppress_auth_status(StatusType::AuthRequired, true));
    }

    #[test]
    fn test_should_suppress_auth_status_dm_auth_completed_allowed() {
        // DM + AuthCompleted must NOT suppress: the user should see the
        // completion confirmation in their private buffer.
        assert!(!should_suppress_auth_status(
            StatusType::AuthCompleted,
            true
        ));
    }

    #[test]
    fn test_should_suppress_auth_status_group_approval_needed_allowed() {
        // Approval prompts remain deliverable to groups per CHPAR-004 scope.
        // Only auth-status variants are suppressed in groups.
        assert!(!should_suppress_auth_status(
            StatusType::ApprovalNeeded,
            false
        ));
    }

    #[test]
    fn test_should_suppress_auth_status_group_job_started_allowed() {
        // Job-started notices remain deliverable to groups per CHPAR-004 scope.
        assert!(!should_suppress_auth_status(StatusType::JobStarted, false));
    }

    #[test]
    fn test_should_suppress_auth_status_dm_job_started_allowed() {
        // DM + JobStarted remains deliverable.
        assert!(!should_suppress_auth_status(StatusType::JobStarted, true));
    }

    #[test]
    fn test_auth_status_suppression_log_excludes_url_and_state() {
        // CHPAR-004 group-privacy log invariant: the suppression log line
        // must never echo the auth message body, OAuth URL, or state token.
        // By construction `auth_status_suppression_log` only receives the
        // status variant and the WeeChat buffer name (e.g.
        // `irc.libera.#lunarwing`) — never the auth message body that
        // carries the URL. This test pins that contract: even when the
        // auth message itself contains a URL+state, the helper's output
        // contains only the fixed status label and the supplied buffer.
        const OAUTH_URL_SENTINEL: &str = "https://oauth.example/authorize";
        const STATE_TOKEN_SENTINEL: &str = "chpar-004-state-token-sentinel";

        // A realistic group buffer name (what production actually passes in
        // — taken from `WeechatMessageMetadata.buffer`, set at ingest from
        // the WeeChat buffer full name, never from the auth payload).
        let buffer = "irc.libera.#lunarwing";
        let log_line = auth_status_suppression_log(StatusType::AuthRequired, buffer);

        // The helper signature takes only (status, buffer). It never sees
        // the auth message body. The line must contain the label and the
        // buffer name, and must not contain any auth-payload sentinels.
        assert!(
            log_line.contains("auth-required"),
            "suppression log must identify the variant: {log_line}"
        );
        assert!(
            log_line.contains(buffer),
            "suppression log must name the destination buffer: {log_line}"
        );
        assert!(
            !log_line.contains(OAUTH_URL_SENTINEL),
            "OAuth URL leaked into suppression log: {log_line}"
        );
        assert!(
            !log_line.contains(STATE_TOKEN_SENTINEL),
            "state token leaked into suppression log: {log_line}"
        );

        // Deterministic format pinned so any future change that
        // accidentally widens the log surface (e.g. logging the message
        // body) breaks this test.
        assert_eq!(
            log_line,
            "Suppressing auth-required status in group buffer 'irc.libera.#lunarwing'"
        );
        let completed_log = auth_status_suppression_log(StatusType::AuthCompleted, buffer);
        assert_eq!(
            completed_log,
            "Suppressing auth-completed status in group buffer 'irc.libera.#lunarwing'"
        );

        // The auth-payload privacy contract is structural: the helper
        // signature receives only the status variant and buffer name, so
        // the auth message body cannot flow into the log line even if a
        // future caller misuses the function. This compile-time property
        // is the load-bearing guarantee.
        let _: fn(StatusType, &str) -> String = auth_status_suppression_log;
    }

    #[test]
    fn test_auth_status_group_suppression_matrix_covers_both_variants() {
        // Matrix test covering CHPAR-004 acceptance: both auth status
        // variants are suppressed in groups and delivered in DMs, while
        // approval and job-started always pass through.
        for (status, dm, expected_suppress, label) in [
            (StatusType::AuthRequired, false, true, "group+auth-required"),
            (StatusType::AuthRequired, true, false, "dm+auth-required"),
            (
                StatusType::AuthCompleted,
                false,
                true,
                "group+auth-completed",
            ),
            (StatusType::AuthCompleted, true, false, "dm+auth-completed"),
            (
                StatusType::ApprovalNeeded,
                false,
                false,
                "group+approval-needed",
            ),
            (
                StatusType::ApprovalNeeded,
                true,
                false,
                "dm+approval-needed",
            ),
            (StatusType::JobStarted, false, false, "group+job-started"),
            (StatusType::JobStarted, true, false, "dm+job-started"),
        ] {
            assert_eq!(
                should_suppress_auth_status(status, dm),
                expected_suppress,
                "{label}: expected suppress={expected_suppress}"
            );
        }
    }

    // ---- CHPAR-005: new-install DM default and fail-closed policy ----

    #[test]
    fn test_default_dm_policy_is_pairing() {
        // New installs must default to `pairing`, not `open`. This is the
        // security posture described in the capabilities/setup prompt and
        // enforced by the audit. An unpaired sender must not execute under
        // owner scope by default.
        assert_eq!(default_dm_policy(), "pairing");
    }

    #[test]
    fn test_capabilities_json_default_dm_policy_is_pairing() {
        // The capabilities config that ships with the channel must agree with
        // the code default. This guards against the original audit finding
        // where the code said `open` but the docs said `pairing`.
        let raw = include_str!("../weechat.capabilities.json");
        let v: serde_json::Value = serde_json::from_str(raw).expect("capabilities JSON must parse");
        assert_eq!(
            v["config"]["dm_policy"].as_str(),
            Some("pairing"),
            "capabilities default dm_policy must be pairing"
        );
    }

    #[test]
    fn test_example_local_config_uses_pairing_default() {
        // The example adapter config is what operators copy from. It must
        // demonstrate the safe default unless it explicitly documents an open
        // override.
        let raw = include_str!("../weechat_local_config.json.example");
        let v: serde_json::Value =
            serde_json::from_str(raw).expect("example config JSON must parse");
        assert_eq!(
            v["dm_policy"].as_str(),
            Some("pairing"),
            "example local config must default to pairing"
        );
    }

    #[test]
    fn test_initial_dm_policy_preserves_persisted_open_on_upgrade() {
        let policy = resolve_initial_dm_policy(&default_dm_policy(), false, Some("open"));
        assert_eq!(policy, "open");
    }

    #[test]
    fn test_initial_dm_policy_defaults_to_pairing_without_persisted_value() {
        let policy = resolve_initial_dm_policy(&default_dm_policy(), false, None);
        assert_eq!(policy, "pairing");
    }

    #[test]
    fn test_explicit_dm_policy_takes_precedence_over_persisted_value() {
        let policy = resolve_initial_dm_policy("pairing", true, Some("open"));
        assert_eq!(policy, "pairing");
    }

    #[test]
    fn test_dm_policy_pairing_allows_only_approved_senders() {
        let identity = weechat_sender_identity("libera", "alice", &[]);
        let no_approved_senders = Vec::new();
        assert_eq!(
            sender_allowed_by_policy(
                "alice",
                "alice!user@example.com",
                &identity,
                "pairing",
                &[],
                &no_approved_senders,
            ),
            Some(false)
        );

        let approved_senders = vec!["Alice".to_string()];
        assert_eq!(
            sender_allowed_by_policy(
                "alice",
                "alice!user@example.com",
                &identity,
                "pairing",
                &[],
                &approved_senders,
            ),
            Some(true)
        );
    }

    #[test]
    fn test_unknown_dm_policy_fails_closed() {
        let identity = weechat_sender_identity("libera", "alice", &[]);
        assert!(!is_known_dm_policy("typo"));
        assert_eq!(
            sender_allowed_by_policy("alice", "alice!host", &identity, "typo", &[], &[],),
            None
        );
    }

    #[test]
    fn authenticated_account_is_preferred_for_weechat_principal() {
        let tags = vec![
            "nick_Alice".to_string(),
            "account_TrustedUser".to_string(),
            "casemapping_rfc1459".to_string(),
        ];
        let identity = weechat_sender_identity("Libera", "Alice", &tags);
        assert_eq!(identity.principal, "account:libera:trusteduser");
        assert_eq!(identity.account.as_deref(), Some("TrustedUser"));
    }

    #[test]
    fn same_nick_on_two_networks_has_distinct_principals() {
        let libera = weechat_sender_identity("libera", "Alice", &[]);
        let oftc = weechat_sender_identity("oftc", "Alice", &[]);
        assert_eq!(libera.principal, "nick:libera:alice");
        assert_eq!(oftc.principal, "nick:oftc:alice");
        assert_ne!(libera.principal, oftc.principal);
    }

    #[test]
    fn irc_case_mapping_controls_nick_normalization() {
        assert_eq!(
            irc_casefold("Nick[One]^", IrcCaseMapping::Rfc1459),
            "nick{one}~"
        );
        assert_eq!(
            irc_casefold("Nick[One]^", IrcCaseMapping::StrictRfc1459),
            "nick{one}^"
        );
        assert_eq!(
            irc_casefold("Nick[One]^", IrcCaseMapping::Ascii),
            "nick[one]^"
        );
    }

    #[test]
    fn relay_status_classification_separates_credential_from_transient() {
        // A 401 is a password mismatch only with the documented invalid-password
        // indication; any other 401/403 stays its own authorization category.
        assert_eq!(
            classify_status(401, Some(r#"{"error":"Invalid password"}"#)),
            SendFailure::CredentialRejected
        );
        assert_eq!(classify_status(401, None), SendFailure::AuthRejected);
        assert_eq!(classify_status(403, None), SendFailure::AuthRejected);
        assert_eq!(classify_status(404, None), SendFailure::BufferNotFound);
        assert_eq!(classify_status(503, None), SendFailure::RelayUnavailable);
        assert_eq!(classify_status(500, None), SendFailure::RelayUnavailable);
        assert_eq!(classify_status(429, None), SendFailure::Rejected);
        assert_eq!(classify_status(204, None), SendFailure::Rejected);
    }

    #[test]
    fn invalid_password_body_recognizes_only_the_documented_condition() {
        assert!(indicates_invalid_password(
            r#"{"error":"Invalid password"}"#
        ));
        // Case-insensitive on the documented condition string.
        assert!(indicates_invalid_password(
            r#"{"error":"invalid password"}"#
        ));
        // Any other body never reads as a password mismatch.
        assert!(!indicates_invalid_password(
            r#"{"error":"Permission denied"}"#
        ));
        assert!(!indicates_invalid_password("not json"));
        assert!(!indicates_invalid_password(""));
    }

    #[test]
    fn credentials_are_rejected_only_on_the_password_mismatch_body() {
        // Password mismatch: the credential itself is wrong.
        let mismatch =
            SendError::from_status_with_body(401, Some(r#"{"error":"Invalid password"}"#));
        assert_eq!(mismatch.failure, SendFailure::CredentialRejected);
        // A different 401 cause is actionable but not a password problem.
        let other_401 =
            SendError::from_status_with_body(401, Some(r#"{"error":"Insufficient access"}"#));
        assert_eq!(other_401.failure, SendFailure::AuthRejected);
        // 403 is the relay's documented insufficient-permissions code.
        let forbidden = SendError::from_status(403);
        assert_eq!(forbidden.failure, SendFailure::AuthRejected);
        assert!(!forbidden.to_string().contains("password"));
    }

    #[test]
    fn aggregate_keeps_numeric_5xx_status_per_failed_position() {
        // An all-failed batch must keep telling 500 from 503 at each position
        // without copying any response body (WI#1187 BBO-6).
        let report = aggregate_chunk_results(vec![
            Err(SendError::from_status(500)),
            Ok(()),
            Err(SendError::from_status(503)),
        ]);
        let error = report.error_message("irc.libera.#lunarwing");
        assert!(error.contains("chunk 1: HTTP 500"), "{error}");
        assert!(error.contains("chunk 3: HTTP 503"), "{error}");
        assert!(error.contains("positions [1, 3]"), "{error}");
        assert!(error.contains("relay_unavailable=2"), "{error}");

        // Non-5xx failures contribute no numeric status detail.
        let auth_only = aggregate_chunk_results(vec![
            Err(SendError::from_status(401)),
            Err(SendError::from_status(403)),
        ]);
        assert_eq!(auth_only.failure_statuses(), "");
        assert!(auth_only
            .error_message("irc.libera.#lunarwing")
            .contains("categories: auth_rejected=2"));
    }

    #[test]
    fn mixed_status_batch_reports_real_failed_positions() {
        // Two failed chunks in one batch: positions must come from the chunk
        // index, so the second failure is reported as position 3, not 2.
        let report = aggregate_chunk_results(vec![
            Ok(()),
            Err(SendError::from_status_with_body(
                401,
                Some(r#"{"error":"Invalid password"}"#),
            )),
            Err(SendError::from_status_with_body(
                401,
                Some(r#"{"error":"Invalid password"}"#),
            )),
        ]);

        assert_eq!(report.total, 3);
        assert_eq!(report.delivered, 1);
        assert_eq!(
            report.failures,
            vec![
                ChunkFailure {
                    position: 2,
                    failure: SendFailure::CredentialRejected,
                    status: None,
                },
                ChunkFailure {
                    position: 3,
                    failure: SendFailure::CredentialRejected,
                    status: None,
                },
            ]
        );
        assert_eq!(report.failure_positions(), "2, 3");
        assert!(report.credential_rejected());
    }

    #[test]
    fn transient_failures_never_report_a_credential_problem() {
        let report = aggregate_chunk_results(vec![
            Err(SendError::from_status(503)),
            Ok(()),
            Err(SendError::transport("timeout".to_string())),
        ]);

        assert_eq!(report.delivered, 1);
        assert!(!report.credential_rejected());
        assert_eq!(report.failure_positions(), "1, 3");
        assert_eq!(report.category_counts(), "relay_unavailable=1, transport=1");
    }

    #[test]
    fn fully_delivered_batch_has_no_failures() {
        let report = aggregate_chunk_results(vec![Ok(()), Ok(()), Ok(())]);
        assert_eq!(report.total, 3);
        assert_eq!(report.delivered, 3);
        assert!(report.failures.is_empty());
        assert!(!report.credential_rejected());
    }

    #[test]
    fn diagnostics_name_positions_and_categories_but_never_the_relay_body() {
        let report = aggregate_chunk_results(vec![
            Ok(()),
            Err(SendError::from_status_with_body(
                401,
                Some(r#"{"error":"Invalid password"}"#),
            )),
            Err(SendError::from_status(503)),
        ]);

        let health = report.health_line("irc.libera.#lunarwing");
        assert!(health.starts_with(CREDENTIAL_REJECTED_HEALTH_PREFIX));
        assert!(health.contains("positions [2, 3]"));
        assert!(health.contains("credential_rejected=1"));
        assert!(health.contains("relay_unavailable=1"));
        assert!(health.contains("credential rotation required"));

        let error = report.error_message("irc.libera.#lunarwing");
        assert!(error.contains("positions [2, 3]"));
        assert!(error.contains("credential_rejected=1"));

        // The relay body is never carried into a diagnostic: SendError only
        // ever holds the status code or a transport message.
        assert!(!health.contains("Invalid password"));
        assert!(!error.contains("Invalid password"));
        assert!(!error.contains("HTTP 401"));
    }

    #[test]
    fn credential_rejection_is_reported_without_a_body_or_password() {
        let error = SendError::from_status_with_body(401, Some(r#"{"error":"Invalid password"}"#));
        assert_eq!(error.failure, SendFailure::CredentialRejected);
        assert_eq!(error.to_string(), "credential_rejected (HTTP 401)");
        assert!(!error.to_string().contains("password"));
        assert!(!error.to_string().contains("Invalid"));
    }

    #[test]
    fn legacy_weechat_metadata_without_identity_fields_still_deserializes() {
        let metadata: WeechatMessageMetadata = serde_json::from_str(
            r#"{"buffer":"irc.libera.alice","network":"libera","target":"alice","nick":"Alice","is_dm":true}"#,
        )
        .expect("legacy WeeChat response metadata must remain readable");
        assert!(metadata.sender_principal.is_none());
        assert!(metadata.account.is_none());
        assert!(metadata.case_mapping.is_none());
        assert!(
            metadata.chat_type.is_empty(),
            "legacy metadata has no chat_type stamp"
        );
    }
}
