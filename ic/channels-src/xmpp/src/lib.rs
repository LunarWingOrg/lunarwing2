//! XMPP bridge-backed channel for LunarWing.
//!
//! This WASM channel talks to a local `xmpp-bridge` process over loopback HTTP.
//! The bridge owns the long-lived XMPP session; the WASM channel handles the
//! standard LunarWing extension lifecycle and message normalization.

wit_bindgen::generate!({
    world: "sandboxed-channel",
    path: "../../wit/channel.wit",
});

use base64::Engine;
use serde::{Deserialize, Serialize};

use exports::lunarwing::agent::channel::{
    AgentResponse, Attachment, ChannelConfig, Guest, IncomingHttpRequest, OutgoingHttpResponse,
    PollConfig, StatusType, StatusUpdate,
};
use lunarwing::agent::channel_host::{self, EmittedMessage, InboundAttachment};

const CONFIG_PATH: &str = "config.json";
const CURSOR_PATH: &str = "cursor.txt";
const DEFAULT_BRIDGE_URL: &str = "http://127.0.0.1:8787";
const DEFAULT_POLL_INTERVAL_MS: u32 = 30_000;
const DEFAULT_MAX_DELAYED_MESSAGE_AGE_SECS: u64 = 3600;
const DEFAULT_MUC_HISTORY_MAX_STANZAS: u32 = 0;

/// Messages requested per bridge poll, and the most one poll processes.
///
/// A current bridge clamps pages to the daemon's per-callback emit budget, and
/// `bounded_page` holds a bridge that predates paging to the same bound, so one
/// poll never exceeds the host's emit limit (it counts emits, not bytes).
/// Asking for less than the ceiling keeps a single tick cheap and lets the
/// cursor advance every poll while a large backlog drains (WI#850).
const MESSAGES_PAGE_LIMIT: usize = 64;

#[derive(Debug, Clone, PartialEq, Eq)]
struct RuntimeConfig {
    display_name: String,
    bridge_url: String,
    xmpp_jid: String,
    xmpp_password: String,
    dm_policy: String,
    allow_from: Vec<String>,
    rooms: Vec<String>,
    encrypted_rooms: Vec<String>,
    allow_plaintext_fallback: bool,
    max_messages_per_hour: u32,
    max_delayed_message_age_secs: u64,
    muc_history_max_stanzas: u32,
    resource: Option<String>,
    device_id: u32,
    omemo_store_dir: Option<String>,
    polling_enabled: bool,
    poll_interval_ms: u32,
}

#[derive(Debug, Serialize)]
struct ConfigureRequest {
    jid: String,
    password: String,
    dm_policy: String,
    allow_from: Vec<String>,
    allow_rooms: Vec<String>,
    encrypted_rooms: Vec<String>,
    device_id: u32,
    omemo_store_dir: Option<String>,
    allow_plaintext_fallback: bool,
    max_messages_per_hour: u32,
    max_delayed_message_age_secs: u64,
    muc_history_max_stanzas: u32,
    resource: Option<String>,
}

#[derive(Debug, Deserialize)]
struct PollResponse {
    cursor: u64,
    #[serde(default)]
    messages: Vec<BridgeIncomingMessage>,
}

#[derive(Debug, Deserialize)]
struct BridgeIncomingMessage {
    user_id: String,
    #[serde(default)]
    sender_id: Option<String>,
    user_name: Option<String>,
    content: String,
    thread_id: Option<String>,
    metadata_json: String,
    #[serde(default)]
    attachments: Vec<BridgeIncomingAttachment>,
}

#[derive(Debug, Deserialize)]
struct BridgeIncomingAttachment {
    filename: String,
    mime_type: String,
    data_base64: String,
}

#[derive(Debug, Serialize)]
struct SendRequest {
    target: String,
    content: String,
    metadata_json: String,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    attachments: Vec<SendAttachment>,
}

#[derive(Debug, Serialize)]
struct SendAttachment {
    filename: String,
    mime_type: String,
    data_base64: String,
}

struct XmppChannel;

impl Guest for XmppChannel {
    fn on_start(config_json: String) -> Result<ChannelConfig, String> {
        channel_host::workspace_write(CONFIG_PATH, &config_json)
            .map_err(|e| format!("failed to persist channel config: {e}"))?;

        let parsed = parse_runtime_config(&config_json);
        let config = match parsed {
            Ok(config) => {
                if let Err(err) = ensure_bridge_configured(&config) {
                    channel_host::log(
                        channel_host::LogLevel::Warn,
                        &format!("XMPP bridge configure failed during on_start: {}", err),
                    );
                }
                config
            }
            Err(err) => {
                channel_host::log(
                    channel_host::LogLevel::Warn,
                    &format!("XMPP channel is not fully configured yet: {}", err),
                );
                return Ok(ChannelConfig {
                    display_name: "XMPP".to_string(),
                    http_endpoints: Vec::new(),
                    poll: Some(PollConfig {
                        interval_ms: DEFAULT_POLL_INTERVAL_MS,
                        enabled: false,
                    }),
                });
            }
        };

        Ok(ChannelConfig {
            display_name: config.display_name.clone(),
            http_endpoints: Vec::new(),
            poll: Some(PollConfig {
                interval_ms: config.poll_interval_ms,
                enabled: config.polling_enabled,
            }),
        })
    }

    fn on_http_request(_req: IncomingHttpRequest) -> OutgoingHttpResponse {
        json_response(
            404,
            serde_json::json!({"error": "xmpp channel does not expose webhooks"}),
        )
    }

    fn on_poll() {
        let Ok(config) = load_runtime_config() else {
            return;
        };
        if !config.polling_enabled {
            return;
        }
        if let Err(err) = ensure_bridge_configured(&config) {
            channel_host::log(
                channel_host::LogLevel::Warn,
                &format!("XMPP bridge configure failed during poll: {}", err),
            );
            return;
        }

        let cursor = read_cursor();
        let url = format!(
            "{}/v1/messages?cursor={}&limit={}",
            trim_base_url(&config.bridge_url),
            cursor,
            MESSAGES_PAGE_LIMIT
        );
        let response: PollResponse = match request_json("GET", &url, None) {
            Ok(body) => match serde_json::from_slice(&body) {
                Ok(value) => value,
                Err(err) => {
                    channel_host::log(
                        channel_host::LogLevel::Error,
                        &format!("Failed to parse XMPP bridge poll response: {}", err),
                    );
                    return;
                }
            },
            Err(err) => {
                channel_host::log(
                    channel_host::LogLevel::Warn,
                    &format!("XMPP bridge poll failed: {}", err),
                );
                return;
            }
        };

        let (take, new_cursor) = bounded_page(response.cursor, response.messages.len());
        for message in response.messages.into_iter().take(take) {
            let inbound_attachments = decode_inbound_attachments(message.attachments);
            let sender_id = message.sender_id.unwrap_or(message.user_id);
            channel_host::emit_message(&EmittedMessage {
                user_id: sender_id,
                user_name: message.user_name,
                content: message.content,
                thread_id: message.thread_id,
                metadata_json: normalize_metadata_json(&message.metadata_json),
                attachments: inbound_attachments,
            });
        }

        if let Err(err) = write_cursor(new_cursor) {
            channel_host::log(
                channel_host::LogLevel::Warn,
                &format!("Failed to persist XMPP bridge cursor: {}", err),
            );
        }
    }

    fn on_respond(response: AgentResponse) -> Result<(), String> {
        let config = load_runtime_config()?;
        let attachments = convert_attachments(&response.attachments);
        send_message_via_bridge(
            &config,
            response.metadata_json,
            response.content,
            attachments,
        )
    }

    fn on_broadcast(user_id: String, response: AgentResponse) -> Result<(), String> {
        let config = load_runtime_config()?;
        let attachments = convert_attachments(&response.attachments);
        let metadata_json = if response.metadata_json.trim().is_empty() {
            serde_json::json!({ "xmpp_target": user_id }).to_string()
        } else {
            response.metadata_json
        };
        send_message_via_bridge(&config, metadata_json, response.content, attachments)
    }

    fn on_status(update: StatusUpdate) {
        if metadata_is_groupchat(&update.metadata_json) {
            return;
        }

        let Some(message) = render_status_message(&update) else {
            return;
        };

        let Ok(config) = load_runtime_config() else {
            return;
        };
        if let Err(err) =
            send_message_via_bridge(&config, update.metadata_json.clone(), message, Vec::new())
        {
            channel_host::log(
                channel_host::LogLevel::Debug,
                &format!("Failed to send XMPP status update: {}", err),
            );
        }
    }

    fn on_shutdown() {}
}

fn load_runtime_config() -> Result<RuntimeConfig, String> {
    let config_json = channel_host::workspace_read(CONFIG_PATH)
        .ok_or_else(|| "xmpp runtime config is unavailable".to_string())?;
    parse_runtime_config(&config_json)
}

fn parse_runtime_config(config_json: &str) -> Result<RuntimeConfig, String> {
    let value: serde_json::Value = serde_json::from_str(config_json)
        .map_err(|e| format!("invalid XMPP channel config JSON: {}", e))?;

    let xmpp_jid = read_required_string(&value, "xmpp_jid")
        .ok_or_else(|| "xmpp_jid is required".to_string())?;
    let xmpp_password = read_required_string(&value, "xmpp_password")
        .ok_or_else(|| "xmpp_password is required".to_string())?;

    Ok(RuntimeConfig {
        display_name: read_required_string(&value, "display_name")
            .unwrap_or_else(|| "XMPP".to_string()),
        bridge_url: read_required_string(&value, "bridge_url")
            .unwrap_or_else(|| DEFAULT_BRIDGE_URL.to_string()),
        xmpp_jid,
        xmpp_password,
        dm_policy: read_required_string(&value, "dm_policy")
            .unwrap_or_else(|| "allowlist".to_string()),
        allow_from: read_string_list(&value, "allow_from"),
        rooms: read_string_list(&value, "rooms"),
        encrypted_rooms: read_string_list(&value, "encrypted_rooms"),
        allow_plaintext_fallback: read_bool(&value, "allow_plaintext_fallback").unwrap_or(true),
        max_messages_per_hour: read_u32(&value, "max_messages_per_hour").unwrap_or(0),
        max_delayed_message_age_secs: read_u64(&value, "max_delayed_message_age_secs")
            .unwrap_or(DEFAULT_MAX_DELAYED_MESSAGE_AGE_SECS),
        muc_history_max_stanzas: read_u32(&value, "muc_history_max_stanzas")
            .unwrap_or(DEFAULT_MUC_HISTORY_MAX_STANZAS),
        resource: read_optional_string(&value, "resource"),
        device_id: read_u32(&value, "device_id").unwrap_or(0),
        omemo_store_dir: read_optional_string(&value, "omemo_store_dir"),
        polling_enabled: read_bool(&value, "polling_enabled").unwrap_or(true),
        poll_interval_ms: read_u32(&value, "poll_interval_ms")
            .unwrap_or(DEFAULT_POLL_INTERVAL_MS)
            .max(DEFAULT_POLL_INTERVAL_MS),
    })
}

fn ensure_bridge_configured(config: &RuntimeConfig) -> Result<(), String> {
    let url = format!("{}/v1/configure", trim_base_url(&config.bridge_url));
    let request = ConfigureRequest {
        jid: config.xmpp_jid.clone(),
        password: config.xmpp_password.clone(),
        dm_policy: config.dm_policy.clone(),
        allow_from: config.allow_from.clone(),
        allow_rooms: config.rooms.clone(),
        encrypted_rooms: config.encrypted_rooms.clone(),
        device_id: config.device_id,
        omemo_store_dir: config.omemo_store_dir.clone(),
        allow_plaintext_fallback: config.allow_plaintext_fallback,
        max_messages_per_hour: config.max_messages_per_hour,
        max_delayed_message_age_secs: config.max_delayed_message_age_secs,
        muc_history_max_stanzas: config.muc_history_max_stanzas,
        resource: config.resource.clone(),
    };

    let payload = serde_json::to_vec(&request)
        .map_err(|e| format!("failed to serialize XMPP bridge configure request: {}", e))?;
    request_json("POST", &url, Some(payload)).map(|_| ())
}

fn send_message_via_bridge(
    config: &RuntimeConfig,
    metadata_json: String,
    content: String,
    attachments: Vec<SendAttachment>,
) -> Result<(), String> {
    ensure_bridge_configured(config)?;
    let target = target_from_metadata_json(&metadata_json)
        .ok_or_else(|| "missing xmpp_target in response metadata".to_string())?;
    let url = format!("{}/v1/messages/send", trim_base_url(&config.bridge_url));
    let request = SendRequest {
        target,
        content,
        metadata_json: normalize_metadata_json(&metadata_json),
        attachments,
    };
    let payload = serde_json::to_vec(&request)
        .map_err(|e| format!("failed to serialize XMPP bridge send request: {}", e))?;
    request_json("POST", &url, Some(payload)).map(|_| ())
}

/// Decode base64-encoded inbound attachments from the bridge, store their data,
/// and return WIT InboundAttachment records for emission.
///
/// Takes ownership of the attachments Vec so that each attachment's base64 string
/// is consumed and can be freed immediately after decoding — minimizing peak
/// WASM linear memory usage during attachment-heavy polls.
fn decode_inbound_attachments(
    attachments: Vec<BridgeIncomingAttachment>,
) -> Vec<InboundAttachment> {
    attachments
        .into_iter()
        .filter_map(|att| {
            let BridgeIncomingAttachment {
                filename,
                mime_type,
                data_base64,
            } = att;

            let data = match base64::engine::general_purpose::STANDARD.decode(&data_base64) {
                Ok(d) => d,
                Err(e) => {
                    channel_host::log(
                        channel_host::LogLevel::Warn,
                        &format!(
                            "Failed to decode base64 for attachment '{}': {}",
                            filename, e
                        ),
                    );
                    return None;
                }
            };

            let id = format!("oob-{}", filename);
            let size = data.len() as u64;
            if let Err(e) = channel_host::store_attachment_data(&id, &data) {
                channel_host::log(
                    channel_host::LogLevel::Warn,
                    &format!("Failed to store attachment data for '{}': {}", filename, e),
                );
                return None;
            }

            Some(InboundAttachment {
                id,
                mime_type,
                filename: Some(filename),
                size_bytes: Some(size),
                source_url: None,
                storage_key: None,
                extracted_text: None,
                extras_json: String::new(),
            })
        })
        .collect()
}

/// Convert host-provided WIT attachments into base64-encoded bridge attachments.
fn convert_attachments(attachments: &[Attachment]) -> Vec<SendAttachment> {
    attachments
        .iter()
        .map(|attachment| SendAttachment {
            filename: attachment.filename.clone(),
            mime_type: attachment.mime_type.clone(),
            data_base64: base64::engine::general_purpose::STANDARD.encode(&attachment.data),
        })
        .collect()
}

fn request_json(method: &str, url: &str, body: Option<Vec<u8>>) -> Result<Vec<u8>, String> {
    let headers = serde_json::json!({ "Content-Type": "application/json" }).to_string();
    let response = channel_host::http_request(method, url, &headers, body.as_deref(), None)
        .map_err(|e| format!("bridge request failed: {}", e))?;

    if response.status / 100 != 2 {
        // Keep the numeric status but drop the untrusted bridge body: it
        // flows into forwarded log records (WI#1191).
        return Err(bridge_error_for_status(response.status));
    }

    Ok(response.body)
}

/// Build the bridge error for a non-2xx status, without the response body.
///
/// Split from [`request_json`] so the sanitization rule (WI#1191: numeric
/// status survives, untrusted relay body does not) is unit-testable without
/// the WASM host imports.
fn bridge_error_for_status(status: u16) -> String {
    format!("bridge request returned HTTP {status} (body omitted)")
}

/// How many messages of a poll response to process this tick, and the cursor
/// to persist after them.
///
/// A bridge that predates paging ignores `limit` and returns its whole backlog
/// with its newest cursor. Emitting all of it would overflow the host's
/// per-callback emit limit, which drops the excess while the persisted cursor
/// still moves past it (WI#850). Bridge cursors are consecutive per queued
/// message, and a response ends at its own cursor (the last message returned,
/// or for an old bridge its newest message), so message `i` of `n` carries
/// `response_cursor - (n - 1 - i)`. Process at most one page and persist the
/// cursor of the last processed message; the next poll returns the rest.
fn bounded_page(response_cursor: u64, message_count: usize) -> (usize, u64) {
    if message_count <= MESSAGES_PAGE_LIMIT {
        return (message_count, response_cursor);
    }
    let deferred = (message_count - MESSAGES_PAGE_LIMIT) as u64;
    (
        MESSAGES_PAGE_LIMIT,
        response_cursor.saturating_sub(deferred),
    )
}

fn read_cursor() -> u64 {
    channel_host::workspace_read(CURSOR_PATH)
        .and_then(|value| value.trim().parse::<u64>().ok())
        .unwrap_or(0)
}

fn write_cursor(cursor: u64) -> Result<(), String> {
    channel_host::workspace_write(CURSOR_PATH, &cursor.to_string())
}

fn target_from_metadata_json(metadata_json: &str) -> Option<String> {
    let metadata: serde_json::Value = serde_json::from_str(metadata_json).ok()?;
    metadata
        .get("xmpp_target")
        .and_then(|value| value.as_str())
        .map(|value| value.to_string())
        .or_else(|| {
            metadata
                .get("xmpp_room")
                .and_then(|value| value.as_str())
                .map(|value| value.to_string())
        })
}

fn metadata_is_groupchat(metadata_json: &str) -> bool {
    let Ok(metadata) = serde_json::from_str::<serde_json::Value>(metadata_json) else {
        return false;
    };
    metadata
        .get("xmpp_type")
        .and_then(|value| value.as_str())
        .is_some_and(|value| value == "groupchat")
}

fn render_status_message(update: &StatusUpdate) -> Option<String> {
    match update.status {
        StatusType::ApprovalNeeded
        | StatusType::AuthRequired
        | StatusType::AuthCompleted
        | StatusType::ExternalWaiting
        | StatusType::JobStarted => Some(update.message.clone()),
        // Tool-activity progress. These only reach the guest when the host
        // `tool_activity` flag routes them, so render them when received.
        StatusType::ToolStarted | StatusType::ToolCompleted | StatusType::ToolResult => {
            Some(update.message.clone())
        }
        StatusType::Status => {
            let trimmed = update.message.trim();
            if trimmed.eq_ignore_ascii_case("done")
                || trimmed.eq_ignore_ascii_case("awaiting approval")
                || trimmed.eq_ignore_ascii_case("rejected")
            {
                None
            } else {
                Some(update.message.clone())
            }
        }
        _ => None,
    }
}

fn normalize_metadata_json(metadata_json: &str) -> String {
    serde_json::from_str::<serde_json::Value>(metadata_json)
        .map(|value| value.to_string())
        .unwrap_or_else(|_| "{}".to_string())
}

fn trim_base_url(base: &str) -> String {
    base.trim_end_matches('/').to_string()
}

fn read_required_string(value: &serde_json::Value, key: &str) -> Option<String> {
    read_optional_string(value, key).filter(|value| !value.trim().is_empty())
}

fn read_optional_string(value: &serde_json::Value, key: &str) -> Option<String> {
    value.get(key).and_then(|value| match value {
        serde_json::Value::String(text) => Some(text.clone()),
        serde_json::Value::Number(number) => Some(number.to_string()),
        serde_json::Value::Bool(boolean) => Some(boolean.to_string()),
        _ => None,
    })
}

fn read_bool(value: &serde_json::Value, key: &str) -> Option<bool> {
    value.get(key).and_then(|value| match value {
        serde_json::Value::Bool(boolean) => Some(*boolean),
        serde_json::Value::String(text) => match text.trim().to_ascii_lowercase().as_str() {
            "true" | "1" | "yes" | "on" => Some(true),
            "false" | "0" | "no" | "off" => Some(false),
            _ => None,
        },
        _ => None,
    })
}

fn read_u64(value: &serde_json::Value, key: &str) -> Option<u64> {
    value.get(key).and_then(|value| match value {
        serde_json::Value::Number(number) => number.as_u64(),
        serde_json::Value::String(text) => text.trim().parse::<u64>().ok(),
        _ => None,
    })
}

fn read_u32(value: &serde_json::Value, key: &str) -> Option<u32> {
    value.get(key).and_then(|value| match value {
        serde_json::Value::Number(number) => {
            number.as_u64().and_then(|value| u32::try_from(value).ok())
        }
        serde_json::Value::String(text) => text.trim().parse::<u32>().ok(),
        _ => None,
    })
}

fn read_string_list(value: &serde_json::Value, key: &str) -> Vec<String> {
    match value.get(key) {
        Some(serde_json::Value::String(text)) => text
            .split(',')
            .map(|entry| entry.trim().to_string())
            .filter(|entry| !entry.is_empty())
            .collect(),
        Some(serde_json::Value::Array(values)) => values
            .iter()
            .filter_map(|value| value.as_str().map(|value| value.trim().to_string()))
            .filter(|value| !value.is_empty())
            .collect(),
        _ => Vec::new(),
    }
}

fn json_response(status: u16, value: serde_json::Value) -> OutgoingHttpResponse {
    let body = serde_json::to_vec(&value).unwrap_or_default();
    let headers = serde_json::json!({ "Content-Type": "application/json" });
    OutgoingHttpResponse {
        status,
        headers_json: headers.to_string(),
        body,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bridge_errors_keep_ordinal_and_drop_body() {
        // WI#1191: the numeric status must survive into forwarded log
        // records while the untrusted bridge body is omitted.
        assert_eq!(
            bridge_error_for_status(500),
            "bridge request returned HTTP 500 (body omitted)"
        );
    }

    #[test]
    fn replay_controls_have_safe_defaults_and_accept_overrides() {
        let defaults =
            parse_runtime_config(r#"{"xmpp_jid":"bot@example.com","xmpp_password":"fixture"}"#)
                .expect("default config parses");
        assert_eq!(defaults.max_delayed_message_age_secs, 3600);
        assert_eq!(defaults.muc_history_max_stanzas, 0);

        let custom = parse_runtime_config(
            r#"{"xmpp_jid":"bot@example.com","xmpp_password":"fixture","max_delayed_message_age_secs":"120","muc_history_max_stanzas":4}"#,
        )
        .expect("custom config parses");
        assert_eq!(custom.max_delayed_message_age_secs, 120);
        assert_eq!(custom.muc_history_max_stanzas, 4);
    }

    #[test]
    fn bounded_page_passes_a_current_bridge_page_through() {
        assert_eq!(
            bounded_page(100, MESSAGES_PAGE_LIMIT),
            (MESSAGES_PAGE_LIMIT, 100)
        );
        assert_eq!(bounded_page(10, 10), (10, 10));
        assert_eq!(
            bounded_page(7, 0),
            (0, 7),
            "an empty page keeps the response cursor"
        );
    }

    #[test]
    fn bounded_page_defers_the_rest_of_an_old_bridge_backlog() {
        // An old bridge returns all 150 queued messages (cursors 1..=150) with
        // its newest cursor; the guest processes 64 and persists cursor 64.
        assert_eq!(bounded_page(150, 150), (MESSAGES_PAGE_LIMIT, 64));
        // Cursors 1001..=1150 after an earlier ring: the 64th is 1064.
        assert_eq!(bounded_page(1150, 150), (MESSAGES_PAGE_LIMIT, 1064));
    }

    #[test]
    fn response_routing_prefers_target_and_falls_back_to_room() {
        let direct = serde_json::json!({
            "xmpp_target": "alice@example.org",
            "xmpp_room": "room@conference.example.org",
            "xmpp_type": "chat",
        });
        assert_eq!(
            target_from_metadata_json(&direct.to_string()).as_deref(),
            Some("alice@example.org")
        );

        let room = serde_json::json!({
            "xmpp_room": "room@conference.example.org",
            "xmpp_type": "groupchat",
        });
        assert_eq!(
            target_from_metadata_json(&room.to_string()).as_deref(),
            Some("room@conference.example.org")
        );
        assert!(metadata_is_groupchat(&room.to_string()));
    }

    #[test]
    fn response_routing_rejects_missing_or_invalid_metadata() {
        assert!(target_from_metadata_json("{}").is_none());
        assert!(target_from_metadata_json("not-json").is_none());
    }

    #[test]
    fn tool_activity_statuses_render_their_message() {
        for status in [
            StatusType::ToolStarted,
            StatusType::ToolCompleted,
            StatusType::ToolResult,
        ] {
            let update = StatusUpdate {
                status,
                message: "Tool started: shell".to_string(),
                metadata_json: "{}".to_string(),
            };
            assert_eq!(
                render_status_message(&update).as_deref(),
                Some("Tool started: shell"),
                "tool-activity statuses should render when the host routes them"
            );
        }
    }

    #[test]
    fn thinking_status_still_dropped() {
        let update = StatusUpdate {
            status: StatusType::Thinking,
            message: "working".to_string(),
            metadata_json: "{}".to_string(),
        };
        assert!(render_status_message(&update).is_none());
    }
}

export!(XmppChannel);
