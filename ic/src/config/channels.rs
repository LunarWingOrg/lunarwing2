use std::collections::HashMap;
use std::path::PathBuf;

use secrecy::SecretString;

use crate::bootstrap::lunarwing_base_dir;
use crate::config::helpers::{optional_env, parse_bool_env, parse_optional_env};
use crate::error::ConfigError;
use crate::settings::Settings;

/// Channel configurations.
#[derive(Debug, Clone)]
pub struct ChannelsConfig {
    pub cli: CliConfig,
    pub http: Option<HttpConfig>,
    pub gateway: Option<GatewayConfig>,
    pub signal: Option<SignalConfig>,
    pub xmpp: Option<XmppConfig>,
    /// Directory containing WASM channel modules (default: ~/.lunarwing/channels/).
    pub wasm_channels_dir: std::path::PathBuf,
    /// Whether WASM channels are enabled.
    pub wasm_channels_enabled: bool,
    /// Per-channel owner user IDs. When set, the channel only responds to this user.
    /// Key: channel name (e.g., "xmpp"), Value: owner user ID.
    pub wasm_channel_owner_ids: HashMap<String, i64>,
    /// Per-channel string actor IDs. Takes precedence over the legacy numeric map.
    pub wasm_channel_owner_actor_ids: HashMap<String, String>,
    /// Per-channel explicit delivery targets for owner-scoped autonomous push.
    ///
    /// Escape hatch for channels whose owner actor ID is unconfigured: without
    /// an explicit target, no inbound message can qualify as the owner, so the
    /// learned routing target is never stamped and push stays dark (WI#1333).
    /// Key: channel name (e.g., "xmpp"), Value: channel-specific target.
    pub wasm_channel_owner_routing_targets: HashMap<String, String>,
    /// Route tool-activity status updates (ToolStarted/ToolCompleted/ToolResult)
    /// to WASM channels. Resolved from `TOOL_ACTIVITY` env or the
    /// `channels.tool_activity` setting; default false.
    pub tool_activity: bool,
}

#[derive(Debug, Clone)]
pub struct CliConfig {
    pub enabled: bool,
}

#[derive(Debug, Clone)]
pub struct HttpConfig {
    pub host: String,
    pub port: u16,
    pub webhook_secret: Option<SecretString>,
    pub user_id: String,
}

/// Web gateway configuration.
#[derive(Debug, Clone)]
pub struct GatewayConfig {
    pub host: String,
    pub port: u16,
    /// Bearer token for authentication. Random hex generated at startup if unset.
    pub auth_token: Option<String>,
    /// Whether the web gateway loads the mascot widget and its assets.
    pub mascot_enabled: bool,
    /// WebSocket ping interval in seconds (default: 30).
    pub ws_ping_interval_secs: u64,
    /// WebSocket idle timeout in seconds (default: 120).
    pub ws_idle_timeout_secs: u64,
}

/// Signal channel configuration (signal-cli daemon HTTP/JSON-RPC).
#[derive(Debug, Clone)]
pub struct SignalConfig {
    /// Base URL of the signal-cli daemon HTTP endpoint (e.g. `http://127.0.0.1:8080`).
    pub http_url: String,
    /// Signal account identifier (E.164 phone number, e.g. `+1234567890`).
    pub account: String,
    /// Users allowed to interact with the bot in DMs.
    ///
    /// Each entry is one of:
    /// - `*` — allow everyone
    /// - E.164 phone number (e.g. `+1234567890`)
    /// - bare UUID (e.g. `a1b2c3d4-e5f6-7890-abcd-ef1234567890`)
    /// - `uuid:<id>` prefix form (e.g. `uuid:a1b2c3d4-e5f6-7890-abcd-ef1234567890`)
    ///
    /// An empty list denies all senders (secure by default).
    pub allow_from: Vec<String>,
    /// Groups allowed to interact with the bot.
    ///
    /// - Empty list — deny all group messages (DMs only, secure by default).
    /// - `*` — allow all groups.
    /// - Specific group IDs — allow only those groups.
    pub allow_from_groups: Vec<String>,
    /// DM policy: "open", "allowlist", or "pairing". Default: "pairing".
    ///
    /// - "open" — allow all DM senders (ignores allow_from for DMs)
    /// - "allowlist" — only allow senders in allow_from list
    /// - "pairing" — allowlist + send pairing reply to unknown users
    pub dm_policy: String,
    /// Group policy: "allowlist", "open", or "disabled". Default: "allowlist".
    ///
    /// - "disabled" — deny all group messages
    /// - "allowlist" — check allow_from_groups and group_allow_from
    /// - "open" — accept all group messages (respects allow_from_groups for group ID)
    pub group_policy: String,
    /// Allow list for group message senders. If empty, inherits from allow_from.
    pub group_allow_from: Vec<String>,
    /// Skip messages that contain only attachments (no text).
    pub ignore_attachments: bool,
    /// Skip story messages.
    pub ignore_stories: bool,
}

/// XMPP channel configuration with OMEMO encryption.
#[derive(Debug, Clone)]
pub struct XmppConfig {
    /// XMPP JID, e.g. `bot@example.com`.
    pub jid: String,
    /// Account password.
    pub password: secrecy::SecretString,
    /// Allowed sender bare JIDs for DMs. `*` = open. Default: own JID only.
    pub allow_from: Vec<String>,
    /// DM policy: "allowlist", "open", or "pairing". Default: "allowlist".
    pub dm_policy: String,
    /// Allowed MUC room JIDs. `*` = open. Empty = deny all group messages.
    pub allow_rooms: Vec<String>,
    /// Rooms that must use encrypted groupchat handling.
    pub encrypted_rooms: Vec<String>,
    /// OMEMO device ID (0 = auto-generate on first run).
    pub device_id: u32,
    /// Directory for OMEMO key/session persistence (default: ~/.lunarwing/xmpp/).
    pub omemo_store_dir: std::path::PathBuf,
    /// Fall back to plaintext when no OMEMO bundle is available.
    pub allow_plaintext_fallback: bool,
    /// Maximum outbound XMPP messages per hour (0 = unlimited).
    pub max_messages_per_hour: u32,
    /// Drop XEP-0203 delayed deliveries older than this many seconds (0 = allow all).
    pub max_delayed_message_age_secs: u64,
    /// Maximum MUC history stanzas requested on join (0 = no history).
    pub muc_history_max_stanzas: u32,
}

impl ChannelsConfig {
    pub(crate) fn resolve(settings: &Settings, owner_id: &str) -> Result<Self, ConfigError> {
        if !matches!(optional_env("GATEWAY_USER_TOKENS"), Ok(None)) {
            return Err(ConfigError::InvalidValue {
                key: "GATEWAY_USER_TOKENS".to_string(),
                message: "multi-user gateway authentication is not supported; unset \
                          GATEWAY_USER_TOKENS and use GATEWAY_AUTH_TOKEN for owner access"
                    .to_string(),
            });
        }

        let cs = &settings.channels;

        let http_enabled_by_env =
            optional_env("HTTP_PORT")?.is_some() || optional_env("HTTP_HOST")?.is_some();
        let http = if http_enabled_by_env || cs.http_enabled {
            Some(HttpConfig {
                host: optional_env("HTTP_HOST")?
                    .or_else(|| cs.http_host.clone())
                    .unwrap_or_else(|| "0.0.0.0".to_string()),
                port: parse_optional_env("HTTP_PORT", cs.http_port.unwrap_or(8080))?,
                webhook_secret: optional_env("HTTP_WEBHOOK_SECRET")?.map(SecretString::from),
                user_id: owner_id.to_string(),
            })
        } else {
            None
        };

        let gateway_enabled = parse_bool_env("GATEWAY_ENABLED", cs.gateway_enabled)?;
        let gateway = if gateway_enabled {
            Some(GatewayConfig {
                host: optional_env("GATEWAY_HOST")?
                    .or_else(|| cs.gateway_host.clone())
                    .unwrap_or_else(|| "127.0.0.1".to_string()),
                port: parse_optional_env(
                    "GATEWAY_PORT",
                    cs.gateway_port.unwrap_or(DEFAULT_GATEWAY_PORT),
                )?,
                auth_token: optional_env("GATEWAY_AUTH_TOKEN")?
                    .or_else(|| cs.gateway_auth_token.clone()),
                mascot_enabled: parse_bool_env("MASCOT_ENABLED", false)?,
                ws_ping_interval_secs: parse_optional_env(
                    "WS_PING_INTERVAL_SECS",
                    settings.agent.ws_ping_interval_secs,
                )?,
                ws_idle_timeout_secs: parse_optional_env(
                    "WS_IDLE_TIMEOUT_SECS",
                    settings.agent.ws_idle_timeout_secs,
                )?,
            })
        } else {
            None
        };

        let signal_url = optional_env("SIGNAL_HTTP_URL")?.or_else(|| cs.signal_http_url.clone());
        let signal = if let Some(http_url) = signal_url {
            let account = optional_env("SIGNAL_ACCOUNT")?
                .or_else(|| cs.signal_account.clone())
                .ok_or(ConfigError::InvalidValue {
                    key: "SIGNAL_ACCOUNT".to_string(),
                    message: "SIGNAL_ACCOUNT is required when SIGNAL_HTTP_URL is set".to_string(),
                })?;
            let allow_from =
                match optional_env("SIGNAL_ALLOW_FROM")?.or_else(|| cs.signal_allow_from.clone()) {
                    None => vec![account.clone()],
                    Some(s) => s
                        .split(',')
                        .map(|e| e.trim().to_string())
                        .filter(|s| !s.is_empty())
                        .collect(),
                };
            let dm_policy = optional_env("SIGNAL_DM_POLICY")?
                .or_else(|| cs.signal_dm_policy.clone())
                .unwrap_or_else(|| "pairing".to_string());
            let group_policy = optional_env("SIGNAL_GROUP_POLICY")?
                .or_else(|| cs.signal_group_policy.clone())
                .unwrap_or_else(|| "allowlist".to_string());
            Some(SignalConfig {
                http_url,
                account,
                allow_from,
                allow_from_groups: optional_env("SIGNAL_ALLOW_FROM_GROUPS")?
                    .or_else(|| cs.signal_allow_from_groups.clone())
                    .map(|s| {
                        s.split(',')
                            .map(|e| e.trim().to_string())
                            .filter(|s| !s.is_empty())
                            .collect()
                    })
                    .unwrap_or_default(),
                dm_policy,
                group_policy,
                group_allow_from: optional_env("SIGNAL_GROUP_ALLOW_FROM")?
                    .or_else(|| cs.signal_group_allow_from.clone())
                    .map(|s| {
                        s.split(',')
                            .map(|e| e.trim().to_string())
                            .filter(|s| !s.is_empty())
                            .collect()
                    })
                    .unwrap_or_default(),
                ignore_attachments: optional_env("SIGNAL_IGNORE_ATTACHMENTS")?
                    .map(|s| s.to_lowercase() == "true" || s == "1")
                    .unwrap_or(false),
                ignore_stories: optional_env("SIGNAL_IGNORE_STORIES")?
                    .map(|s| s.to_lowercase() == "true" || s == "1")
                    .unwrap_or(true),
            })
        } else {
            None
        };

        let xmpp_jid = optional_env("XMPP_JID")?.or_else(|| cs.xmpp_jid.clone());
        let xmpp = if let Some(jid) = xmpp_jid {
            let password = optional_env("XMPP_PASSWORD")?
                .or_else(|| cs.xmpp_password.clone())
                .ok_or(ConfigError::InvalidValue {
                    key: "XMPP_PASSWORD".to_string(),
                    message: "XMPP_PASSWORD is required when XMPP_JID is set".to_string(),
                })?;
            let device_id: u32 = parse_optional_env("XMPP_OMEMO_DEVICE_ID", 0u32)?;
            let omemo_store_dir = optional_env("XMPP_OMEMO_STORE_DIR")?
                .map(std::path::PathBuf::from)
                .or_else(|| cs.xmpp_omemo_store_dir.clone())
                .unwrap_or_else(|| lunarwing_base_dir().join("xmpp"));
            let allow_from = optional_env("XMPP_ALLOW_FROM")?
                .or_else(|| cs.xmpp_allow_from.clone())
                .map(|s| {
                    s.split(',')
                        .map(|e| e.trim().to_string())
                        .filter(|s| !s.is_empty())
                        .collect()
                })
                .unwrap_or_else(|| vec![jid.clone()]);
            let dm_policy = optional_env("XMPP_DM_POLICY")?
                .or_else(|| cs.xmpp_dm_policy.clone())
                .unwrap_or_else(|| "allowlist".to_string());
            let allow_rooms: Vec<String> = optional_env("XMPP_ALLOW_ROOMS")?
                .or_else(|| cs.xmpp_allow_rooms.clone())
                .map(|s| {
                    s.split(',')
                        .map(|e| e.trim().to_string())
                        .filter(|s| !s.is_empty())
                        .collect()
                })
                .unwrap_or_default();
            let encrypted_rooms: Vec<String> = optional_env("XMPP_ENCRYPTED_ROOMS")?
                .or_else(|| cs.xmpp_encrypted_rooms.clone())
                .map(|s| {
                    s.split(',')
                        .map(|e| e.trim().to_string())
                        .filter(|s| !s.is_empty())
                        .collect::<Vec<_>>()
                })
                .unwrap_or_default();
            let mut allow_rooms = allow_rooms;
            if !allow_rooms.iter().any(|room| room == "*") {
                for room in &encrypted_rooms {
                    if !allow_rooms
                        .iter()
                        .any(|value: &String| value.eq_ignore_ascii_case(room))
                    {
                        allow_rooms.push(room.clone());
                    }
                }
            }
            let allow_plaintext_fallback = optional_env("XMPP_ALLOW_PLAINTEXT_FALLBACK")?
                .map(|s| s.eq_ignore_ascii_case("true") || s == "1")
                .or(cs.xmpp_allow_plaintext_fallback)
                .unwrap_or(true);
            let max_messages_per_hour = parse_optional_env(
                "XMPP_MAX_MESSAGES_PER_HOUR",
                cs.xmpp_max_messages_per_hour.unwrap_or(0u32),
            )?;
            let max_delayed_message_age_secs =
                parse_optional_env("XMPP_MAX_DELAYED_MESSAGE_AGE_SECS", 3600u64)?;
            let muc_history_max_stanzas = parse_optional_env("XMPP_MUC_HISTORY_MAX_STANZAS", 0u32)?;
            Some(XmppConfig {
                jid,
                password: secrecy::SecretString::from(password),
                allow_from,
                dm_policy,
                allow_rooms,
                encrypted_rooms,
                device_id,
                omemo_store_dir,
                allow_plaintext_fallback,
                max_messages_per_hour,
                max_delayed_message_age_secs,
                muc_history_max_stanzas,
            })
        } else {
            None
        };

        let cli_enabled = parse_bool_env("CLI_ENABLED", cs.cli_enabled)?;

        Ok(Self {
            cli: CliConfig {
                enabled: cli_enabled,
            },
            http,
            gateway,
            signal,
            xmpp,
            wasm_channels_dir: optional_env("WASM_CHANNELS_DIR")?
                .map(PathBuf::from)
                .or_else(|| cs.wasm_channels_dir.clone())
                .unwrap_or_else(default_channels_dir),
            wasm_channels_enabled: parse_bool_env(
                "WASM_CHANNELS_ENABLED",
                cs.wasm_channels_enabled,
            )?,
            wasm_channel_owner_ids: cs.wasm_channel_owner_ids.clone(),
            wasm_channel_owner_actor_ids: cs.wasm_channel_owner_actor_ids.clone(),
            wasm_channel_owner_routing_targets: cs.wasm_channel_owner_routing_targets.clone(),
            tool_activity: parse_bool_env("TOOL_ACTIVITY", cs.tool_activity)?,
        })
    }

    /// Resolve the configured external actor that maps to the instance owner.
    pub fn wasm_channel_owner_actor_id(&self, channel_name: &str) -> Option<String> {
        self.wasm_channel_owner_actor_ids
            .get(channel_name)
            .cloned()
            .or_else(|| {
                self.wasm_channel_owner_ids
                    .get(channel_name)
                    .map(ToString::to_string)
            })
    }

    /// Resolve the explicitly configured owner-scoped push target for a channel.
    ///
    /// Blank values are treated as unset so an operator can clear the escape
    /// hatch without deleting the key.
    pub fn wasm_channel_owner_routing_target(&self, channel_name: &str) -> Option<String> {
        self.wasm_channel_owner_routing_targets
            .get(channel_name)
            .map(|target| target.trim().to_string())
            .filter(|target| !target.is_empty())
    }
}

/// Default gateway port — used both in `resolve()` and as the fallback in
/// other modules that need to construct a gateway URL.
pub const DEFAULT_GATEWAY_PORT: u16 = 3000;

/// Get the default channels directory (~/.lunarwing/channels/).
fn default_channels_dir() -> PathBuf {
    lunarwing_base_dir().join("channels")
}

#[cfg(test)]
mod tests {
    use crate::config::channels::*;
    use crate::config::helpers::lock_env;
    use crate::settings::Settings;

    #[test]
    fn cli_config_fields() {
        let cfg = CliConfig { enabled: true };
        assert!(cfg.enabled);

        let disabled = CliConfig { enabled: false };
        assert!(!disabled.enabled);
    }

    #[test]
    fn http_config_fields() {
        let cfg = HttpConfig {
            host: "0.0.0.0".to_string(),
            port: 8080,
            webhook_secret: None,
            user_id: "http".to_string(),
        };
        assert_eq!(cfg.host, "0.0.0.0");
        assert_eq!(cfg.port, 8080);
        assert!(cfg.webhook_secret.is_none());
        assert_eq!(cfg.user_id, "http");
    }

    #[test]
    fn http_config_with_secret() {
        let cfg = HttpConfig {
            host: "127.0.0.1".to_string(),
            port: 9090,
            webhook_secret: Some(secrecy::SecretString::from("s3cret".to_string())),
            user_id: "webhook-bot".to_string(),
        };
        assert!(cfg.webhook_secret.is_some());
        assert_eq!(cfg.port, 9090);
    }

    #[test]
    fn gateway_config_fields() {
        let cfg = GatewayConfig {
            host: "127.0.0.1".to_string(),
            port: 3000,
            auth_token: Some("tok-abc".to_string()),
            mascot_enabled: false,
            ws_ping_interval_secs: 30,
            ws_idle_timeout_secs: 120,
        };
        assert_eq!(cfg.host, "127.0.0.1");
        assert_eq!(cfg.port, 3000);
        assert_eq!(cfg.auth_token.as_deref(), Some("tok-abc"));
        assert!(!cfg.mascot_enabled);
    }

    #[test]
    fn gateway_config_no_auth_token() {
        let cfg = GatewayConfig {
            host: "0.0.0.0".to_string(),
            port: 3001,
            auth_token: None,
            mascot_enabled: false,
            ws_ping_interval_secs: 30,
            ws_idle_timeout_secs: 120,
        };
        assert!(cfg.auth_token.is_none());
    }

    #[test]
    fn resolve_gateway_mascot_defaults_off_and_accepts_opt_in() {
        let _guard = lock_env();
        // SAFETY: env lock held for the duration of the test.
        unsafe {
            std::env::set_var("GATEWAY_ENABLED", "true");
            std::env::remove_var("MASCOT_ENABLED");
        }

        let settings = Settings::default();
        let cfg = ChannelsConfig::resolve(&settings, "owner").expect("resolve default");
        assert!(!cfg.gateway.expect("gateway config").mascot_enabled);

        // SAFETY: env lock held for the duration of the test.
        unsafe { std::env::set_var("MASCOT_ENABLED", "true") };
        let cfg = ChannelsConfig::resolve(&settings, "owner").expect("resolve opt-in");
        assert!(cfg.gateway.expect("gateway config").mascot_enabled);
    }

    #[test]
    fn signal_config_fields_and_defaults() {
        let cfg = SignalConfig {
            http_url: "http://127.0.0.1:8080".to_string(),
            account: "+1234567890".to_string(),
            allow_from: vec!["+1234567890".to_string()],
            allow_from_groups: vec![],
            dm_policy: "pairing".to_string(),
            group_policy: "allowlist".to_string(),
            group_allow_from: vec![],
            ignore_attachments: false,
            ignore_stories: true,
        };
        assert_eq!(cfg.http_url, "http://127.0.0.1:8080");
        assert_eq!(cfg.account, "+1234567890");
        assert_eq!(cfg.allow_from, vec!["+1234567890"]);
        assert!(cfg.allow_from_groups.is_empty());
        assert_eq!(cfg.dm_policy, "pairing");
        assert_eq!(cfg.group_policy, "allowlist");
        assert!(cfg.group_allow_from.is_empty());
        assert!(!cfg.ignore_attachments);
        assert!(cfg.ignore_stories);
    }

    #[test]
    fn signal_config_open_policies() {
        let cfg = SignalConfig {
            http_url: "http://localhost:7583".to_string(),
            account: "+0000000000".to_string(),
            allow_from: vec!["*".to_string()],
            allow_from_groups: vec!["*".to_string()],
            dm_policy: "open".to_string(),
            group_policy: "open".to_string(),
            group_allow_from: vec![],
            ignore_attachments: true,
            ignore_stories: false,
        };
        assert_eq!(cfg.allow_from, vec!["*"]);
        assert_eq!(cfg.allow_from_groups, vec!["*"]);
        assert_eq!(cfg.dm_policy, "open");
        assert_eq!(cfg.group_policy, "open");
        assert!(cfg.ignore_attachments);
        assert!(!cfg.ignore_stories);
    }

    #[test]
    fn channels_config_fields() {
        let cfg = ChannelsConfig {
            cli: CliConfig { enabled: true },
            http: None,
            gateway: None,
            signal: None,
            xmpp: None,
            wasm_channels_dir: PathBuf::from("/tmp/channels"),
            wasm_channels_enabled: true,
            wasm_channel_owner_ids: HashMap::new(),
            wasm_channel_owner_actor_ids: HashMap::new(),
            wasm_channel_owner_routing_targets: HashMap::new(),
            tool_activity: false,
        };
        assert!(cfg.cli.enabled);
        assert!(cfg.http.is_none());
        assert!(cfg.gateway.is_none());
        assert!(cfg.signal.is_none());
        assert_eq!(cfg.wasm_channels_dir, PathBuf::from("/tmp/channels"));
        assert!(cfg.wasm_channels_enabled);
        assert!(cfg.wasm_channel_owner_ids.is_empty());
    }

    #[test]
    fn channels_config_with_owner_ids() {
        let mut ids = HashMap::new();
        ids.insert("xmpp".to_string(), 12345_i64);
        ids.insert("weechat".to_string(), 67890_i64);

        let cfg = ChannelsConfig {
            cli: CliConfig { enabled: false },
            http: None,
            gateway: None,
            signal: None,
            xmpp: None,
            wasm_channels_dir: PathBuf::from("/opt/channels"),
            wasm_channels_enabled: false,
            wasm_channel_owner_ids: ids,
            wasm_channel_owner_actor_ids: HashMap::new(),
            wasm_channel_owner_routing_targets: HashMap::new(),
            tool_activity: false,
        };
        assert_eq!(cfg.wasm_channel_owner_ids.get("xmpp"), Some(&12345));
        assert_eq!(cfg.wasm_channel_owner_ids.get("weechat"), Some(&67890));
        assert!(!cfg.wasm_channels_enabled);
    }

    #[test]
    fn string_owner_actor_id_takes_precedence_over_legacy_numeric_id() {
        let cfg = ChannelsConfig {
            cli: CliConfig { enabled: false },
            http: None,
            gateway: None,
            signal: None,
            xmpp: None,
            wasm_channels_dir: PathBuf::from("/opt/channels"),
            wasm_channels_enabled: true,
            wasm_channel_owner_ids: HashMap::from([("weechat".to_string(), 12345)]),
            wasm_channel_owner_actor_ids: HashMap::from([(
                "weechat".to_string(),
                "id:alice!user@example".to_string(),
            )]),
            wasm_channel_owner_routing_targets: HashMap::new(),
            tool_activity: false,
        };

        assert_eq!(
            cfg.wasm_channel_owner_actor_id("weechat").as_deref(),
            Some("id:alice!user@example")
        );
    }

    #[test]
    fn owner_routing_target_resolves_and_treats_blank_as_unset() {
        let cfg = ChannelsConfig {
            cli: CliConfig { enabled: false },
            http: None,
            gateway: None,
            signal: None,
            xmpp: None,
            wasm_channels_dir: PathBuf::from("/opt/channels"),
            wasm_channels_enabled: true,
            wasm_channel_owner_ids: HashMap::new(),
            wasm_channel_owner_actor_ids: HashMap::new(),
            wasm_channel_owner_routing_targets: HashMap::from([
                (
                    "xmpp".to_string(),
                    "  room@conference.example  ".to_string(),
                ),
                ("weechat".to_string(), "   ".to_string()),
            ]),
            tool_activity: false,
        };

        assert_eq!(
            cfg.wasm_channel_owner_routing_target("xmpp").as_deref(),
            Some("room@conference.example")
        );
        assert_eq!(cfg.wasm_channel_owner_routing_target("weechat"), None);
        assert_eq!(cfg.wasm_channel_owner_routing_target("darkirc"), None);
    }

    #[test]
    fn numeric_owner_id_remains_a_supported_actor_binding() {
        let mut settings = Settings::default();
        settings
            .channels
            .wasm_channel_owner_ids
            .insert("xmpp".to_string(), 12345);
        let cfg = ChannelsConfig::resolve(&settings, "owner")
            .expect("legacy numeric channel owner config should resolve");

        assert_eq!(
            cfg.wasm_channel_owner_actor_id("xmpp").as_deref(),
            Some("12345")
        );
    }

    #[test]
    fn default_channels_dir_ends_with_channels() {
        let dir = default_channels_dir();
        assert!(
            dir.ends_with("channels"),
            "expected path ending in 'channels', got: {dir:?}"
        );
    }

    #[test]
    fn resolve_uses_settings_channel_values_with_owner_scope_user_ids() {
        let _guard = lock_env();
        let mut settings = Settings::default();
        settings.channels.http_enabled = true;
        settings.channels.http_host = Some("127.0.0.2".to_string());
        settings.channels.http_port = Some(8181);
        settings.channels.gateway_enabled = true;
        settings.channels.gateway_host = Some("127.0.0.3".to_string());
        settings.channels.gateway_port = Some(9191);
        settings.channels.gateway_auth_token = Some("tok".to_string());
        settings.channels.signal_http_url = Some("http://127.0.0.1:8080".to_string());
        settings.channels.signal_account = Some("+15551234567".to_string());
        settings.channels.signal_allow_from = Some("+15551234567,+15557654321".to_string());
        settings.channels.wasm_channels_dir = Some(PathBuf::from("/tmp/settings-channels"));
        settings.channels.wasm_channels_enabled = false;

        let cfg = ChannelsConfig::resolve(&settings, "owner-scope").expect("resolve");

        let http = cfg.http.expect("http config");
        assert_eq!(http.host, "127.0.0.2");
        assert_eq!(http.port, 8181);
        assert_eq!(http.user_id, "owner-scope");

        let gateway = cfg.gateway.expect("gateway config");
        assert_eq!(gateway.host, "127.0.0.3");
        assert_eq!(gateway.port, 9191);
        assert_eq!(gateway.auth_token.as_deref(), Some("tok"));

        let signal = cfg.signal.expect("signal config");
        assert_eq!(signal.account, "+15551234567");
        assert_eq!(signal.allow_from, vec!["+15551234567", "+15557654321"]);

        assert_eq!(
            cfg.wasm_channels_dir,
            PathBuf::from("/tmp/settings-channels")
        );
        assert!(!cfg.wasm_channels_enabled);
    }

    #[test]
    fn resolve_xmpp_dm_policy_from_settings() {
        let _guard = lock_env();
        let mut settings = Settings::default();
        settings.channels.xmpp_jid = Some("bot@example.com".to_string());
        settings.channels.xmpp_password = Some("secret".to_string());
        settings.channels.xmpp_dm_policy = Some("pairing".to_string());
        settings.channels.xmpp_allow_from = Some("alice@example.com".to_string());
        settings.channels.xmpp_encrypted_rooms = Some("room@conference.example.com".to_string());
        settings.channels.xmpp_max_messages_per_hour = Some(6);

        let cfg = ChannelsConfig::resolve(&settings, "owner-scope").expect("resolve");
        let xmpp = cfg.xmpp.expect("xmpp config");

        assert_eq!(xmpp.jid, "bot@example.com");
        assert_eq!(xmpp.dm_policy, "pairing");
        assert_eq!(xmpp.allow_from, vec!["alice@example.com"]);
        assert_eq!(xmpp.allow_rooms, vec!["room@conference.example.com"]);
        assert_eq!(xmpp.encrypted_rooms, vec!["room@conference.example.com"]);
        assert_eq!(xmpp.max_messages_per_hour, 6);
    }

    #[test]
    fn resolve_tool_activity_from_settings_default_off() {
        let _guard = lock_env();
        // SAFETY: env lock held for the duration of the test.
        unsafe { std::env::remove_var("TOOL_ACTIVITY") };

        let settings = Settings::default();
        let cfg = ChannelsConfig::resolve(&settings, "owner").expect("resolve");
        assert!(!cfg.tool_activity);

        let mut settings = Settings::default();
        settings.channels.tool_activity = true;
        let cfg = ChannelsConfig::resolve(&settings, "owner").expect("resolve");
        assert!(cfg.tool_activity);
    }
}
