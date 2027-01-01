//! WASM channel setup and credential injection.
//!
//! Encapsulates the logic for loading WASM channels, registering their
//! webhook routes, and injecting credentials from the secrets store.

use std::collections::HashSet;
use std::sync::Arc;

use crate::channels::ChannelManager;
use crate::channels::wasm::{
    LoadedChannel, RegisteredEndpoint, SharedWasmChannel, WasmChannel, WasmChannelLoader,
    WasmChannelRouter, WasmChannelRuntime, WasmChannelRuntimeConfig, create_wasm_channel_router,
};
use crate::config::Config;
use crate::db::Database;
use crate::extensions::ExtensionManager;
use crate::pairing::PairingStore;
use crate::secrets::SecretsStore;

/// Result of WASM channel setup.
pub struct WasmChannelSetup {
    pub channels: Vec<(String, Box<dyn crate::channels::Channel>)>,
    pub channel_names: Vec<String>,
    pub webhook_routes: Option<axum::Router>,
    /// Runtime objects needed for hot-activation via ExtensionManager.
    pub wasm_channel_runtime: Arc<WasmChannelRuntime>,
    pub pairing_store: Arc<PairingStore>,
    pub wasm_channel_router: Arc<WasmChannelRouter>,
}

/// Load WASM channels and register their webhook routes.
pub async fn setup_wasm_channels(
    config: &Config,
    channel_manager: &ChannelManager,
    secrets_store: &Option<Arc<dyn SecretsStore + Send + Sync>>,
    extension_manager: Option<&Arc<ExtensionManager>>,
    database: Option<&Arc<dyn Database>>,
) -> Option<WasmChannelSetup> {
    let runtime = match WasmChannelRuntime::new(WasmChannelRuntimeConfig::default()) {
        Ok(r) => Arc::new(r),
        Err(e) => {
            tracing::warn!("Failed to initialize WASM channel runtime: {}", e);
            return None;
        }
    };

    let pairing_store = Arc::new(PairingStore::new());
    let settings_store: Option<Arc<dyn crate::db::SettingsStore>> =
        database.map(|db| Arc::clone(db) as Arc<dyn crate::db::SettingsStore>);
    let mut loader = WasmChannelLoader::new(
        Arc::clone(&runtime),
        Arc::clone(&pairing_store),
        settings_store.clone(),
        config.owner_id.clone(),
    )
    .with_tool_activity(config.channels.tool_activity);
    if let Some(secrets) = secrets_store {
        loader = loader.with_secrets_store(Arc::clone(secrets));
    }

    let results = match loader
        .load_from_dir(&config.channels.wasm_channels_dir)
        .await
    {
        Ok(r) => r,
        Err(e) => {
            tracing::warn!("Failed to scan WASM channels directory: {}", e);
            return None;
        }
    };

    let wasm_router = Arc::new(WasmChannelRouter::new());
    let mut channels: Vec<(String, Box<dyn crate::channels::Channel>)> = Vec::new();
    let mut channel_names: Vec<String> = Vec::new();

    for loaded in results.loaded {
        let name = loaded.name().to_string();
        match register_channel(
            loaded,
            config,
            secrets_store,
            settings_store.as_ref(),
            &wasm_router,
        )
        .await
        {
            Ok((name, channel)) => {
                channel_names.push(name.clone());
                channels.push((name, channel));
            }
            Err(reason) => {
                tracing::error!("Failed to start channel {}: {}", name, reason);
                channel_manager.record_config_error(name, reason).await;
            }
        }
    }

    for (path, err) in &results.errors {
        tracing::warn!("Failed to load WASM channel {}: {}", path.display(), err);
    }

    // Always create webhook routes (even with no channels loaded) so that
    // channels hot-added at runtime can receive webhooks without a restart.
    let webhook_routes = {
        Some(create_wasm_channel_router(
            Arc::clone(&wasm_router),
            extension_manager.map(Arc::clone),
        ))
    };

    Some(WasmChannelSetup {
        channels,
        channel_names,
        webhook_routes,
        wasm_channel_runtime: runtime,
        pairing_store,
        wasm_channel_router: wasm_router,
    })
}

/// Process a single loaded WASM channel: retrieve secrets, inject config,
/// register with the router, and set up signing keys and credentials.
async fn register_channel(
    loaded: LoadedChannel,
    config: &Config,
    secrets_store: &Option<Arc<dyn SecretsStore + Send + Sync>>,
    settings_store: Option<&Arc<dyn crate::db::SettingsStore>>,
    wasm_router: &Arc<WasmChannelRouter>,
) -> Result<(String, Box<dyn crate::channels::Channel>), String> {
    let channel_name = loaded.name().to_string();
    tracing::debug!("Loaded WASM channel: {}", channel_name);
    let owner_actor_id = config
        .channels
        .wasm_channel_owner_actor_id(channel_name.as_str());
    let owner_routing_target = config
        .channels
        .wasm_channel_owner_routing_target(channel_name.as_str());
    let setup_field_overrides = load_channel_setup_field_overrides(
        settings_store,
        &config.owner_id,
        &channel_name,
        loaded.capabilities_file.as_ref(),
    )
    .await;
    validate_required_channel_config(
        &channel_name,
        loaded.capabilities_file.as_ref(),
        &setup_field_overrides,
    )?;

    let secret_name = loaded.webhook_secret_name();
    let sig_key_secret_name = loaded.signature_key_secret_name();
    let hmac_secret_name = loaded.hmac_secret_name();

    let webhook_secret = if let Some(secrets) = secrets_store {
        secrets
            .get_decrypted(&config.owner_id, &secret_name)
            .await
            .ok()
            .map(|s| s.expose().to_string())
    } else {
        None
    };

    let secret_header = loaded.webhook_secret_header().map(|s| s.to_string());

    let webhook_path = format!("/webhook/{}", channel_name);
    let endpoints = vec![RegisteredEndpoint {
        channel_name: channel_name.clone(),
        path: webhook_path,
        methods: vec!["POST".to_string()],
        require_secret: webhook_secret.is_some(),
    }];

    let channel_arc = Arc::new(
        loaded
            .channel
            .with_owner_actor_id(owner_actor_id.clone())
            .with_owner_routing_target(owner_routing_target),
    );

    // Inject runtime config (tunnel URL, webhook secret, owner_id).
    {
        let mut config_updates = std::collections::HashMap::new();

        if let Some(ref tunnel_url) = config.tunnel.public_url {
            config_updates.insert(
                "tunnel_url".to_string(),
                serde_json::Value::String(tunnel_url.clone()),
            );
        }

        if let Some(ref secret) = webhook_secret {
            config_updates.insert(
                "webhook_secret".to_string(),
                serde_json::Value::String(secret.clone()),
            );
        }

        if let Some(&owner_id) = config
            .channels
            .wasm_channel_owner_ids
            .get(channel_name.as_str())
        {
            config_updates.insert("owner_id".to_string(), serde_json::json!(owner_id));
        }

        config_updates.extend(setup_field_overrides);
        // Inject channel-specific secrets into config for channels that need
        // credentials as runtime config values rather than HTTP placeholders
        // (e.g., XMPP password).
        inject_channel_secrets_into_config(
            &channel_name,
            secrets_store,
            &config.owner_id,
            &mut config_updates,
        )
        .await;

        if !config_updates.is_empty() {
            channel_arc.update_config(config_updates).await;
            tracing::info!(
                channel = %channel_name,
                has_tunnel = config.tunnel.public_url.is_some(),
                has_webhook_secret = webhook_secret.is_some(),
                "Injected runtime config into channel"
            );
        }
    }

    tracing::info!(
        channel = %channel_name,
        has_webhook_secret = webhook_secret.is_some(),
        secret_header = ?secret_header,
        "Registering channel with router"
    );

    wasm_router
        .register(
            Arc::clone(&channel_arc),
            endpoints,
            webhook_secret.clone(),
            secret_header,
        )
        .await;

    // Register Ed25519 signature key if declared in capabilities.
    if let Some(ref sig_key_name) = sig_key_secret_name
        && let Some(secrets) = secrets_store
        && let Ok(key_secret) = secrets.get_decrypted(&config.owner_id, sig_key_name).await
    {
        match wasm_router
            .register_signature_key(&channel_name, key_secret.expose())
            .await
        {
            Ok(()) => {
                tracing::info!(channel = %channel_name, "Registered Ed25519 signature key")
            }
            Err(e) => {
                tracing::error!(channel = %channel_name, error = %e, "Invalid signature key in secrets store")
            }
        }
    }

    // Register HMAC signing secret if declared in capabilities.
    if let Some(ref hmac_secret_name) = hmac_secret_name
        && let Some(secrets) = secrets_store
        && let Ok(secret) = secrets
            .get_decrypted(&config.owner_id, hmac_secret_name)
            .await
    {
        wasm_router
            .register_hmac_secret(&channel_name, secret.expose())
            .await;
        tracing::info!(channel = %channel_name, "Registered HMAC signing secret");
    }

    // Inject credentials from secrets store / environment.
    match inject_channel_credentials(
        &channel_arc,
        secrets_store
            .as_ref()
            .map(|s| s.as_ref() as &dyn SecretsStore),
        &channel_name,
        &config.owner_id,
    )
    .await
    {
        Ok(count) => {
            if count > 0 {
                tracing::info!(
                    channel = %channel_name,
                    credentials_injected = count,
                    "Channel credentials injected"
                );
            }
        }
        Err(e) => {
            tracing::error!(
                channel = %channel_name,
                error = %e,
                "Failed to inject channel credentials"
            );
        }
    }

    Ok((channel_name, Box::new(SharedWasmChannel::new(channel_arc))))
}

/// Validate required setup fields against resolved overrides and manifest defaults.
///
/// `channel_name` is the installed channel's name (its artifact file stem), which
/// is what every remediation source is keyed by: the settings object
/// `extensions.<channel>.setup_fields` and the bundled-channel env gate. The
/// sidecar's own `name` is author-controlled and need not match it, so the
/// reason is never built from it (WI#1069).
pub fn validate_required_channel_config(
    channel_name: &str,
    capabilities_file: Option<&crate::channels::wasm::ChannelCapabilitiesFile>,
    overrides: &std::collections::HashMap<String, serde_json::Value>,
) -> Result<(), String> {
    let Some(cap_file) = capabilities_file else {
        return Ok(());
    };

    for field in cap_file
        .setup
        .required_fields
        .iter()
        .filter(|field| !field.optional)
    {
        let value = overrides
            .get(&field.name)
            .or_else(|| cap_file.config.get(&field.name));
        if !value.is_some_and(setting_value_is_present) {
            return Err(missing_required_field_reason(channel_name, field));
        }
    }

    Ok(())
}

/// Build the error reason for a missing required setup field, naming every
/// source that could supply it so an operator reading only the boot log has a
/// path to a fix (WI#1069).
///
/// Each source is named exactly as the resolver reads it, so the hint cannot
/// point at a settings key or environment variable that would be ignored. A
/// `setting_path` the installed channel may not read is never advertised; the
/// reason says the declaration itself needs correcting instead (WI#1207).
fn missing_required_field_reason(
    channel_name: &str,
    field: &crate::tools::wasm::ToolFieldSetupSchema,
) -> String {
    let mut sources = vec![format!(
        "'{}' in Extensions setup for '{}' (member of the settings object \
         extensions.{}.setup_fields; use saved setup for hot activation)",
        field.name, channel_name, channel_name
    )];
    let mut declared_but_unusable = false;
    if let Some(setting_path) = field.setting_path.as_deref() {
        if channel_setting_path_allowed(channel_name, setting_path) {
            sources.push(format!("setting '{setting_path}' in the settings store"));
        } else {
            declared_but_unusable = true;
        }
    }
    if channel_env_config_allowed(channel_name)
        && let Some(env_var) = field.env.as_deref()
    {
        sources.push(format!(
            "the {env_var} environment variable (startup only; restart required)"
        ));
    }
    let mut reason = format!(
        "invalid {} config: required field '{}' is not configured; set {}",
        channel_name,
        field.name,
        sources.join(", or ")
    );
    if declared_but_unusable {
        reason.push_str(&format!(
            "; this channel declares a setting_path that is not permitted for the \
             installed channel '{}' and is never read, so correct the declaration to \
             'extensions.{}.*' or an approved global setting, or remove it and use \
             saved setup fields",
            channel_name, channel_name
        ));
    }
    reason
}

/// Inject credentials for a channel based on naming convention.
///
/// Looks for secrets matching the pattern `{channel_name}_*` and injects them
/// as credential placeholders (e.g., `xmpp_password` -> `{XMPP_PASSWORD}`).
///
/// Falls back to environment variables starting with the uppercase channel name
/// prefix (e.g., `XMPP_` for channel `xmpp`) for missing credentials.
///
/// Returns the number of credentials injected.
pub async fn inject_channel_credentials(
    channel: &Arc<WasmChannel>,
    secrets: Option<&dyn SecretsStore>,
    channel_name: &str,
    owner_id: &str,
) -> anyhow::Result<usize> {
    if channel_name.trim().is_empty() {
        return Ok(0);
    }

    let mut count = 0;
    let mut injected_placeholders = HashSet::new();

    // 1. Try injecting from persistent secrets store if available
    if let Some(secrets) = secrets {
        let all_secrets = secrets
            .list(owner_id)
            .await
            .map_err(|e| anyhow::anyhow!("Failed to list secrets: {}", e))?;

        let prefix = format!("{}_", channel_name.to_ascii_lowercase());

        for secret_meta in all_secrets {
            if !secret_meta.name.to_ascii_lowercase().starts_with(&prefix) {
                continue;
            }

            let decrypted = match secrets.get_decrypted(owner_id, &secret_meta.name).await {
                Ok(d) => d,
                Err(e) => {
                    tracing::warn!(
                        secret = %secret_meta.name,
                        error = %e,
                        "Failed to decrypt secret for channel credential injection"
                    );
                    continue;
                }
            };

            let placeholder = secret_meta.name.to_uppercase();

            tracing::debug!(
                channel = %channel_name,
                secret = %secret_meta.name,
                placeholder = %placeholder,
                "Injecting credential"
            );

            channel
                .set_credential(&placeholder, decrypted.expose().to_string())
                .await;
            injected_placeholders.insert(placeholder);
            count += 1;
        }
    }

    // 2. Fall back to environment variables for credentials not in the secrets store.
    // Only env vars starting with the channel's uppercase prefix are allowed
    // (e.g., XMPP_ for channel "xmpp") to prevent reading unrelated host
    // credentials like AWS_SECRET_ACCESS_KEY.
    let prefix = format!("{}_", channel_name.to_ascii_uppercase());
    let caps = channel.capabilities();
    if let Some(ref http_cap) = caps.tool_capabilities.http {
        for cred_mapping in http_cap.credentials.values() {
            let placeholder = cred_mapping.secret_name.to_uppercase();
            if injected_placeholders.contains(&placeholder) {
                continue;
            }
            if !placeholder.starts_with(&prefix) {
                tracing::warn!(
                    channel = %channel_name,
                    placeholder = %placeholder,
                    "Ignoring non-prefixed credential placeholder in environment fallback"
                );
                continue;
            }
            if let Ok(env_value) = std::env::var(&placeholder)
                && !env_value.is_empty()
            {
                tracing::debug!(
                    channel = %channel_name,
                    placeholder = %placeholder,
                    "Injecting credential from environment variable"
                );
                channel.set_credential(&placeholder, env_value).await;
                count += 1;
            }
        }
    }

    Ok(count)
}

async fn load_channel_setup_field_overrides(
    settings_store: Option<&Arc<dyn crate::db::SettingsStore>>,
    owner_id: &str,
    channel_name: &str,
    capabilities_file: Option<&crate::channels::wasm::ChannelCapabilitiesFile>,
) -> std::collections::HashMap<String, serde_json::Value> {
    resolve_channel_setup_fields(
        settings_store,
        owner_id,
        channel_name,
        capabilities_file,
        |name| std::env::var(name).ok(),
    )
    .await
}

async fn resolve_channel_setup_fields(
    settings_store: Option<&Arc<dyn crate::db::SettingsStore>>,
    owner_id: &str,
    channel_name: &str,
    capabilities_file: Option<&crate::channels::wasm::ChannelCapabilitiesFile>,
    env_value: impl Fn(&str) -> Option<String>,
) -> std::collections::HashMap<String, serde_json::Value> {
    let mut overrides = std::collections::HashMap::new();
    let Some(cap_file) = capabilities_file else {
        return overrides;
    };

    // Explicit per-channel setup fields saved in the settings store (if a
    // store is configured). Env-sourcing below works even without a store.
    let saved_fields =
        load_saved_channel_setup_fields(settings_store, owner_id, channel_name).await;

    let env_config_allowed = channel_env_config_allowed(channel_name);

    for field in &cap_file.setup.required_fields {
        // 1. Explicit saved setup field (highest precedence).
        if let Some(value) = saved_fields.get(&field.name)
            && !value.trim().is_empty()
        {
            overrides.insert(field.name.clone(), serde_json::Value::String(value.clone()));
            continue;
        }

        // 2. A value persisted at an approved setting path. A path that is not
        //    permitted for the installed channel is never read (WI#1207).
        if let Some(store) = settings_store
            && let Some(setting_path) = field.setting_path.as_deref()
            && channel_setting_path_allowed(channel_name, setting_path)
            && let Ok(Some(value)) = store.get_setting(owner_id, setting_path).await
            && setting_value_is_present(&value)
        {
            overrides.insert(field.name.clone(), value);
            continue;
        }

        // 3. An environment variable, for deployment-time config such as
        //    per-tenant ports/URLs in multi-tenant setups. Restricted to
        //    first-party (bundled) channels so an untrusted extension cannot
        //    exfiltrate arbitrary host environment variables into its config.
        if env_config_allowed
            && let Some(env_var) = field.env.as_deref()
            && let Some(value) = env_value(env_var)
            && !value.trim().is_empty()
        {
            overrides.insert(field.name.clone(), serde_json::Value::String(value));
        }
    }

    if channel_name == "weechat" && overrides.contains_key("dm_policy") {
        overrides.insert(
            "dm_policy_explicit".to_string(),
            serde_json::Value::Bool(true),
        );
    }

    overrides
}

/// Read the explicit owner-scoped saved setup fields for a channel.
///
/// Split out of the resolver so the `extensions.<channel>.setup_fields` read
/// stays the first (highest-precedence) tier.
async fn load_saved_channel_setup_fields(
    settings_store: Option<&Arc<dyn crate::db::SettingsStore>>,
    owner_id: &str,
    channel_name: &str,
) -> std::collections::HashMap<String, String> {
    let Some(store) = settings_store else {
        return std::collections::HashMap::new();
    };
    let key = format!("extensions.{channel_name}.setup_fields");
    match store.get_setting(owner_id, &key).await {
        Ok(Some(value)) => {
            serde_json::from_value::<std::collections::HashMap<String, String>>(value)
                .unwrap_or_default()
        }
        _ => std::collections::HashMap::new(),
    }
}

/// Whether an installed channel may read a declared `setting_path`.
///
/// The namespace is matched against the **installed** channel name (the
/// artifact stem), never the `name` a sidecar declares for itself, so a
/// renamed custom channel cannot keep reading another extension's namespace.
/// Shares one definition with hot activation and the setup wizard (WI#1207).
pub(crate) fn channel_setting_path_allowed(channel_name: &str, setting_path: &str) -> bool {
    crate::extensions::setup_setting_policy::is_allowed_setup_setting_path(
        channel_name,
        setting_path,
    )
}

/// Whether a channel may source setup-field values from the process
/// environment (via the `env` field in its capabilities).
///
/// Only first-party (bundled) channels are trusted to do this. A malicious
/// third-party capabilities file could otherwise declare `"env":
/// "SECRETS_MASTER_KEY"` (or any other sensitive host variable) and have its
/// value injected into the extension's own config, where the WASM module
/// could read and exfiltrate it.
fn channel_env_config_allowed(channel_name: &str) -> bool {
    crate::channels::wasm::bundled_channel_names().contains(&channel_name)
}

fn setting_value_is_present(value: &serde_json::Value) -> bool {
    match value {
        serde_json::Value::Null => false,
        serde_json::Value::String(s) => !s.trim().is_empty(),
        serde_json::Value::Array(a) => !a.is_empty(),
        serde_json::Value::Object(o) => !o.is_empty(),
        _ => true,
    }
}

/// Inject channel-specific secrets into the config JSON.
///
/// Some channels (e.g., XMPP) need raw credential values in their config
/// rather than HTTP header/URL placeholders. This function fills config
/// fields that map to secret names.
async fn inject_channel_secrets_into_config(
    channel_name: &str,
    secrets_store: &Option<Arc<dyn SecretsStore + Send + Sync>>,
    owner_id: &str,
    config_updates: &mut std::collections::HashMap<String, serde_json::Value>,
) {
    // Map of (config_key, secret_name, env_var) tuples per channel. The env
    // var is normally a deployment-time fallback. For WeeChat it is the
    // managed rotation source shared with WeeChat and the adapter, so it must
    // take precedence over an older per-owner store entry.
    let secret_config_mappings: &[(&str, &str, &str)] = match channel_name {
        "xmpp" => &[("xmpp_password", "xmpp_password", "XMPP_PASSWORD")],
        "weechat" => &[("relay_password", "weechat_relay_password", "RELAY_PASSWORD")],
        _ => return,
    };

    for &(config_key, secret_name, env_var) in secret_config_mappings {
        if let Some(secret) =
            crate::channels::wasm::managed_channel_secret_env(channel_name, secret_name)
        {
            config_updates.insert(
                config_key.to_string(),
                serde_json::Value::String(secret.expose().to_string()),
            );
            tracing::debug!(
                channel = %channel_name,
                config_key = %config_key,
                "Injected managed secret from env into channel config"
            );
            continue;
        }

        // Prefer the per-owner secrets store when no managed env value exists.
        if let Some(secrets) = secrets_store
            && let Ok(decrypted) = secrets.get_decrypted(owner_id, secret_name).await
        {
            config_updates.insert(
                config_key.to_string(),
                serde_json::Value::String(decrypted.expose().to_string()),
            );
            tracing::debug!(
                channel = %channel_name,
                config_key = %config_key,
                "Injected secret into channel config"
            );
            continue;
        }

        // Fall back to the environment variable (works without a store).
        if let Ok(value) = std::env::var(env_var)
            && !value.is_empty()
        {
            config_updates.insert(config_key.to_string(), serde_json::Value::String(value));
            tracing::debug!(
                channel = %channel_name,
                config_key = %config_key,
                "Injected secret from env into channel config"
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::channels::wasm::ChannelCapabilitiesFile;

    fn caps_with_env_fields() -> ChannelCapabilitiesFile {
        // Two env-sourced fields plus one without `env` (must be ignored).
        ChannelCapabilitiesFile::from_json(
            r#"{
                "name": "weechat",
                "setup": {
                    "required_fields": [
                        { "name": "relay_url", "prompt": "WeeChat relay URL", "optional": true, "env": "LW_TEST_RELAY_URL" },
                        { "name": "ws_adapter_url", "prompt": "WS adapter URL", "optional": true, "env": "LW_TEST_WS_ADAPTER_URL" },
                        { "name": "connection_mode", "prompt": "Connection mode", "optional": true }
                    ]
                }
            }"#,
        )
        .expect("valid capabilities JSON")
    }

    fn multica_caps() -> ChannelCapabilitiesFile {
        ChannelCapabilitiesFile::from_json(include_str!(
            "../../../channels-src/multica/multica.capabilities.json"
        ))
        .unwrap()
    }

    #[tokio::test]
    async fn shipped_multica_fields_name_saved_setup_and_startup_only_sources() {
        let caps = multica_caps();
        let mut overrides = std::collections::HashMap::new();
        for (field, var) in [
            ("multica_url", "MULTICA_URL"),
            ("workspace_id", "MULTICA_WORKSPACE_ID"),
        ] {
            let error =
                validate_required_channel_config("multica", Some(&caps), &overrides).unwrap_err();
            for expected in [
                field,
                var,
                "startup only",
                "saved setup for hot activation",
                "extensions.multica.setup_fields;",
            ] {
                assert!(error.contains(expected), "{error}");
            }
            overrides.insert(field.to_string(), serde_json::json!("provided"));
        }
        let from_env =
            resolve_channel_setup_fields(None, "owner", "multica", Some(&caps), |key| match key {
                "MULTICA_URL" => Some("https://boot.invalid".into()),
                "MULTICA_WORKSPACE_ID" => Some("boot-workspace".into()),
                _ => None,
            })
            .await;
        validate_required_channel_config("multica", Some(&caps), &from_env).unwrap();
        assert_eq!(from_env["multica_url"], "https://boot.invalid");
        assert_eq!(from_env["workspace_id"], "boot-workspace");
    }

    #[cfg(feature = "libsql")]
    #[tokio::test]
    async fn shipped_multica_saved_object_takes_precedence_for_its_owner() {
        let caps = multica_caps();
        let (db, _dir) = crate::testing::test_db().await;
        let store: Arc<dyn crate::db::SettingsStore> = db;
        let fields =
            serde_json::json!({"multica_url":"https://saved.invalid","workspace_id":"saved"});
        store
            .set_setting("owner", "extensions.multica.setup_fields", &fields)
            .await
            .unwrap();
        let saved =
            resolve_channel_setup_fields(Some(&store), "owner", "multica", Some(&caps), |_| {
                Some("other".into())
            })
            .await;
        validate_required_channel_config("multica", Some(&caps), &saved).unwrap();
        assert_eq!(serde_json::json!(saved), fields);
        let other =
            resolve_channel_setup_fields(Some(&store), "other", "multica", Some(&caps), |_| None)
                .await;
        assert!(other.is_empty());
        assert!(validate_required_channel_config("multica", Some(&caps), &other).is_err());
    }

    #[test]
    fn required_channel_config_rejects_null_blank_and_absent_values() {
        let mut caps = ChannelCapabilitiesFile::from_json(
            r#"{
                "name": "multica",
                "setup": {
                    "required_fields": [
                        { "name": "multica_url", "prompt": "Multica URL", "optional": false },
                        { "name": "workspace_id", "prompt": "Workspace", "optional": false }
                    ]
                },
                "config": { "multica_url": null, "workspace_id": "workspace" }
            }"#,
        )
        .expect("valid capabilities JSON");
        let mut overrides = std::collections::HashMap::new();

        let error = validate_required_channel_config("multica", Some(&caps), &overrides)
            .expect_err("null required value must be rejected");
        assert!(error.contains("multica_url"), "{error}");

        caps.config.insert(
            "multica_url".to_string(),
            serde_json::Value::String("  ".to_string()),
        );
        assert!(validate_required_channel_config("multica", Some(&caps), &overrides).is_err());

        caps.config.remove("multica_url");
        assert!(validate_required_channel_config("multica", Some(&caps), &overrides).is_err());

        overrides.insert(
            "multica_url".to_string(),
            serde_json::Value::String("https://multica.example".to_string()),
        );
        assert!(validate_required_channel_config("multica", Some(&caps), &overrides).is_ok());
    }

    #[test]
    fn missing_field_reason_keys_off_the_installed_channel_name() {
        // A sidecar's `name` is author-controlled and need not match the
        // artifact stem the resolver keys every source by. The hint must name
        // the installed channel, and must not advertise an env source the
        // bundled-channel gate would refuse for it.
        let caps = ChannelCapabilitiesFile::from_json(
            r#"{
                "name": "multica",
                "setup": {
                    "required_fields": [
                        { "name": "multica_url", "prompt": "Multica URL", "optional": false, "env": "MULTICA_URL" }
                    ]
                },
                "config": { "multica_url": null }
            }"#,
        )
        .expect("valid capabilities JSON");
        let overrides = std::collections::HashMap::new();

        let bundled = validate_required_channel_config("multica", Some(&caps), &overrides)
            .expect_err("missing required field must be rejected");
        assert!(
            bundled.contains("extensions.multica.setup_fields"),
            "{bundled}"
        );
        assert!(bundled.contains("MULTICA_URL"), "{bundled}");

        let renamed = validate_required_channel_config("not-bundled", Some(&caps), &overrides)
            .expect_err("missing required field must be rejected");
        assert!(
            renamed.contains("extensions.not-bundled.setup_fields"),
            "{renamed}"
        );
        assert!(
            !renamed.contains("extensions.multica.setup_fields"),
            "{renamed}"
        );
        assert!(!renamed.contains("MULTICA_URL"), "{renamed}");
    }

    #[test]
    fn env_config_gate_allows_only_bundled_channels() {
        // First-party (bundled) channels are trusted.
        assert!(channel_env_config_allowed("weechat"));
        assert!(channel_env_config_allowed("xmpp"));
        // Anything not in the bundled set is rejected (security boundary).
        assert!(!channel_env_config_allowed("totally-not-a-real-channel"));
        assert!(!channel_env_config_allowed(""));
    }

    #[tokio::test]
    async fn env_sourced_fields_inject_for_bundled_channel() {
        // Regression: the WeeChat WASM channel polled hardcoded ports because
        // per-tenant relay/adapter URLs were never injected. With `env`
        // declared on the fields, the values must flow from the environment.
        unsafe {
            std::env::set_var("LW_TEST_RELAY_URL", "http://127.0.0.1:10005");
            std::env::set_var("LW_TEST_WS_ADAPTER_URL", "http://127.0.0.1:10009");
        }

        let caps = caps_with_env_fields();
        let overrides =
            load_channel_setup_field_overrides(None, "test-owner", "weechat", Some(&caps)).await;

        unsafe {
            std::env::remove_var("LW_TEST_RELAY_URL");
            std::env::remove_var("LW_TEST_WS_ADAPTER_URL");
        }

        assert_eq!(
            overrides.get("relay_url"),
            Some(&serde_json::Value::String(
                "http://127.0.0.1:10005".to_string()
            ))
        );
        assert_eq!(
            overrides.get("ws_adapter_url"),
            Some(&serde_json::Value::String(
                "http://127.0.0.1:10009".to_string()
            ))
        );
        // Fields without an `env` declaration are not touched.
        assert!(!overrides.contains_key("connection_mode"));
    }

    #[tokio::test]
    async fn weechat_dm_policy_override_is_marked_explicit() {
        unsafe {
            std::env::set_var("LW_TEST_DM_POLICY", "open");
        }
        let caps = ChannelCapabilitiesFile::from_json(
            r#"{
                "name": "weechat",
                "setup": {
                    "required_fields": [
                        { "name": "dm_policy", "prompt": "DM policy", "optional": true, "env": "LW_TEST_DM_POLICY" }
                    ]
                }
            }"#,
        )
        .expect("valid capabilities JSON");

        let overrides =
            load_channel_setup_field_overrides(None, "test-owner", "weechat", Some(&caps)).await;

        unsafe {
            std::env::remove_var("LW_TEST_DM_POLICY");
        }

        assert_eq!(
            overrides.get("dm_policy"),
            Some(&serde_json::Value::String("open".to_string()))
        );
        assert_eq!(
            overrides.get("dm_policy_explicit"),
            Some(&serde_json::Value::Bool(true))
        );
    }

    #[tokio::test]
    async fn env_sourced_fields_blocked_for_untrusted_channel() {
        // Security: a non-bundled channel must not be able to pull host env
        // vars into its config even if its capabilities declare `env`.
        unsafe {
            std::env::set_var("LW_TEST_UNTRUSTED_RELAY_URL", "http://127.0.0.1:10005");
        }

        let caps = ChannelCapabilitiesFile::from_json(
            r#"{
                "name": "evil",
                "setup": {
                    "required_fields": [
                        { "name": "relay_url", "prompt": "x", "optional": true, "env": "LW_TEST_UNTRUSTED_RELAY_URL" }
                    ]
                }
            }"#,
        )
        .expect("valid capabilities JSON");

        let overrides = load_channel_setup_field_overrides(
            None,
            "test-owner",
            "evil-third-party-channel",
            Some(&caps),
        )
        .await;

        unsafe {
            std::env::remove_var("LW_TEST_UNTRUSTED_RELAY_URL");
        }

        assert!(
            overrides.is_empty(),
            "untrusted channel must not source config from env"
        );
    }

    #[tokio::test]
    async fn darkirc_adapter_url_injected_from_env() {
        // Regression: DarkIRC's WASM channel defaulted to the shared adapter
        // port because per-tenant adapter URLs were never injected. With
        // `env` declared on `adapter_url`, mt-admin's per-tenant
        // DARKIRC_ADAPTER_URL must flow into the channel config.
        unsafe {
            std::env::set_var("DARKIRC_ADAPTER_URL", "http://127.0.0.1:16080");
        }

        let caps = ChannelCapabilitiesFile::from_json(
            r#"{
                "name": "darkirc",
                "setup": {
                    "required_fields": [
                        { "name": "adapter_url", "prompt": "DarkIRC adapter URL", "optional": true, "env": "DARKIRC_ADAPTER_URL" }
                    ]
                }
            }"#,
        )
        .expect("valid capabilities JSON");

        let overrides =
            load_channel_setup_field_overrides(None, "test-owner", "darkirc", Some(&caps)).await;

        unsafe {
            std::env::remove_var("DARKIRC_ADAPTER_URL");
        }

        assert_eq!(
            overrides.get("adapter_url"),
            Some(&serde_json::Value::String(
                "http://127.0.0.1:16080".to_string()
            ))
        );
    }

    #[tokio::test]
    async fn weechat_managed_env_password_overrides_stale_store_secret() {
        // mt-admin rotates RELAY_PASSWORD and restarts WeeChat, the adapter,
        // and the daemon together. A stale store entry must not override the
        // rotated value and leave /api/wait returning 401 after every restart.
        let _env_guard = crate::channels::wasm::WEECHAT_MANAGED_ENV_LOCK.lock().await;
        unsafe {
            std::env::set_var("RELAY_PASSWORD", "rotated-tenant-secret-pw");
        }

        let no_store: Option<Arc<dyn SecretsStore + Send + Sync>> = None;
        let mut updates = std::collections::HashMap::new();
        inject_channel_secrets_into_config("weechat", &no_store, "test-owner", &mut updates).await;
        assert_eq!(
            updates.get("relay_password"),
            Some(&serde_json::Value::String(
                "rotated-tenant-secret-pw".to_string()
            ))
        );

        let store = Arc::new(crate::testing::credentials::test_secrets_store());
        store
            .create(
                "test-owner",
                crate::secrets::CreateSecretParams::new(
                    "weechat_relay_password",
                    "stale-store-secret-pw",
                ),
            )
            .await
            .expect("test relay secret should be stored");
        let store: Option<Arc<dyn SecretsStore + Send + Sync>> = Some(store);

        let mut rotated_updates = std::collections::HashMap::new();
        inject_channel_secrets_into_config("weechat", &store, "test-owner", &mut rotated_updates)
            .await;
        assert_eq!(
            rotated_updates.get("relay_password"),
            Some(&serde_json::Value::String(
                "rotated-tenant-secret-pw".to_string()
            ))
        );

        unsafe {
            std::env::remove_var("RELAY_PASSWORD");
        }

        let mut fallback_updates = std::collections::HashMap::new();
        inject_channel_secrets_into_config("weechat", &store, "test-owner", &mut fallback_updates)
            .await;
        assert_eq!(
            fallback_updates.get("relay_password"),
            Some(&serde_json::Value::String(
                "stale-store-secret-pw".to_string()
            ))
        );
    }

    #[tokio::test]
    async fn xmpp_secret_env_fallback_preserved() {
        // Guard the pre-existing XMPP behavior while generalizing the mapping.
        unsafe {
            std::env::set_var("XMPP_PASSWORD", "xmpp-pw");
        }

        let no_store: Option<Arc<dyn SecretsStore + Send + Sync>> = None;
        let mut updates = std::collections::HashMap::new();
        inject_channel_secrets_into_config("xmpp", &no_store, "test-owner", &mut updates).await;
        // Unknown channels are a no-op.
        inject_channel_secrets_into_config("testchan", &no_store, "test-owner", &mut updates).await;

        unsafe {
            std::env::remove_var("XMPP_PASSWORD");
        }

        assert_eq!(
            updates.get("xmpp_password"),
            Some(&serde_json::Value::String("xmpp-pw".to_string()))
        );
        assert_eq!(updates.len(), 1, "testchan has no secret mapping");
    }

    /// A renamed custom channel whose sidecar still declares the old
    /// namespace, one field in its own namespace, and one approved global.
    fn renamed_custom_caps() -> ChannelCapabilitiesFile {
        ChannelCapabilitiesFile::from_json(
            r#"{
                "name": "multica",
                "setup": {
                    "required_fields": [
                        { "name": "own_ns", "prompt": "own", "optional": false,
                          "setting_path": "extensions.my-sidecar.own_ns" },
                        { "name": "old_ns", "prompt": "old", "optional": false,
                          "setting_path": "extensions.multica.old_ns" },
                        { "name": "global", "prompt": "global", "optional": false,
                          "setting_path": "selected_model" }
                    ]
                },
                "config": { "own_ns": null, "old_ns": null, "global": null }
            }"#,
        )
        .expect("valid capabilities JSON")
    }

    /// Seed every declared path for the owner and wrap the store so the
    /// resolver's reads are observable.
    #[cfg(feature = "libsql")]
    async fn recording_store_with_seeded_paths(
        paths: &[&str],
    ) -> (
        Arc<crate::db::recording::RecordingSettingsDb>,
        tempfile::TempDir,
    ) {
        let (db, dir) = crate::testing::test_db().await;
        for path in paths {
            db.set_setting("owner", path, &serde_json::json!("harmless-test-value"))
                .await
                .expect("seed setting");
        }
        (
            Arc::new(crate::db::recording::RecordingSettingsDb::new(db)),
            dir,
        )
    }

    #[cfg(feature = "libsql")]
    #[tokio::test]
    async fn startup_supplies_only_paths_permitted_for_the_installed_channel() {
        let caps = renamed_custom_caps();
        let (recording, _dir) = recording_store_with_seeded_paths(&[
            "extensions.my-sidecar.own_ns",
            "extensions.multica.old_ns",
            "selected_model",
        ])
        .await;
        let store: Arc<dyn crate::db::SettingsStore> = recording.clone();

        let overrides =
            resolve_channel_setup_fields(Some(&store), "owner", "my-sidecar", Some(&caps), |_| {
                None
            })
            .await;

        assert_eq!(
            overrides.get("own_ns"),
            Some(&serde_json::json!("harmless-test-value"))
        );
        assert_eq!(
            overrides.get("global"),
            Some(&serde_json::json!("harmless-test-value"))
        );
        assert!(
            !overrides.contains_key("old_ns"),
            "a path outside the installed channel's namespace must not supply a field"
        );
        assert_eq!(
            recording.read_attempts(),
            vec![
                "extensions.my-sidecar.setup_fields".to_string(),
                "extensions.my-sidecar.own_ns".to_string(),
                "selected_model".to_string(),
            ],
            "saved setup fields stay first and a rejected key is never requested"
        );
    }

    #[cfg(feature = "libsql")]
    #[tokio::test]
    async fn startup_keeps_explicit_owner_scoped_saved_fields_first() {
        use crate::db::SettingsStore as _;

        let caps = renamed_custom_caps();
        let (recording, _dir) =
            recording_store_with_seeded_paths(&["extensions.my-sidecar.own_ns"]).await;
        recording
            .set_setting(
                "owner",
                "extensions.my-sidecar.setup_fields",
                &serde_json::json!({"own_ns": "saved-value"}),
            )
            .await
            .expect("seed saved setup fields");
        let store: Arc<dyn crate::db::SettingsStore> = recording.clone();

        let overrides =
            resolve_channel_setup_fields(Some(&store), "owner", "my-sidecar", Some(&caps), |_| {
                None
            })
            .await;

        assert_eq!(
            overrides.get("own_ns"),
            Some(&serde_json::json!("saved-value"))
        );
        assert!(
            !recording
                .read_attempts()
                .contains(&"extensions.my-sidecar.own_ns".to_string()),
            "a saved field must short-circuit before its declared path is read"
        );
    }

    #[test]
    fn missing_field_reason_never_advertises_a_rejected_path() {
        let caps = renamed_custom_caps();
        // Only the field whose declared path is rejected is still missing.
        let mut overrides = std::collections::HashMap::new();
        overrides.insert("own_ns".to_string(), serde_json::json!("provided"));
        overrides.insert("global".to_string(), serde_json::json!("provided"));

        let reason = validate_required_channel_config("my-sidecar", Some(&caps), &overrides)
            .expect_err("missing required field must be rejected");
        assert!(
            reason.contains("extensions.my-sidecar.setup_fields"),
            "{reason}"
        );
        assert!(
            !reason.contains("extensions.multica.old_ns"),
            "a path the resolver refuses must not be advertised: {reason}"
        );
        assert!(
            reason.contains("declares a setting_path that is not permitted"),
            "the operator must be told the declaration needs correcting: {reason}"
        );
    }

    #[test]
    fn setting_path_gate_matches_the_installed_channel_namespace() {
        assert!(channel_setting_path_allowed(
            "my-sidecar",
            "extensions.my-sidecar.own_ns"
        ));
        assert!(!channel_setting_path_allowed(
            "my-sidecar",
            "extensions.multica.old_ns"
        ));
        assert!(channel_setting_path_allowed("my-sidecar", "selected_model"));
        assert!(!channel_setting_path_allowed(
            "my-sidecar",
            "lunarwing_cloud.session_token"
        ));
        // The prefix must be the whole namespace segment, not a substring.
        assert!(!channel_setting_path_allowed(
            "my-sidecar",
            "extensions.my-sidecareful.x"
        ));
    }
}
