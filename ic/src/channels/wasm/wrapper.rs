//! WASM channel wrapper implementing the Channel trait.
//!
//! Wraps a prepared WASM channel module and provides the Channel interface.
//! Each callback (on_start, on_http_request, on_poll, on_respond) creates
//! a fresh WASM instance for isolation.
//!
//! # Architecture
//!
//! ```text
//! ┌──────────────────────────────────────────────────────────────┐
//! │                    WasmChannel                               │
//! │                                                              │
//! │   ┌─────────────┐   call_on_*   ┌──────────────────────┐    │
//! │   │   Channel   │ ────────────> │   execute_callback   │    │
//! │   │    Trait    │               │   (fresh instance)   │    │
//! │   └─────────────┘               └──────────┬───────────┘    │
//! │                                            │                 │
//! │                                            ▼                 │
//! │   ┌──────────────────────────────────────────────────────┐  │
//! │   │               ChannelStoreData                       │  │
//! │   │  ┌─────────────┐  ┌──────────────────────────────┐   │  │
//! │   │  │   limiter   │  │      ChannelHostState        │   │  │
//! │   │  └─────────────┘  │  - emitted_messages          │   │  │
//! │   │                   │  - pending_writes            │   │  │
//! │   │                   │  - base HostState (logging)  │   │  │
//! │   │                   └──────────────────────────────┘   │  │
//! │   └──────────────────────────────────────────────────────┘  │
//! └──────────────────────────────────────────────────────────────┘
//! ```

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use tokio::sync::{RwLock, mpsc, oneshot, watch};
use tokio_stream::wrappers::ReceiverStream;
use uuid::Uuid;
use wasmtime::Store;
use wasmtime::component::{Linker, ResourceTable};
use wasmtime_wasi::{WasiCtx, WasiCtxBuilder, WasiCtxView, WasiView};

use crate::channels::wasm::capabilities::ChannelCapabilities;
use crate::channels::wasm::error::WasmChannelError;
use crate::channels::wasm::host::{
    ChannelEmitRateLimiter, ChannelHostState, ChannelWorkspaceStore, EmittedMessage,
    PendingWorkspaceWrite,
};
use crate::channels::wasm::router::RegisteredEndpoint;
use crate::channels::wasm::runtime::{PreparedChannelModule, WasmChannelRuntime};
use crate::channels::wasm::schema::ChannelConfig;
use crate::channels::{
    Channel, IncomingMessage, MessageLifecycle, MessageStream, OutgoingResponse, StatusUpdate,
};
use crate::error::ChannelError;
use crate::pairing::PairingStore;
use crate::safety::LeakDetector;
use crate::secrets::SecretsStore;
use crate::tools::wasm::credential_injector::{
    InjectedCredentials, host_matches_pattern, inject_credential,
};
use crate::tools::wasm::http_security::{
    RedactionNeedle, collect_capped_response_body, private_http_targets_allowed,
    push_credential_needles, redact_cross_field_echoes, redact_text_with_needles,
    replace_all_bytes, sort_redaction_needles, vet_http_target,
};
#[cfg(test)]
use crate::tools::wasm::http_security::{encoded_spellings, form_encode_secret};
use crate::tools::wasm::{EPOCH_TICK_INTERVAL, LogLevel, WasmResourceLimiter};

// Generate component model bindings from the WIT file
wasmtime::component::bindgen!({
    path: "wit/channel.wit",
    world: "sandboxed-channel",
    with: {
        // Use our own store data type
    },
});

/// Pre-resolved credential for host-based injection.
///
/// Resolved before each WASM execution from the managed deployment environment
/// or by decrypting secrets from the store. Applied per-request by matching the
/// URL host against `host_patterns`, keeping host credentials out of guest-authored requests.
#[derive(Clone)]
struct ResolvedHostCredential {
    /// Host patterns this credential applies to (e.g., "api.example.com").
    host_patterns: Vec<String>,
    /// Headers to add to matching requests (e.g., "Authorization: Bearer ...").
    headers: HashMap<String, String>,
    /// Query parameters to add to matching requests.
    query_params: HashMap<String, String>,
    /// Raw secret value for redaction in error messages.
    secret_value: String,
}

type SharedBridgeOrigins = Arc<std::sync::RwLock<Vec<String>>>;

const BRIDGE_ORIGIN_KEYS: [&str; 5] = [
    "bridge_url",
    "adapter_url",
    "relay_url",
    "ws_adapter_url",
    "multica_url",
];

fn configured_bridge_origins(config_json: &str) -> Vec<String> {
    let Ok(config) = serde_json::from_str::<HashMap<String, serde_json::Value>>(config_json) else {
        return Vec::new();
    };
    let mut origins: Vec<String> = BRIDGE_ORIGIN_KEYS
        .iter()
        .filter_map(|key| config.get(*key))
        .filter_map(serde_json::Value::as_str)
        .filter_map(loopback_bridge_origin)
        .collect();
    origins.sort();
    origins.dedup();
    origins
}

fn loopback_bridge_origin(raw_url: &str) -> Option<String> {
    let url = url::Url::parse(raw_url).ok()?;
    if !matches!(url.scheme(), "http" | "https")
        || !url.username().is_empty()
        || url.password().is_some()
    {
        return None;
    }
    let loopback = match url.host() {
        Some(url::Host::Domain(host)) => host.eq_ignore_ascii_case("localhost"),
        Some(url::Host::Ipv4(address)) => address.is_loopback(),
        Some(url::Host::Ipv6(address)) => address.is_loopback(),
        None => false,
    };
    loopback.then(|| url.origin().ascii_serialization())
}

fn matches_bridge_origin(raw_url: &str, allowed_origins: &[String]) -> bool {
    url::Url::parse(raw_url).ok().is_some_and(|url| {
        url.username().is_empty()
            && url.password().is_none()
            && allowed_origins
                .iter()
                .any(|origin| origin == &url.origin().ascii_serialization())
    })
}

fn epoch_millis() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

fn is_weechat_wait_endpoint(channel_name: &str, method: &str, raw_url: &str) -> bool {
    channel_name == "weechat"
        && method.eq_ignore_ascii_case("GET")
        && url::Url::parse(raw_url)
            .ok()
            .is_some_and(|url| url.path() == "/api/wait")
}

/// Safe to log separately from the guest error, which can quote short
/// values that are not host credentials.
#[derive(Debug)]
enum HttpFailure {
    RequestPolicy,
    RateLimit,
    RequestScan,
    Target,
    Client,
    Method,
    Transport,
    ResponseBody,
    ResponseScan,
    ResponsePolicy,
}

/// Store data for WASM channel execution.
///
/// Contains the resource limiter, channel-specific host state, and WASI context.
struct ChannelStoreData {
    limiter: WasmResourceLimiter,
    host_state: ChannelHostState,
    wasi: WasiCtx,
    table: ResourceTable,
    /// Injected credentials for URL substitution (e.g., bot tokens).
    /// Keys are placeholder names like "XMPP_PASSWORD".
    credentials: HashMap<String, String>,
    /// Pre-resolved credentials for automatic host-based injection.
    /// Applied per-request by matching the URL host against host_patterns.
    host_credentials: Vec<ResolvedHostCredential>,
    /// Pairing store for DM pairing (guest access control).
    pairing_store: Arc<PairingStore>,
    /// Dedicated tokio runtime for HTTP requests, lazily initialized.
    /// Reused across multiple `http_request` calls within one execution.
    http_runtime: Option<tokio::runtime::Runtime>,
    /// Explicit global escape hatch, captured at construction so tests never
    /// mutate process-wide environment state.
    allow_private_ips: bool,
    /// Exact configured loopback bridge origins exempt from the private guard.
    allowed_bridge_origins: SharedBridgeOrigins,
    /// Whether the most recent exchange had a credential injected
    /// (placeholder or host credential); scopes the identity-encoding
    /// request and the opaque-body refusal (HJ-1/HQ-2 parity).
    last_http_exchange_had_credentials: bool,
    /// Whether this callback received HTTP 401 from the long-poll endpoint.
    wait_auth_rejected: bool,
}

impl ChannelStoreData {
    fn new(
        memory_limit: u64,
        channel_name: &str,
        capabilities: ChannelCapabilities,
        credentials: HashMap<String, String>,
        host_credentials: Vec<ResolvedHostCredential>,
        pairing_store: Arc<PairingStore>,
    ) -> Self {
        // Create a minimal WASI context (no filesystem, no env vars for security)
        let wasi = WasiCtxBuilder::new().build();

        Self {
            limiter: WasmResourceLimiter::new(memory_limit),
            host_state: ChannelHostState::new(channel_name, capabilities),
            wasi,
            table: ResourceTable::new(),
            credentials,
            host_credentials,
            pairing_store,
            http_runtime: None,
            allow_private_ips: private_http_targets_allowed(),
            allowed_bridge_origins: Arc::new(std::sync::RwLock::new(Vec::new())),
            last_http_exchange_had_credentials: false,
            wait_auth_rejected: false,
        }
    }

    fn with_bridge_origins(mut self, origins: SharedBridgeOrigins) -> Self {
        self.allowed_bridge_origins = origins;
        self
    }

    /// Inject credentials into a string by replacing placeholders.
    ///
    /// Replaces patterns like `{XMPP_PASSWORD}` or `{API_TOKEN}`
    /// with actual values from the injected credentials map. This allows WASM
    /// channels to reference credentials without ever seeing the actual values.
    ///
    /// Works on URLs, headers, or any string with credential placeholders.
    fn inject_credentials(&self, input: &str, context: &str) -> String {
        let mut result = input.to_string();

        tracing::debug!(
            context = %context,
            credential_count = self.credentials.len(),
            credential_names = ?self.credentials.keys().collect::<Vec<_>>(),
            "Injecting credentials"
        );

        // Replace all known placeholders from the credentials map
        for (name, value) in &self.credentials {
            let placeholder = format!("{{{}}}", name);
            if result.contains(&placeholder) {
                tracing::debug!(
                    placeholder = %placeholder,
                    context = %context,
                    "Found and replacing credential placeholder"
                );
                result = result.replace(&placeholder, value);
            }
        }

        // Check if any placeholders remain (indicates missing credential)
        if result.contains('{') && result.contains('}') {
            // Only warn if it looks like an unresolved placeholder (not JSON braces)
            let brace_pattern = regex::Regex::new(r"\{[A-Z_]+\}").ok();
            if let Some(re) = brace_pattern
                && re.is_match(&result)
            {
                tracing::warn!(
                    context = %context,
                    "String may contain unresolved credential placeholders"
                );
            }
        }

        result
    }

    fn redaction_needles(&self) -> Vec<RedactionNeedle> {
        let mut needles = Vec::new();
        for (name, value) in &self.credentials {
            push_credential_needles(&mut needles, value, &format!("[REDACTED:{name}]"));
        }
        for cred in &self.host_credentials {
            for value in host_credential_needles(cred) {
                push_credential_needles(&mut needles, value, "[REDACTED:host_credential]");
            }
        }
        sort_redaction_needles(&mut needles);
        needles
    }

    /// Replace injected credential values with `[REDACTED]` in text.
    /// Longest-first ordering keeps one credential nested inside another from
    /// leaving a visible remainder (WI#432).
    fn redact_credentials(&self, text: &str) -> String {
        redact_text_with_needles(text, &self.redaction_needles())
    }

    /// Byte-level credential scrub for response bodies, including the raw,
    /// URL/form, URL-parser, JSON-string and hexadecimal spellings (WI#432).
    fn redact_credential_bytes(&self, mut bytes: Vec<u8>) -> Vec<u8> {
        for needle in self.redaction_needles() {
            replace_all_bytes(
                &mut bytes,
                needle.value.as_bytes(),
                needle.marker.as_bytes(),
            );
        }
        bytes
    }

    /// Redact credentials from a serialized headers map at the field level.
    /// Cross-field echoes replace both complete values before per-field
    /// scrubbing, so neither side of a split secret survives (WI#432).
    fn redact_headers_json(&self, headers_json: &str) -> String {
        let needles = self.redaction_needles();
        let Ok(mut map) = serde_json::from_str::<HashMap<String, String>>(headers_json) else {
            return redact_text_with_needles(headers_json, &needles);
        };
        redact_cross_field_echoes(&mut map, &needles);
        let redacted: HashMap<String, String> = map
            .into_iter()
            .map(|(name, value)| {
                (
                    redact_text_with_needles(&name, &needles),
                    redact_text_with_needles(&value, &needles),
                )
            })
            .collect();
        serde_json::to_string(&redacted)
            .unwrap_or_else(|_| redact_text_with_needles(headers_json, &needles))
    }

    /// Apply the guest-facing redaction to one HTTP exchange outcome
    /// (WI#408). Called once at the trait boundary so early validator
    /// errors — which run on the injected URL and can quote injected values
    /// in deny reasons — response headers — which can echo the form-encoded
    /// query-param credential through a redirect `Location` — and response
    /// bodies — which echo the redirect target URL on common 3xx edges —
    /// are covered alongside send errors. Headers are redacted per field
    /// before serialization so JSON-escaping cannot hide a secret
    /// containing `"` or `\`.
    fn redact_http_outcome_for_guest(
        &self,
        outcome: Result<lunarwing::agent::channel_host::HttpResponse, String>,
    ) -> Result<lunarwing::agent::channel_host::HttpResponse, String> {
        match outcome {
            Ok(mut resp) => {
                if self.last_http_exchange_had_credentials && resp.status == 206 {
                    tracing::warn!(
                        "WASM channel http_request: refused partial response on a credentialed exchange"
                    );
                    return Err(
                        "HTTP response refused: partial content cannot be inspected for echoed credentials"
                            .to_string(),
                    );
                }
                if self.last_http_exchange_had_credentials
                    && !resp.body.is_empty()
                    && guest_body_encoding_is_opaque(&resp.headers_json)
                {
                    tracing::warn!(
                        "WASM channel http_request: refused encoded response body that cannot be scrubbed for echoed credentials"
                    );
                    return Err(
                        "HTTP response refused: encoded body cannot be inspected for echoed credentials"
                            .to_string(),
                    );
                }
                resp.body = self.redact_credential_bytes(std::mem::take(&mut resp.body));
                resp.headers_json = self.redact_headers_json(&resp.headers_json);
                Ok(resp)
            }
            Err(e) => Err(self.redact_credentials(&e)),
        }
    }

    /// Inject pre-resolved host credentials into the request.
    ///
    /// Matches the URL host against each resolved credential's host_patterns.
    /// Matching credentials have their headers merged and query params appended.
    fn inject_host_credentials(
        &self,
        url_host: &str,
        headers: &mut HashMap<String, String>,
        url: &mut String,
    ) -> bool {
        let mut applied = false;
        for cred in &self.host_credentials {
            let matches = cred
                .host_patterns
                .iter()
                .any(|pattern| host_matches_pattern(url_host, pattern));

            if !matches {
                continue;
            }
            applied = true;

            // Merge injected headers (host credentials take precedence)
            for (key, value) in &cred.headers {
                headers.insert(key.clone(), value.clone());
            }

            // Append query parameters to URL
            if !cred.query_params.is_empty() {
                if let Ok(mut parsed_url) = url::Url::parse(url) {
                    for (name, value) in &cred.query_params {
                        parsed_url.query_pairs_mut().append_pair(name, value);
                    }
                    *url = parsed_url.to_string();
                } else {
                    // The URL may already carry another credential's injected
                    // query params from an earlier loop iteration (WI#408).
                    tracing::warn!(url = %self.redact_credentials(url), "Could not parse URL to inject query parameters; skipping injection");
                }
            }
        }
        applied
    }

    /// Unredacted HTTP exchange implementation; the trait method applies
    /// [`ChannelStoreData::redact_http_outcome_for_guest`] over the outcome
    /// (WI#408). Nothing here logs guest-visible data carrying injected
    /// credentials: validator errors propagate to the boundary for redaction,
    /// send errors strip the URL, and neither errors nor bodies are logged.
    fn http_request_inner(
        &mut self,
        method: String,
        url: String,
        headers_json: String,
        body: Option<Vec<u8>>,
        timeout_ms: Option<u32>,
    ) -> Result<lunarwing::agent::channel_host::HttpResponse, (HttpFailure, String)> {
        tracing::info!(
            method = %method,
            body_len = body.as_ref().map(|b| b.len()).unwrap_or(0),
            "WASM http_request called"
        );

        // A placeholder value with '#' or an ASCII control character cannot
        // be substituted into a URL intact: the WHATWG parser cuts the URL at
        // '#' and drops tab and newline, so the upstream receives (and can
        // echo) a piece of the secret that no needle matches. Such a
        // substitution never delivered the credential intact, so refusing it
        // loses nothing (WI#408, run-143 JQ).
        let unsafe_in_url = self.credentials.iter().any(|(name, value)| {
            url.contains(&format!("{{{name}}}"))
                && value.chars().any(|c| c == '#' || c.is_ascii_control())
        });
        if unsafe_in_url {
            return Err((
                HttpFailure::RequestPolicy,
                "HTTP not allowed: a credential placeholder value cannot be placed in a URL"
                    .to_string(),
            ));
        }

        // Inject credentials into URL (e.g., replace {XMPP_PASSWORD} with actual token)
        let injected_url = self.inject_credentials(&url, "url");

        // Log whether injection happened (without revealing the token)
        let url_changed = injected_url != url;
        tracing::info!(url_changed = url_changed, "URL after credential injection");
        self.last_http_exchange_had_credentials = url_changed;

        // Check if HTTP is allowed for this URL. The deny reason quotes
        // parsed URL parts (percent-decoded, Debug-escaped, cut at '#' or
        // '?', host lowercased), which are spellings of an injected
        // placeholder that no needle matches. When a placeholder was
        // injected, the reason is taken from the guest's own URL instead
        // (WI#408, run-143 JQ).
        if let Err(reason) = self.host_state.check_http_allowed(&injected_url, &method) {
            let reason = if url_changed {
                self.host_state
                    .check_http_allowed(&url, &method)
                    .err()
                    .unwrap_or_else(|| "URL with injected credentials is not allowed".to_string())
            } else {
                reason
            };
            return Err((
                HttpFailure::RequestPolicy,
                format!("HTTP not allowed: {reason}"),
            ));
        }

        // Record the request for rate limiting
        self.host_state
            .record_http_request()
            .map_err(|e| (HttpFailure::RateLimit, format!("Rate limit exceeded: {e}")))?;

        // Parse headers and inject credentials into header values
        // This allows patterns like "Authorization": "Bearer {BOT_TOKEN}"
        let raw_headers: std::collections::HashMap<String, String> =
            serde_json::from_str(&headers_json).unwrap_or_default();

        let mut header_placeholder_injected = false;
        let mut headers: std::collections::HashMap<String, String> = raw_headers
            .into_iter()
            .map(|(k, v)| {
                let injected = self.inject_credentials(&v, &format!("header:{}", k));
                header_placeholder_injected |= injected != v;
                (k, injected)
            })
            .collect();
        self.last_http_exchange_had_credentials |= header_placeholder_injected;

        let headers_changed = headers
            .values()
            .any(|v| v.contains("Bearer ") && !v.contains('{'));
        tracing::debug!(
            header_count = headers.len(),
            headers_changed = headers_changed,
            "Parsed and injected request headers"
        );

        let mut url = injected_url;

        // Leak scan runs on WASM-provided values BEFORE host credential injection.
        // This prevents false positives where the host-injected Bearer token
        // (e.g., xoxb- API token) triggers the leak detector — WASM never saw
        // the real value, so scanning the pre-injection state is correct.
        let leak_detector = LeakDetector::new();
        let header_vec: Vec<(String, String)> = headers
            .iter()
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();

        leak_detector
            .scan_http_request(&url, &header_vec, body.as_deref())
            .map_err(|e| {
                (
                    HttpFailure::RequestScan,
                    format!("Potential secret leak blocked: {e}"),
                )
            })?;

        // Inject pre-resolved host credentials (Bearer tokens, API keys, etc.)
        // after the leak scan so host-injected secrets don't trigger false positives.
        if let Some(host) = extract_host_from_url(&url) {
            self.last_http_exchange_had_credentials |=
                self.inject_host_credentials(&host, &mut headers, &mut url);
        }

        // Credentialed exchanges use inspectable identity responses and cannot
        // split an echo across transfer codings or byte ranges (WI#432).
        if self.last_http_exchange_had_credentials {
            headers.retain(|k, _| {
                !k.eq_ignore_ascii_case("accept-encoding")
                    && !k.eq_ignore_ascii_case("te")
                    && !k.eq_ignore_ascii_case("range")
                    && !k.eq_ignore_ascii_case("if-range")
            });
            headers.insert("accept-encoding".to_string(), "identity".to_string());
        }

        // Get the max response size from capabilities (default 10MB).
        let max_response_bytes = self
            .host_state
            .capabilities()
            .tool_capabilities
            .http
            .as_ref()
            .map(|h| h.max_response_bytes)
            .unwrap_or(10 * 1024 * 1024);

        let configured_bridge = self
            .allowed_bridge_origins
            .read()
            .map(|origins| matches_bridge_origin(&url, &origins))
            .unwrap_or(false);
        let vetted_target = if !configured_bridge && !self.allow_private_ips {
            Some(vet_http_target(&url).map_err(|e| (HttpFailure::Target, e))?)
        } else {
            None
        };

        // Make the HTTP request using a dedicated single-threaded runtime.
        // We're inside spawn_blocking, so we can't rely on the main runtime's
        // I/O driver (it may be busy with WASM compilation or other startup work).
        // A dedicated runtime gives us our own I/O driver and avoids contention.
        // The runtime is lazily created and reused across calls within one execution.
        if self.http_runtime.is_none() {
            self.http_runtime = Some(
                tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .map_err(|e| {
                        (
                            HttpFailure::Client,
                            format!("Failed to create HTTP runtime: {e}"),
                        )
                    })?,
            );
        }
        let rt = self.http_runtime.as_ref().expect("just initialized");
        rt.block_on(async {
            // Never follow redirects: reqwest's default policy keeps custom
            // credential headers across hosts and skips the allowlist; the
            // 3xx is returned to the guest (redacted) like the tool wrapper.
            let client_builder = crate::net::tls_kex::observed_client_builder()
                .connect_timeout(std::time::Duration::from_secs(10))
                .redirect(reqwest::redirect::Policy::none());
            let client_builder = match &vetted_target {
                Some(target) => target.pin_client(client_builder),
                None => client_builder,
            };
            let client = client_builder.build().map_err(|e| {
                (
                    HttpFailure::Client,
                    format!("Failed to build HTTP client: {e}"),
                )
            })?;

            let mut request = match method.to_uppercase().as_str() {
                "GET" => client.get(&url),
                "POST" => client.post(&url),
                "PUT" => client.put(&url),
                "DELETE" => client.delete(&url),
                "PATCH" => client.patch(&url),
                "HEAD" => client.head(&url),
                _ => {
                    return Err((
                        HttpFailure::Method,
                        format!("Unsupported HTTP method: {method}"),
                    ));
                }
            };

            // Add headers
            for (key, value) in headers {
                request = request.header(&key, &value);
            }

            // Add body if present
            if let Some(body_bytes) = body {
                request = request.body(body_bytes);
            }

            // Send request with caller-specified timeout (default 30s, max 5min).
            let timeout_ms = timeout_ms.unwrap_or(30_000).min(300_000) as u64;
            let timeout = std::time::Duration::from_millis(timeout_ms);
            let response = crate::net::tls_kex::send_observed(request.timeout(timeout))
                .await
                .map_err(|e| {
                    // reqwest's Display appends the full URL (`... for url (...)`);
                    // for a query-param credential injection that URL carries the
                    // encoded secret, so it is stripped before walking the chain.
                    // The boundary redaction remains a second layer (WI#408).
                    let e = e.without_url();
                    // Walk the full error chain so we get the actual root cause
                    // (DNS, TLS, connection refused, etc.) instead of just
                    // "error sending request for url (...)".
                    let mut chain = format!("HTTP request failed: {}", e);
                    let mut source = std::error::Error::source(&e);
                    while let Some(cause) = source {
                        chain.push_str(&format!(" -> {}", cause));
                        source = cause.source();
                    }
                    (HttpFailure::Transport, chain)
                })?;

            let status = response.status().as_u16();
            let response_headers = guest_response_headers(response.headers());
            let headers_json = serde_json::to_string(&response_headers).unwrap_or_default();

            let content_length = response.content_length();
            let body_stream = futures::StreamExt::map(response.bytes_stream(), |chunk| {
                chunk.map_err(|error| error.without_url())
            });
            let body =
                collect_capped_response_body(body_stream, content_length, max_response_bytes)
                    .await
                    .map_err(|e| (HttpFailure::ResponseBody, e))?;

            tracing::info!(
                status = status,
                body_len = body.len(),
                "HTTP response received"
            );

            // Leak detection on response body (best-effort).
            if let Ok(body_str) = std::str::from_utf8(&body)
                && !should_skip_response_leak_scan(&url)
            {
                leak_detector.scan_and_clean(body_str).map_err(|e| {
                    (
                        HttpFailure::ResponseScan,
                        format!("Potential secret leak in response: {e}"),
                    )
                })?;
            }

            Ok(lunarwing::agent::channel_host::HttpResponse {
                status,
                headers_json,
                body,
            })
        })
    }
}

// Implement WasiView to provide WASI context and resource table
impl WasiView for ChannelStoreData {
    fn ctx(&mut self) -> WasiCtxView<'_> {
        WasiCtxView {
            ctx: &mut self.wasi,
            table: &mut self.table,
        }
    }
}

// Implement the generated Host trait for channel-host interface
impl lunarwing::agent::channel_host::Host for ChannelStoreData {
    fn log(&mut self, level: lunarwing::agent::channel_host::LogLevel, message: String) {
        let log_level = match level {
            lunarwing::agent::channel_host::LogLevel::Trace => LogLevel::Trace,
            lunarwing::agent::channel_host::LogLevel::Debug => LogLevel::Debug,
            lunarwing::agent::channel_host::LogLevel::Info => LogLevel::Info,
            lunarwing::agent::channel_host::LogLevel::Warn => LogLevel::Warn,
            lunarwing::agent::channel_host::LogLevel::Error => LogLevel::Error,
        };
        let _ = self.host_state.log(log_level, message);
    }

    fn now_millis(&mut self) -> u64 {
        self.host_state.now_millis()
    }

    fn workspace_read(&mut self, path: String) -> Option<String> {
        self.host_state.workspace_read(&path).ok().flatten()
    }

    fn workspace_write(&mut self, path: String, content: String) -> Result<(), String> {
        self.host_state
            .workspace_write(&path, content)
            .map_err(|e| e.to_string())
    }

    fn http_request(
        &mut self,
        method: String,
        url: String,
        headers_json: String,
        body: Option<Vec<u8>>,
        timeout_ms: Option<u32>,
    ) -> Result<lunarwing::agent::channel_host::HttpResponse, String> {
        // WI#408: single redaction point for everything the guest sees. Early
        // validator errors run on the injected URL and can quote injected
        // values in deny reasons; response headers can echo the form-encoded
        // query-param credential via a redirect `Location`; response bodies
        // echo the redirect target URL on common 3xx edges.
        let is_wait_endpoint =
            is_weechat_wait_endpoint(self.host_state.channel_name(), &method, &url);
        let outcome = self.http_request_inner(method, url, headers_json, body, timeout_ms);
        if is_wait_endpoint && matches!(&outcome, Ok(response) if response.status == 401) {
            self.wait_auth_rejected = true;
        }
        let (outcome, category) = match outcome {
            Ok(resp) => (Ok(resp), HttpFailure::ResponsePolicy),
            Err((category, message)) => (Err(message), category),
        };
        let outcome = self.redact_http_outcome_for_guest(outcome);

        // A reply can echo an eight-byte pairing code, which is neither
        // a host credential nor long enough for the daemon scrubber.
        match &outcome {
            Ok(resp) => {
                tracing::info!(status = resp.status, "http_request completed successfully");
            }
            Err(_) => tracing::error!(?category, "http_request failed"),
        }

        outcome
    }

    fn secret_exists(&mut self, name: String) -> bool {
        self.host_state.secret_exists(&name)
    }

    fn emit_message(&mut self, msg: lunarwing::agent::channel_host::EmittedMessage) {
        tracing::info!(
            user_id = %msg.user_id,
            user_name = ?msg.user_name,
            content_len = msg.content.len(),
            attachment_count = msg.attachments.len(),
            "WASM emit_message called"
        );

        let attachments: Vec<crate::channels::wasm::host::Attachment> = msg
            .attachments
            .into_iter()
            .map(|a| {
                // Parse extras-json for well-known fields
                let extras: serde_json::Value = if a.extras_json.is_empty() {
                    serde_json::Value::Null
                } else {
                    serde_json::from_str(&a.extras_json).unwrap_or(serde_json::Value::Null)
                };
                let duration_secs = extras
                    .get("duration_secs")
                    .and_then(|v| v.as_u64())
                    .map(|v| v as u32);

                // Merge stored binary data (from store-attachment-data host call)
                let data = self
                    .host_state
                    .remove_attachment_data(&a.id)
                    .unwrap_or_default();

                crate::channels::wasm::host::Attachment {
                    id: a.id,
                    mime_type: a.mime_type,
                    filename: a.filename,
                    size_bytes: a.size_bytes,
                    source_url: a.source_url,
                    storage_key: a.storage_key,
                    extracted_text: a.extracted_text,
                    data,
                    duration_secs,
                }
            })
            .collect();

        let mut emitted = EmittedMessage::new(msg.user_id.clone(), msg.content.clone());
        if let Some(name) = msg.user_name {
            emitted = emitted.with_user_name(name);
        }
        if let Some(tid) = msg.thread_id {
            emitted = emitted.with_thread_id(tid);
        }
        emitted = emitted.with_metadata(msg.metadata_json);
        emitted = emitted.with_attachments(attachments);

        match self.host_state.emit_message(emitted) {
            Ok(()) => {
                tracing::info!("Message emitted to host state successfully");
            }
            Err(e) => {
                tracing::error!(error = %e, "Failed to emit message to host state");
            }
        }
    }

    fn store_attachment_data(
        &mut self,
        attachment_id: String,
        data: Vec<u8>,
    ) -> Result<(), String> {
        tracing::debug!(
            attachment_id = %attachment_id,
            size = data.len(),
            "WASM store_attachment_data called"
        );
        self.host_state
            .store_attachment_data(&attachment_id, data)
            .map_err(|e| e.to_string())
    }

    fn pairing_upsert_request(
        &mut self,
        channel: String,
        id: String,
        meta_json: String,
    ) -> Result<lunarwing::agent::channel_host::PairingUpsertResult, String> {
        let meta = if meta_json.is_empty() {
            None
        } else {
            serde_json::from_str(&meta_json).ok()
        };
        match self.pairing_store.upsert_request(&channel, &id, meta) {
            Ok(r) => Ok(lunarwing::agent::channel_host::PairingUpsertResult {
                code: r.code,
                created: r.created,
            }),
            Err(e) => {
                use crate::pairing::PairingStoreError;
                let category = match &e {
                    PairingStoreError::InvalidChannel(_) => "invalid_channel",
                    PairingStoreError::InvalidPath(_) => "invalid_path",
                    PairingStoreError::Io(_) => "io",
                    PairingStoreError::Json(_) => "json",
                    PairingStoreError::ApproveRateLimited => "rate_limit",
                    PairingStoreError::AllowFromDamaged => "allow_from_damaged",
                };
                tracing::error!(category, "WASM pairing upsert failed");
                Err(e.to_string())
            }
        }
    }

    fn pairing_is_allowed(
        &mut self,
        channel: String,
        id: String,
        username: Option<String>,
    ) -> Result<bool, String> {
        self.pairing_store
            .is_sender_allowed(&channel, &id, username.as_deref())
            .map_err(|e| e.to_string())
    }

    fn pairing_read_allow_from(&mut self, channel: String) -> Result<Vec<String>, String> {
        self.pairing_store
            .read_allow_from(&channel)
            .map_err(|e| e.to_string())
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[repr(u8)]
enum WasmChannelHealthState {
    Healthy,
    StartupFailed,
    StartupDegraded,
    PollFailed,
    PollDispatchFailed,
    PollAuthFailed,
}

const CALLBACK_HEALTH_PREFIX: &str = "[health]";
/// Guest log prefix announcing that the relay rejected the credential used by
/// a send callback. Kept in sync with `CREDENTIAL_REJECTED_HEALTH_PREFIX` in
/// `lunarwing_weechat_wss/weechat_relay/src/lib.rs`.
const SEND_AUTH_HEALTH_PREFIX: &str = "[health] credential-rejected:";
const POLL_FAILURE_HEALTH_THRESHOLD: u32 = 3;
const POLL_AUTH_RETRY_INTERVAL: Duration = Duration::from_secs(300);
/// Consecutive credential-rejected sends before a broadcast is escalated to the
/// operator and the channel is marked unhealthy. The threshold is three so a
/// single transient 401 never flaps health: the first two rejections are
/// actual sends that record and park (the second still reaches the relay),
/// the third consecutive rejection — by then a timed or rotated re-probe —
/// confirms the credential is permanently wrong and fires the one-shot
/// escalation (WI#1187 BBO-1).
const SEND_AUTH_ESCALATION_THRESHOLD: u32 = 3;
/// A parked broadcast re-probes at most this often. It must be comfortably
/// longer than the hourly routine cadence, otherwise the park would re-enter
/// the same rejected send on every tick; six hours still recovers a credential
/// that was fixed on the relay side without an operator touching the daemon.
const SEND_AUTH_RETRY_INTERVAL: Duration = Duration::from_secs(6 * 60 * 60);

/// What one batch of a guest's own log records asked the host to act on.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
struct GuestLogSignals {
    /// A `[health]` record: the callback reported a degraded condition.
    degraded: bool,
    /// A `[health] credential-rejected:` record: the relay refused the
    /// credential used to send.
    credential_rejected: bool,
}

/// Send-side credential park: how many consecutive sends the relay rejected,
/// and when a parked broadcast may re-probe.
#[derive(Clone, Copy, Debug, Default)]
struct SendAuthPark {
    consecutive_rejections: u32,
    /// Epoch millis of the last rejection; `0` when not parked.
    last_rejection_epoch_ms: u64,
}

impl WasmChannelHealthState {
    fn from_raw(value: u8) -> Self {
        match value {
            value if value == Self::Healthy as u8 => Self::Healthy,
            value if value == Self::StartupFailed as u8 => Self::StartupFailed,
            value if value == Self::StartupDegraded as u8 => Self::StartupDegraded,
            value if value == Self::PollFailed as u8 => Self::PollFailed,
            value if value == Self::PollDispatchFailed as u8 => Self::PollDispatchFailed,
            value if value == Self::PollAuthFailed as u8 => Self::PollAuthFailed,
            _ => Self::StartupFailed,
        }
    }

    fn failure_reason(self) -> Option<&'static str> {
        match self {
            Self::Healthy => None,
            Self::StartupFailed => Some("startup callback failed"),
            Self::StartupDegraded => Some("startup callback reported a warning or error"),
            Self::PollFailed => Some("polling callback persistently failing"),
            Self::PollDispatchFailed => Some("polling callback output could not be delivered"),
            Self::PollAuthFailed => {
                Some("polling authentication rejected; credentials need refresh")
            }
        }
    }
}

/// Health reason for a rejected send credential, kept outside the poll-health
/// enum so an ordinary successful poll can never erase it (WI#1187 BBO-2).
const SEND_AUTH_HEALTH_REASON: &str =
    "sending rejected by the relay; the configured credential does not match and needs rotation";

/// A WASM-based channel implementing the Channel trait.
#[allow(dead_code)]
pub struct WasmChannel {
    /// Channel name.
    name: String,

    /// Runtime for WASM execution.
    runtime: Arc<WasmChannelRuntime>,

    /// Prepared module (compiled WASM).
    prepared: Arc<PreparedChannelModule>,

    /// Channel capabilities.
    capabilities: ChannelCapabilities,

    /// Channel configuration JSON (passed to on_start).
    /// Wrapped in RwLock to allow updating before start.
    config_json: RwLock<String>,

    /// Loopback bridge origins derived from the current channel configuration.
    allowed_bridge_origins: SharedBridgeOrigins,

    /// Channel configuration returned by on_start.
    channel_config: RwLock<Option<ChannelConfig>>,

    /// Message sender (for emitting messages to the stream).
    /// Wrapped in Arc for sharing with the polling task.
    message_tx: Arc<RwLock<Option<mpsc::Sender<IncomingMessage>>>>,

    /// Pending responses (for synchronous response handling).
    pending_responses: RwLock<HashMap<Uuid, oneshot::Sender<String>>>,

    /// Rate limiter for message emission.
    /// Wrapped in Arc for sharing with the polling task.
    rate_limiter: Arc<RwLock<ChannelEmitRateLimiter>>,

    /// Shutdown signal sender.
    shutdown_tx: RwLock<Option<oneshot::Sender<()>>>,

    /// Polling shutdown signal sender (keeps polling alive while held).
    poll_shutdown_tx: RwLock<Option<oneshot::Sender<()>>>,

    /// Handle to the supervised polling task (for health checking).
    poll_task: RwLock<Option<tokio::task::JoinHandle<()>>>,

    /// Epoch millis of the last successful poll tick (updated atomically by the polling task).
    last_poll_epoch_ms: Arc<std::sync::atomic::AtomicU64>,

    /// If no poll tick occurs within this duration, the channel is considered stalled.
    poll_stall_threshold_ms: std::sync::atomic::AtomicU64,

    /// Delay before re-probing an authentication-rejected polling endpoint.
    poll_auth_retry_interval: Duration,

    /// Latest callback-level health state, shared with the polling supervisor.
    callback_health: Arc<std::sync::atomic::AtomicU8>,

    /// Consecutive poll callback/dispatch health failures. Transient failures
    /// below the threshold do not flap externally reported health.
    consecutive_poll_failures: Arc<std::sync::atomic::AtomicU32>,

    /// Suppresses repeated authentication failure logs until polling recovers.
    auth_failure_logged: Arc<std::sync::atomic::AtomicBool>,

    /// Registered HTTP endpoints.
    endpoints: RwLock<Vec<RegisteredEndpoint>>,

    /// Injected credentials for HTTP requests (e.g., bot tokens).
    /// Keys are placeholder names like "XMPP_PASSWORD".
    /// Wrapped in Arc for sharing with the polling task.
    credentials: Arc<RwLock<HashMap<String, String>>>,

    /// Signals polling tasks to retry after credentials are refreshed.
    credential_updates: watch::Sender<u64>,

    /// Background task that repeats typing indicators every 4 seconds.
    /// Transient typing indicators can expire quickly, so we refresh them.
    typing_task: RwLock<Option<tokio::task::JoinHandle<()>>>,

    /// Pairing store for DM pairing (guest access control).
    pairing_store: Arc<PairingStore>,

    /// In-memory workspace store persisting writes across callback invocations.
    /// Ensures WASM channels can maintain state (e.g., polling offsets) between ticks.
    workspace_store: Arc<ChannelWorkspaceStore>,

    /// Last-seen message metadata (contains chat_id for broadcast routing).
    /// Populated from incoming messages so `broadcast()` knows where to send.
    last_broadcast_metadata: Arc<tokio::sync::RwLock<Option<String>>>,

    /// Settings store for persisting broadcast metadata across restarts.
    settings_store: Option<Arc<dyn crate::db::SettingsStore>>,

    /// Stable owner scope for persistent data and owner-target routing.
    owner_scope_id: String,

    /// Channel-specific actor ID that maps to the instance owner on this channel.
    owner_actor_id: Option<String>,

    /// Secrets store for host-based credential injection.
    /// Used to pre-resolve credentials before each WASM callback.
    secrets_store: Option<Arc<dyn SecretsStore + Send + Sync>>,

    /// Forward tool-activity status updates (ToolStarted/ToolCompleted/
    /// ToolResult) to the guest. Off by default: tool events are dropped
    /// host-side unless the global `tool_activity` flag opts in.
    tool_activity: bool,

    /// Send-side credential park (WI#1187). Tracks consecutive relay
    /// credential rejections so a broadcast stops retrying at the routine
    /// cadence instead of 401-ing every hour forever.
    send_auth_park: RwLock<SendAuthPark>,

    /// Overrides `SEND_AUTH_RETRY_INTERVAL` in tests so the timed re-probe can
    /// be exercised without a six-hour wait. Production keeps `None` and the
    /// constant interval.
    send_auth_retry_interval_override: Option<Duration>,

    /// Actual credential-rejected send outcomes (rejections, not skipped
    /// broadcasts), composed into `health_check` independently of the poll
    /// health so an ordinary successful poll can never erase a send-side
    /// failure (WI#1187 BBO-2). `0` means no send-side problem.
    send_auth_rejections: std::sync::atomic::AtomicU32,

    /// Credential revision observed when the send park was entered; a later
    /// revision clears the park because the credential has been rotated.
    send_auth_credential_revision: RwLock<u64>,

    /// Suppresses repeated send-credential escalation logs until a send
    /// succeeds or the credential changes.
    send_auth_escalated: std::sync::atomic::AtomicBool,

    /// Credential revision of the in-flight send callback, when one is running.
    /// A result is applied only while its revision is still current, so a
    /// rejection that lands after a rotation cannot re-park the new credential
    /// and a stale success cannot clear a newer failure (WI#1187 BBO-5).
    /// `u64::MAX` marks "no callback in flight".
    send_dispatch_revision: std::sync::atomic::AtomicU64,
}

/// Update broadcast metadata in memory and persist to the settings store when
/// it changes. Extracted as a free function so both the `WasmChannel` instance
/// method and the static polling helper share one implementation.
async fn do_update_broadcast_metadata(
    channel_name: &str,
    owner_scope_id: &str,
    metadata: &str,
    last_broadcast_metadata: &tokio::sync::RwLock<Option<String>>,
    settings_store: Option<&Arc<dyn crate::db::SettingsStore>>,
) {
    if let Err(error) = resolve_owner_broadcast_target(channel_name, metadata) {
        tracing::warn!(
            channel = %channel_name,
            %error,
            "Refusing to persist invalid owner routing metadata"
        );
        return;
    }

    let mut guard = last_broadcast_metadata.write().await;
    let changed = guard.as_deref() != Some(metadata);
    *guard = Some(metadata.to_string());
    drop(guard);

    if changed && let Some(store) = settings_store {
        let key = format!("channel_broadcast_metadata_{}", channel_name);
        let value = serde_json::Value::String(metadata.to_string());
        if let Err(e) = store.set_setting(owner_scope_id, &key, &value).await {
            tracing::warn!(
                channel = %channel_name,
                "Failed to persist broadcast metadata: {}",
                e
            );
        }
    }
}

fn resolve_message_scope(
    owner_scope_id: &str,
    owner_actor_id: Option<&str>,
    sender_id: &str,
) -> (String, bool) {
    match owner_actor_id {
        Some(actor_id) if actor_id == sender_id => (owner_scope_id.to_string(), true),
        Some(_) => (sender_id.to_string(), false),
        // No owner_actor_id configured: all senders execute under the instance
        // owner's scope so they inherit the owner's secrets and workspace.
        // sender_id is preserved separately on the message for response routing.
        None => (owner_scope_id.to_string(), false),
    }
}

fn uses_owner_broadcast_target(user_id: &str, owner_scope_id: &str) -> bool {
    user_id == owner_scope_id
}

fn missing_routing_target_error(name: &str, reason: String) -> ChannelError {
    ChannelError::MissingRoutingTarget {
        name: name.to_string(),
        reason,
    }
}

fn resolve_owner_broadcast_target(
    channel_name: &str,
    metadata: &str,
) -> Result<String, ChannelError> {
    let metadata: serde_json::Value = serde_json::from_str(metadata).map_err(|e| {
        missing_routing_target_error(
            channel_name,
            format!("Invalid stored owner routing metadata: {e}"),
        )
    })?;

    let target = owner_routing_target_from_metadata(channel_name, &metadata).ok_or_else(|| {
        missing_routing_target_error(
            channel_name,
            format!(
                "Stored owner routing metadata for channel '{}' is missing a delivery target.",
                channel_name
            ),
        )
    })?;

    validate_owner_routing_target(channel_name, &target)
        .map_err(|reason| missing_routing_target_error(channel_name, reason))?;
    Ok(target)
}

fn owner_routing_target_from_metadata(
    channel_name: &str,
    metadata: &serde_json::Value,
) -> Option<String> {
    let channel_specific_key = match channel_name {
        "weechat" => Some("buffer"),
        "darkirc" => Some("nick"),
        _ => None,
    };

    channel_specific_key
        .and_then(|key| metadata.get(key))
        .and_then(serde_json::Value::as_str)
        .map(str::to_string)
        .or_else(|| crate::channels::routing_target_from_metadata(metadata))
}

fn validate_owner_routing_target(channel_name: &str, target: &str) -> Result<(), String> {
    if target.is_empty() || target.chars().any(char::is_control) {
        return Err(format!(
            "Stored owner routing target for channel '{channel_name}' is empty or contains control characters."
        ));
    }

    match channel_name {
        "weechat" => validate_weechat_owner_target(target),
        "darkirc" => validate_darkirc_owner_target(target),
        _ => Ok(()),
    }
}

fn validate_weechat_owner_target(target: &str) -> Result<(), String> {
    let mut parts = target.splitn(3, '.');
    let prefix = parts.next();
    let network = parts.next().unwrap_or_default();
    let recipient = parts.next().unwrap_or_default();
    let valid_network = !network.is_empty()
        && network != "server"
        && network
            .chars()
            .all(|character| character.is_ascii_alphanumeric() || matches!(character, '-' | '_'));
    let valid_recipient = !recipient.is_empty()
        && !recipient.starts_with('/')
        && !recipient.contains(',')
        && !recipient.chars().any(char::is_whitespace);

    if prefix == Some("irc") && valid_network && valid_recipient {
        Ok(())
    } else {
        Err(
            "Stored WeeChat owner target must use the full irc.<network>.<target> buffer name."
                .to_string(),
        )
    }
}

fn validate_darkirc_owner_target(target: &str) -> Result<(), String> {
    let valid = !target.chars().any(char::is_whitespace)
        && !target.contains(',')
        && !matches!(target.chars().next(), Some('#' | '&' | '!' | '/'));
    if valid {
        Ok(())
    } else {
        Err("Stored DarkIRC owner target must be one unambiguous DM nick.".to_string())
    }
}

fn apply_emitted_metadata(mut msg: IncomingMessage, metadata_json: &str) -> IncomingMessage {
    if let Ok(metadata) = serde_json::from_str(metadata_json) {
        msg = msg.with_metadata(metadata);
        if msg.conversation_scope().is_none()
            && let Some(scope_id) = crate::channels::routing_target_from_metadata(&msg.metadata)
        {
            msg = msg.with_conversation_scope(scope_id);
        }
    }
    msg
}

impl WasmChannel {
    /// Create a new WASM channel.
    pub fn new(
        runtime: Arc<WasmChannelRuntime>,
        prepared: Arc<PreparedChannelModule>,
        capabilities: ChannelCapabilities,
        owner_scope_id: impl Into<String>,
        config_json: String,
        pairing_store: Arc<PairingStore>,
        settings_store: Option<Arc<dyn crate::db::SettingsStore>>,
    ) -> Self {
        let name = prepared.name.clone();
        let rate_limiter = ChannelEmitRateLimiter::new(capabilities.emit_rate_limit.clone());
        let allowed_bridge_origins = Arc::new(std::sync::RwLock::new(configured_bridge_origins(
            &config_json,
        )));
        let (credential_updates, _) = watch::channel(0);

        Self {
            name,
            runtime,
            prepared,
            capabilities,
            config_json: RwLock::new(config_json),
            allowed_bridge_origins,
            channel_config: RwLock::new(None),
            message_tx: Arc::new(RwLock::new(None)),
            pending_responses: RwLock::new(HashMap::new()),
            rate_limiter: Arc::new(RwLock::new(rate_limiter)),
            shutdown_tx: RwLock::new(None),
            poll_shutdown_tx: RwLock::new(None),
            poll_task: RwLock::new(None),
            last_poll_epoch_ms: Arc::new(std::sync::atomic::AtomicU64::new(0)),
            poll_stall_threshold_ms: std::sync::atomic::AtomicU64::new(0),
            poll_auth_retry_interval: POLL_AUTH_RETRY_INTERVAL,
            callback_health: Arc::new(std::sync::atomic::AtomicU8::new(
                WasmChannelHealthState::Healthy as u8,
            )),
            consecutive_poll_failures: Arc::new(std::sync::atomic::AtomicU32::new(0)),
            auth_failure_logged: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            send_auth_park: RwLock::new(SendAuthPark::default()),
            send_auth_retry_interval_override: None,
            send_auth_credential_revision: RwLock::new(0),
            send_auth_escalated: std::sync::atomic::AtomicBool::new(false),
            send_auth_rejections: std::sync::atomic::AtomicU32::new(0),
            send_dispatch_revision: std::sync::atomic::AtomicU64::new(u64::MAX),
            endpoints: RwLock::new(Vec::new()),
            credentials: Arc::new(RwLock::new(HashMap::new())),
            credential_updates,
            typing_task: RwLock::new(None),
            pairing_store,
            workspace_store: Arc::new(ChannelWorkspaceStore::new()),
            last_broadcast_metadata: Arc::new(tokio::sync::RwLock::new(None)),
            settings_store,
            owner_scope_id: owner_scope_id.into(),
            owner_actor_id: None,
            secrets_store: None,
            tool_activity: false,
        }
    }

    /// Set the secrets store for host-based credential injection.
    ///
    /// When set, credentials declared in the channel's capabilities are
    /// automatically decrypted and injected into HTTP requests based on
    /// the target host (e.g., Bearer token for api.example.com).
    pub fn with_secrets_store(mut self, store: Arc<dyn SecretsStore + Send + Sync>) -> Self {
        self.secrets_store = Some(store);
        self
    }

    /// Bind this channel to the external actor that maps to the configured owner.
    pub fn with_owner_actor_id(mut self, owner_actor_id: Option<String>) -> Self {
        self.owner_actor_id = owner_actor_id;
        self
    }

    /// Enable or disable forwarding tool-activity status updates
    /// (ToolStarted/ToolCompleted/ToolResult) to the guest.
    ///
    /// Off by default so WASM channels stay quiet unless the operator opts in
    /// via the global `tool_activity` flag.
    pub fn with_tool_activity(mut self, tool_activity: bool) -> Self {
        self.tool_activity = tool_activity;
        self
    }

    /// Attach a message stream for integration tests.
    ///
    /// This primes any startup-persisted workspace state, but tolerates
    /// callback-level startup failures so tests can exercise webhook parsing
    /// and message emission without depending on external network access.
    #[cfg(feature = "integration")]
    #[doc(hidden)]
    pub async fn start_message_stream_for_test(&self) -> Result<MessageStream, WasmChannelError> {
        self.prime_startup_state_for_test().await?;

        let (tx, rx) = mpsc::channel(256);
        *self.message_tx.write().await = Some(tx);
        let (shutdown_tx, _shutdown_rx) = oneshot::channel();
        *self.shutdown_tx.write().await = Some(shutdown_tx);

        Ok(Box::pin(ReceiverStream::new(rx)))
    }

    /// Update the channel config before starting.
    ///
    /// Merges the provided values into the existing config JSON.
    /// Call this before `start()` to inject runtime values like tunnel_url.
    pub async fn update_config(&self, updates: HashMap<String, serde_json::Value>) {
        let mut config_guard = self.config_json.write().await;

        // Parse existing config
        let mut config: HashMap<String, serde_json::Value> =
            serde_json::from_str(&config_guard).unwrap_or_default();

        // Merge updates
        for (key, value) in updates {
            config.insert(key, value);
        }

        // Serialize back
        *config_guard = serde_json::to_string(&config).unwrap_or_else(|_| "{}".to_string());
        let origins = configured_bridge_origins(&config_guard);
        match self.allowed_bridge_origins.write() {
            Ok(mut allowed) => *allowed = origins,
            Err(_) => tracing::error!(
                channel = %self.name,
                "Bridge-origin policy lock poisoned; configured exemptions unavailable"
            ),
        }

        // Log a sanitized summary only. The merged config frequently contains
        // host-injected secrets (xmpp_password, relay_password, adapter tokens),
        // so never log the raw JSON — even at debug level. Report only key names
        // and a few safe booleans/counts so operators can still confirm an update
        // landed without exposing credential values.
        let safe_keys: Vec<&str> = config.keys().map(String::as_str).collect();
        tracing::debug!(
            channel = %self.name,
            key_count = config.len(),
            keys = ?safe_keys,
            "Updated channel config"
        );
    }

    /// Set a credential for URL injection and wake authentication-paused polling.
    pub async fn set_credential(&self, name: &str, value: String) {
        let changed = {
            let mut credentials = self.credentials.write().await;
            if credentials
                .get(name)
                .is_some_and(|current| current == &value)
            {
                false
            } else {
                credentials.insert(name.to_string(), value);
                true
            }
        };
        if changed {
            self.credential_updates
                .send_modify(|revision| *revision = revision.wrapping_add(1));
            // A rotated credential is the only thing that can clear a send-side
            // credential park, so wake it immediately instead of waiting for
            // the periodic re-probe (WI#1187).
            self.clear_send_auth_park("credential updated").await;
        }
    }

    /// Get a snapshot of credentials for use in callbacks.
    pub async fn get_credentials(&self) -> HashMap<String, String> {
        self.credentials.read().await.clone()
    }

    #[cfg(feature = "integration")]
    async fn prime_startup_state_for_test(&self) -> Result<(), WasmChannelError> {
        if self.prepared.component().is_none() {
            return Ok(());
        }

        let (start_result, mut host_state) = self.execute_on_start_with_state().await?;
        self.log_callback_host_state(&mut host_state);

        match start_result {
            Ok(_) => Ok(()),
            Err(WasmChannelError::CallbackFailed { reason, .. }) => {
                tracing::warn!(
                    channel = %self.name,
                    reason = %reason,
                    "Ignoring startup callback failure in test-only message stream bootstrap"
                );
                Ok(())
            }
            Err(e) => Err(e),
        }
    }

    /// Get the channel name.
    pub fn channel_name(&self) -> &str {
        &self.name
    }

    /// Settings key for persisted broadcast metadata.
    fn broadcast_metadata_key(&self) -> String {
        format!("channel_broadcast_metadata_{}", self.name)
    }

    /// Update broadcast metadata in memory and persist if changed (best-effort).
    ///
    /// Compares with the current value to avoid redundant DB writes on every
    /// incoming message (the chat_id rarely changes).
    async fn update_broadcast_metadata(&self, metadata: &str) {
        do_update_broadcast_metadata(
            &self.name,
            &self.owner_scope_id,
            metadata,
            &self.last_broadcast_metadata,
            self.settings_store.as_ref(),
        )
        .await;
    }

    /// Load owner-scoped broadcast metadata from settings store on startup.
    async fn load_broadcast_metadata(&self) {
        if let Some(ref store) = self.settings_store {
            match store
                .get_setting(&self.owner_scope_id, &self.broadcast_metadata_key())
                .await
            {
                Ok(Some(serde_json::Value::String(meta))) => {
                    *self.last_broadcast_metadata.write().await = Some(meta);
                    tracing::debug!(
                        channel = %self.name,
                        "Restored broadcast metadata from settings"
                    );
                }
                Ok(_) => {
                    tracing::debug!(
                        channel = %self.name,
                        owner_scope_id = %self.owner_scope_id,
                        "No owner-scoped broadcast metadata stored"
                    );
                }
                Err(e) => {
                    tracing::warn!(
                        channel = %self.name,
                        "Failed to load broadcast metadata: {}",
                        e
                    );
                }
            }
        }
    }

    /// Get the channel capabilities.
    pub fn capabilities(&self) -> &ChannelCapabilities {
        &self.capabilities
    }

    /// Get the registered endpoints.
    pub async fn endpoints(&self) -> Vec<RegisteredEndpoint> {
        self.endpoints.read().await.clone()
    }

    /// Inject the workspace store as the reader into a capabilities clone.
    ///
    /// Ensures `workspace_read` capability is present with the store as its reader,
    /// so WASM callbacks can read previously written workspace state.
    fn inject_workspace_reader(
        capabilities: &ChannelCapabilities,
        store: &Arc<ChannelWorkspaceStore>,
    ) -> ChannelCapabilities {
        let mut caps = capabilities.clone();
        let ws_cap = caps
            .tool_capabilities
            .workspace_read
            .get_or_insert_with(|| crate::tools::wasm::WorkspaceCapability {
                allowed_prefixes: Vec::new(),
                reader: None,
            });
        ws_cap.reader = Some(Arc::clone(store) as Arc<dyn crate::tools::wasm::WorkspaceReader>);
        caps
    }

    /// Add channel host functions to the linker using generated bindings.
    ///
    /// Uses the wasmtime::component::bindgen! generated `add_to_linker` function
    /// to properly register all host functions with correct component model signatures.
    fn add_host_functions(linker: &mut Linker<ChannelStoreData>) -> Result<(), WasmChannelError> {
        // Add WASI support (required by the component adapter)
        wasmtime_wasi::p2::add_to_linker_sync(linker).map_err(|e| {
            WasmChannelError::Config(format!("Failed to add WASI functions: {}", e))
        })?;

        // Use the generated add_to_linker function from bindgen for our custom interface
        lunarwing::agent::channel_host::add_to_linker::<
            _,
            wasmtime::component::HasSelf<ChannelStoreData>,
        >(linker, |state| state)
        .map_err(|e| WasmChannelError::Config(format!("Failed to add host functions: {}", e)))?;

        Ok(())
    }

    /// Create a fresh store configured for WASM execution.
    fn create_store(
        runtime: &WasmChannelRuntime,
        prepared: &PreparedChannelModule,
        capabilities: &ChannelCapabilities,
        credentials: HashMap<String, String>,
        host_credentials: Vec<ResolvedHostCredential>,
        pairing_store: Arc<PairingStore>,
        allowed_bridge_origins: SharedBridgeOrigins,
    ) -> Result<Store<ChannelStoreData>, WasmChannelError> {
        let engine = runtime.engine();
        let limits = &prepared.limits;

        // Create fresh store with channel state (NEAR pattern: fresh instance per call)
        let store_data = ChannelStoreData::new(
            limits.memory_bytes,
            &prepared.name,
            capabilities.clone(),
            credentials,
            host_credentials,
            pairing_store,
        )
        .with_bridge_origins(allowed_bridge_origins);
        let mut store = Store::new(engine, store_data);

        // Configure fuel if enabled
        if runtime.config().fuel_config.enabled {
            store
                .set_fuel(limits.fuel)
                .map_err(|e| WasmChannelError::Config(format!("Failed to set fuel: {}", e)))?;
        }

        // The module's timeout backs up the separate caller-facing timeout.
        // Allow for a partial first tick so the epoch trap doesn't fire early.
        let ticks = limits
            .timeout
            .as_nanos()
            .div_ceil(EPOCH_TICK_INTERVAL.as_nanos())
            + 1;
        // Wasmtime adds the delta to its current epoch, so leave headroom.
        store.set_epoch_deadline(ticks.min(u128::from(u64::MAX / 2)) as u64);
        store.epoch_deadline_trap();

        // Set up resource limiter
        store.limiter(|data| &mut data.limiter);

        Ok(store)
    }

    /// Instantiate the WASM component using generated bindings.
    fn instantiate_component(
        runtime: &WasmChannelRuntime,
        prepared: &PreparedChannelModule,
        store: &mut Store<ChannelStoreData>,
    ) -> Result<SandboxedChannel, WasmChannelError> {
        let engine = runtime.engine();

        // Use the pre-compiled component (no recompilation needed)
        let component = prepared
            .component()
            .ok_or_else(|| {
                WasmChannelError::Compilation("No compiled component available".to_string())
            })?
            .clone();

        // Create linker and add host functions
        let mut linker = Linker::new(engine);
        Self::add_host_functions(&mut linker)?;

        // Instantiate using the generated bindings
        let instance = SandboxedChannel::instantiate(store, &component, &linker).map_err(|e| {
            let msg = e.to_string();
            if msg.contains("lunarwing:agent") || msg.contains("import") {
                WasmChannelError::Instantiation(format!(
                    "{msg}. This may indicate a WIT version mismatch — \
                         the channel was compiled against a different WIT than the host supports \
                         (host WIT: {}). Rebuild the channel against the current WIT.",
                    crate::tools::wasm::WIT_CHANNEL_VERSION
                ))
            } else {
                WasmChannelError::Instantiation(msg)
            }
        })?;

        Ok(instance)
    }

    /// Map WASM execution errors to our error types.
    ///
    /// Trap reasons come from the error's root cause; `Display` on a Wasmtime
    /// trap shows only its backtrace context (WI#891).
    fn map_wasm_error(e: wasmtime::Error, name: &str, fuel_limit: u64) -> WasmChannelError {
        if crate::tools::wasm::trap::is_fuel_exhausted(&e) {
            WasmChannelError::FuelExhausted {
                name: name.to_string(),
                limit: fuel_limit,
            }
        } else {
            WasmChannelError::Trapped {
                name: name.to_string(),
                reason: crate::tools::wasm::trap::root_cause_text(&e),
            }
        }
    }

    /// Extract host state after callback execution.
    fn extract_host_state(
        store: &mut Store<ChannelStoreData>,
        channel_name: &str,
        capabilities: &ChannelCapabilities,
    ) -> ChannelHostState {
        std::mem::replace(
            &mut store.data_mut().host_state,
            ChannelHostState::new(channel_name, capabilities.clone()),
        )
    }

    fn set_callback_health(&self, state: WasmChannelHealthState) {
        self.callback_health
            .store(state as u8, std::sync::atomic::Ordering::Release);
    }

    fn reset_poll_health(&self) {
        Self::reset_poll_health_shared(
            &self.consecutive_poll_failures,
            &self.callback_health,
            &self.auth_failure_logged,
        );
    }

    fn reset_poll_health_shared(
        failures: &std::sync::atomic::AtomicU32,
        health: &std::sync::atomic::AtomicU8,
        auth_logged: &std::sync::atomic::AtomicBool,
    ) {
        failures.store(0, std::sync::atomic::Ordering::Release);
        auth_logged.store(false, std::sync::atomic::Ordering::Release);
        health.store(
            WasmChannelHealthState::Healthy as u8,
            std::sync::atomic::Ordering::Release,
        );
    }

    fn record_poll_failure(&self, state: WasmChannelHealthState) {
        Self::record_poll_failure_shared(
            &self.consecutive_poll_failures,
            &self.callback_health,
            state,
        );
    }

    fn record_poll_failure_shared(
        failures: &std::sync::atomic::AtomicU32,
        health: &std::sync::atomic::AtomicU8,
        state: WasmChannelHealthState,
    ) {
        let count = failures.fetch_add(1, std::sync::atomic::Ordering::AcqRel) + 1;
        if count >= POLL_FAILURE_HEALTH_THRESHOLD {
            health.store(state as u8, std::sync::atomic::Ordering::Release);
        }
    }

    async fn wait_for_auth_credential_update(updates: &mut watch::Receiver<u64>) -> bool {
        match updates.has_changed() {
            Ok(true) => {
                updates.borrow_and_update();
                true
            }
            Ok(false) => updates.changed().await.is_ok(),
            Err(_) => false,
        }
    }

    fn callback_health(&self) -> WasmChannelHealthState {
        WasmChannelHealthState::from_raw(
            self.callback_health
                .load(std::sync::atomic::Ordering::Acquire),
        )
    }

    /// Stamp the credential revision a send callback was dispatched with, so
    /// its late result can be checked against the current revision before
    /// mutating park state (WI#1187 BBO-5). The last in-flight sender wins the
    /// slot; each callback checks its own stamp before applying anything.
    fn begin_send_dispatch(&self) -> u64 {
        let revision = *self.credential_updates.borrow();
        self.send_dispatch_revision
            .store(revision, std::sync::atomic::Ordering::Release);
        revision
    }

    /// Whether a send callback dispatched at `dispatch_revision` may still
    /// apply its result. `false` means the credential rotated underneath the
    /// in-flight request: a delayed rejection must not re-park the new
    /// credential and a delayed success must not clear a newer failure.
    fn send_dispatch_is_current(&self, dispatch_revision: u64) -> bool {
        self.send_dispatch_revision
            .load(std::sync::atomic::Ordering::Acquire)
            == dispatch_revision
    }

    /// Test-only: drain one batch of a guest's buffered log records through
    /// the same arms [`log_callback_host_state`] uses, so a regression can
    /// read what a WASM channel's `channel_host::log` lines become. A shipped
    /// build has no caller that is not the guest drain.
    #[cfg(test)]
    pub(crate) fn drain_guest_logs_for_test(
        channel_name: &str,
        entries: Vec<crate::tools::wasm::LogEntry>,
    ) -> bool {
        Self::log_callback_entries(channel_name, entries).degraded
    }

    fn log_callback_entries(
        channel_name: &str,
        entries: Vec<crate::tools::wasm::LogEntry>,
    ) -> GuestLogSignals {
        let mut signals = GuestLogSignals::default();
        for entry in entries {
            if matches!(entry.level, LogLevel::Warn | LogLevel::Error) {
                signals.degraded |= entry.message.starts_with(CALLBACK_HEALTH_PREFIX);
                signals.credential_rejected |= entry.message.starts_with(SEND_AUTH_HEALTH_PREFIX);
            }
            match entry.level {
                LogLevel::Error => tracing::error!(channel = %channel_name, "{}", entry.message),
                LogLevel::Warn => tracing::warn!(channel = %channel_name, "{}", entry.message),
                LogLevel::Info => tracing::info!(channel = %channel_name, "{}", entry.message),
                LogLevel::Trace => tracing::trace!(channel = %channel_name, "{}", entry.message),
                LogLevel::Debug => tracing::debug!(channel = %channel_name, "{}", entry.message),
            }
        }
        signals
    }

    /// Fold a finished send callback's signals into the park state.
    ///
    /// `dispatch_revision` is the credential revision the callback was
    /// dispatched with (WI#1187 BBO-5). When a rotation happened underneath
    /// the in-flight request the result is stale and dropped: a delayed
    /// rejection must not re-park the new credential, and a delayed success
    /// must not clear a newer failure.
    ///
    /// A credential rejection is a permanent failure for the current
    /// credential: it is counted, and once it repeats it is escalated once and
    /// surfaced through `health_check` instead of being retried at the routine
    /// cadence forever. Any other delivered outcome clears the park.
    async fn record_send_auth_signal(
        &self,
        signals: GuestLogSignals,
        delivered: bool,
        dispatch_revision: u64,
    ) {
        if !self.send_dispatch_is_current(dispatch_revision) {
            tracing::info!(
                channel = %self.name,
                "Dropping a stale send result: the credential rotated while the request was in flight"
            );
            return;
        }

        if !signals.credential_rejected {
            if delivered {
                self.clear_send_auth_park("a send completed without a credential rejection")
                    .await;
            }
            return;
        }

        let revision = dispatch_revision;
        let now_ms = epoch_millis();
        let consecutive = {
            let mut park = self.send_auth_park.write().await;
            park.consecutive_rejections = park.consecutive_rejections.saturating_add(1);
            park.last_rejection_epoch_ms = now_ms;
            park.consecutive_rejections
        };
        *self.send_auth_credential_revision.write().await = revision;

        // Count actual rejections, not skipped attempts, in a dimension an
        // ordinary poll can never touch (WI#1187 BBO-2).
        self.send_auth_rejections
            .fetch_add(1, std::sync::atomic::Ordering::AcqRel);

        if consecutive >= SEND_AUTH_ESCALATION_THRESHOLD
            && !self
                .send_auth_escalated
                .swap(true, std::sync::atomic::Ordering::AcqRel)
        {
            tracing::error!(
                channel = %self.name,
                consecutive_rejections = consecutive,
                "WeeChat relay rejected the channel credential on {} consecutive sends; outgoing delivery is parked until the credential is rotated (verify with: sudo ic/scripts/lunarwing-weechat-preflight.sh <tenant>)",
                consecutive
            );
        }
    }

    /// Clear the send-side credential park and its health/escalation state.
    async fn clear_send_auth_park(&self, reason: &str) {
        let mut park = self.send_auth_park.write().await;
        if park.consecutive_rejections == 0 && park.last_rejection_epoch_ms == 0 {
            return;
        }
        let previous = park.consecutive_rejections;
        *park = SendAuthPark::default();
        drop(park);

        // A clean send clears only the send-side failure; it must never touch
        // the poll-health dimension (WI#1187 BBO-2).
        self.send_auth_rejections
            .store(0, std::sync::atomic::Ordering::Release);
        self.send_auth_escalated
            .store(false, std::sync::atomic::Ordering::Release);
        tracing::info!(
            channel = %self.name,
            previous_consecutive_rejections = previous,
            reason,
            "Cleared the send-side credential park"
        );
    }

    /// Decide whether a broadcast may still attempt the relay.
    ///
    /// Returns `None` when it may. When the channel is parked on a rejected
    /// credential this returns a `ChannelError` without invoking the guest, so
    /// the routine ticker cannot re-enter a permanently failing send every
    /// hour. The park clears on a credential update, on the periodic re-probe,
    /// or after a successful send.
    async fn send_auth_park_error(&self) -> Option<ChannelError> {
        let park = *self.send_auth_park.read().await;
        if park.consecutive_rejections == 0 {
            return None;
        }

        let current_revision = *self.credential_updates.borrow();
        let parked_revision = *self.send_auth_credential_revision.read().await;
        let retry_interval = self
            .send_auth_retry_interval_override
            .unwrap_or(SEND_AUTH_RETRY_INTERVAL);
        let now_ms = epoch_millis();
        let elapsed_ms = now_ms.saturating_sub(park.last_rejection_epoch_ms);
        let credential_changed = parked_revision != current_revision;
        if credential_changed || elapsed_ms >= retry_interval.as_millis() as u64 {
            tracing::info!(
                channel = %self.name,
                elapsed_secs = elapsed_ms / 1000,
                credential_changed,
                "Re-probing a parked send after a rejected credential"
            );
            // The re-probe is a fresh dispatch: stamp the current revision so
            // its result is not dropped as stale by the BBO-5 guard (WI#1187).
            let revision = *self.credential_updates.borrow();
            self.send_dispatch_revision
                .store(revision, std::sync::atomic::Ordering::Release);
            return None;
        }

        // AuthFailed, not SendFailed: this is a permanent failure for the
        // current credential, and callers must be able to tell it apart from a
        // transient relay outage.
        Some(ChannelError::AuthFailed {
            name: self.name.clone(),
            reason: format!(
                "credential rejected by the relay on {} consecutive send(s); delivery is parked and will re-probe in {}s or after the credential changes",
                park.consecutive_rejections,
                retry_interval
                    .saturating_sub(Duration::from_millis(elapsed_ms))
                    .as_secs()
            ),
        })
    }

    /// Drain everything a finished send-side callback (`on_respond`,
    /// `on_broadcast`, `on_status`) buffered: the guest's own log records, its
    /// pending workspace writes, and any credential-rejection signal.
    ///
    /// These three paths used to bind the host state to `_host_state` and drop
    /// it, so a guest Warn naming a failed chunk never reached the daemon log
    /// and a workspace write made from one of them was silently lost (WI#1191).
    fn finish_send_callback(
        &self,
        host_state: &mut ChannelHostState,
        callback: &str,
    ) -> GuestLogSignals {
        let pending_writes = host_state.take_pending_writes();
        self.workspace_store.commit_writes(&pending_writes);
        let signals = self.log_callback_host_state(host_state);
        if signals.credential_rejected {
            tracing::warn!(
                channel = %self.name,
                callback,
                "WASM channel send callback reported a rejected credential; see the guest log lines above for the failed chunk positions"
            );
        }
        signals
    }

    fn log_callback_host_state(&self, host_state: &mut ChannelHostState) -> GuestLogSignals {
        Self::log_callback_entries(&self.name, host_state.take_logs())
    }

    async fn execute_on_start_with_state(
        &self,
    ) -> Result<(Result<ChannelConfig, WasmChannelError>, ChannelHostState), WasmChannelError> {
        let runtime = Arc::clone(&self.runtime);
        let prepared = Arc::clone(&self.prepared);
        let capabilities = Self::inject_workspace_reader(&self.capabilities, &self.workspace_store);
        let config_json = self.config_json.read().await.clone();
        let timeout = self.runtime.config().callback_timeout;
        let channel_name = self.name.clone();
        let credentials = self.get_credentials().await;
        let host_credentials = resolve_channel_host_credentials(
            &self.name,
            &self.capabilities,
            self.secrets_store.as_deref(),
            &self.owner_scope_id,
        )
        .await;
        let pairing_store = self.pairing_store.clone();
        let allowed_bridge_origins = self.allowed_bridge_origins.clone();
        let workspace_store = self.workspace_store.clone();

        tokio::time::timeout(timeout, async move {
            tokio::task::spawn_blocking(move || {
                let mut store = Self::create_store(
                    &runtime,
                    &prepared,
                    &capabilities,
                    credentials,
                    host_credentials,
                    pairing_store,
                    allowed_bridge_origins,
                )?;
                let instance = Self::instantiate_component(&runtime, &prepared, &mut store)?;

                let channel_iface = instance.lunarwing_agent_channel();
                let config_result = channel_iface
                    .call_on_start(&mut store, &config_json)
                    .map_err(|e| Self::map_wasm_error(e, &prepared.name, prepared.limits.fuel))
                    .and_then(|wasm_result| match wasm_result {
                        Ok(wit_config) => Ok(convert_channel_config(wit_config)),
                        Err(err_msg) => Err(WasmChannelError::CallbackFailed {
                            name: prepared.name.clone(),
                            reason: err_msg,
                        }),
                    });

                let mut host_state =
                    Self::extract_host_state(&mut store, &prepared.name, &capabilities);
                let pending_writes = host_state.take_pending_writes();
                workspace_store.commit_writes(&pending_writes);

                Ok::<_, WasmChannelError>((config_result, host_state))
            })
            .await
            .map_err(|e| WasmChannelError::ExecutionPanicked {
                name: channel_name.clone(),
                reason: e.to_string(),
            })?
        })
        .await
        .map_err(|_| WasmChannelError::Timeout {
            name: self.name.clone(),
            callback: "on_start".to_string(),
        })?
    }

    /// Execute the on_start callback.
    ///
    /// Returns the channel configuration for HTTP endpoint registration.
    /// Call the WASM module's `on_start` callback.
    ///
    /// Typically called once during `start()`, but can be called again after
    /// credentials are refreshed to re-trigger webhook registration and
    /// other one-time setup that depends on credentials.
    pub async fn call_on_start(&self) -> Result<ChannelConfig, WasmChannelError> {
        // If no WASM bytes, return default config (for testing)
        if self.prepared.component().is_none() {
            self.reset_poll_health();
            tracing::info!(
                channel = %self.name,
                "WASM channel on_start called (no WASM module, returning defaults)"
            );
            return Ok(ChannelConfig {
                display_name: self.prepared.description.clone(),
                http_endpoints: Vec::new(),
                poll: None,
            });
        }

        let (config_result, mut host_state) = match self.execute_on_start_with_state().await {
            Ok(result) => result,
            Err(error) => {
                self.set_callback_health(WasmChannelHealthState::StartupFailed);
                return Err(error);
            }
        };
        let signals = self.log_callback_host_state(&mut host_state);
        let degraded = signals.degraded;

        let config = match config_result {
            Ok(config) => config,
            Err(error) => {
                self.set_callback_health(WasmChannelHealthState::StartupFailed);
                return Err(error);
            }
        };
        if self.callback_health() != WasmChannelHealthState::PollAuthFailed {
            self.set_callback_health(if degraded {
                WasmChannelHealthState::StartupDegraded
            } else {
                WasmChannelHealthState::Healthy
            });
        }
        tracing::info!(
            channel = %self.name,
            display_name = %config.display_name,
            endpoints = config.http_endpoints.len(),
            "WASM channel on_start completed"
        );
        Ok(config)
    }

    /// Execute the on_http_request callback.
    ///
    /// Called when an HTTP request arrives at a registered endpoint.
    pub async fn call_on_http_request(
        &self,
        method: &str,
        path: &str,
        headers: &HashMap<String, String>,
        query: &HashMap<String, String>,
        body: &[u8],
        secret_validated: bool,
    ) -> Result<HttpResponse, WasmChannelError> {
        tracing::info!(
            channel = %self.name,
            method = method,
            path = path,
            body_len = body.len(),
            secret_validated = secret_validated,
            "call_on_http_request invoked (webhook received)"
        );

        // Log the body for debugging (truncated at char boundary)
        if let Ok(body_str) = std::str::from_utf8(body) {
            let truncated = if body_str.chars().count() > 1000 {
                format!("{}...", body_str.chars().take(1000).collect::<String>())
            } else {
                body_str.to_string()
            };
            tracing::debug!(body = %truncated, "Webhook request body");
        }

        // Log credentials state (without values)
        let creds = self.get_credentials().await;
        tracing::info!(
            credential_count = creds.len(),
            credential_names = ?creds.keys().collect::<Vec<_>>(),
            "Credentials available for on_http_request"
        );

        // If no WASM bytes, return 200 OK (for testing)
        if self.prepared.component().is_none() {
            tracing::debug!(
                channel = %self.name,
                method = method,
                path = path,
                "WASM channel on_http_request called (no WASM module)"
            );
            return Ok(HttpResponse::ok());
        }

        let runtime = Arc::clone(&self.runtime);
        let prepared = Arc::clone(&self.prepared);
        let capabilities = Self::inject_workspace_reader(&self.capabilities, &self.workspace_store);
        let timeout = self.runtime.config().callback_timeout;
        let credentials = self.get_credentials().await;
        let host_credentials = resolve_channel_host_credentials(
            &self.name,
            &self.capabilities,
            self.secrets_store.as_deref(),
            &self.owner_scope_id,
        )
        .await;
        let pairing_store = self.pairing_store.clone();
        let allowed_bridge_origins = self.allowed_bridge_origins.clone();
        // Prepare request data
        let method = method.to_string();
        let path = path.to_string();
        let headers_json = serde_json::to_string(&headers).unwrap_or_default();
        let query_json = serde_json::to_string(&query).unwrap_or_default();
        let body = body.to_vec();

        let channel_name = self.name.clone();

        // Execute in blocking task with timeout
        let result = tokio::time::timeout(timeout, async move {
            tokio::task::spawn_blocking(move || {
                let mut store = Self::create_store(
                    &runtime,
                    &prepared,
                    &capabilities,
                    credentials,
                    host_credentials,
                    pairing_store,
                    allowed_bridge_origins,
                )?;
                let instance = Self::instantiate_component(&runtime, &prepared, &mut store)?;

                // Build the WIT request type
                let wit_request = wit_channel::IncomingHttpRequest {
                    method,
                    path,
                    headers_json,
                    query_json,
                    body,
                    secret_validated,
                };

                // Call on_http_request using the generated typed interface
                let channel_iface = instance.lunarwing_agent_channel();
                let wit_response = channel_iface
                    .call_on_http_request(&mut store, &wit_request)
                    .map_err(|e| Self::map_wasm_error(e, &prepared.name, prepared.limits.fuel))?;

                let response = convert_http_response(wit_response);
                let mut host_state =
                    Self::extract_host_state(&mut store, &prepared.name, &capabilities);

                let pending_writes = host_state.take_pending_writes();
                Ok((response, host_state, pending_writes))
            })
            .await
            .map_err(|e| WasmChannelError::ExecutionPanicked {
                name: channel_name.clone(),
                reason: e.to_string(),
            })?
        })
        .await;

        let channel_name = self.name.clone();
        match result {
            Ok(Ok((response, mut host_state, pending_writes))) => {
                // Process emitted messages before checking the overflow so an
                // over-limit webhook callback still delivers what it accepted
                // and persists its pending writes instead of losing the whole
                // batch (WI#850).
                let emitted = host_state.take_emitted_messages();
                let emits_dropped = host_state.emits_dropped();
                Self::log_emit_overflow(&channel_name, "on_http_request", emits_dropped);
                self.process_emitted_messages(emitted).await?;
                self.workspace_store.commit_writes(&pending_writes);
                if emits_dropped > 0 {
                    return Err(WasmChannelError::CallbackFailed {
                        name: channel_name,
                        reason: "on_http_request exceeded the per-callback emit limit".to_string(),
                    });
                }

                tracing::debug!(
                    channel = %channel_name,
                    status = response.status,
                    "WASM channel on_http_request completed"
                );
                Ok(response)
            }
            Ok(Err(e)) => Err(e),
            Err(_) => Err(WasmChannelError::Timeout {
                name: channel_name,
                callback: "on_http_request".to_string(),
            }),
        }
    }

    /// Warn that a callback overflowed the per-execution emit limit.
    fn log_emit_overflow(channel_name: &str, callback: &str, emits_dropped: usize) {
        if emits_dropped == 0 {
            return;
        }
        tracing::warn!(
            channel = %channel_name,
            callback,
            dropped = emits_dropped,
            "Callback exceeded the per-callback emit limit; dispatching the accepted page so the guest cursor can advance"
        );
    }

    /// Collect a finished `on_poll` callback's host state.
    ///
    /// Accepted messages and pending workspace writes are always returned, even
    /// when the callback overflowed the per-execution emit limit. Dropping the
    /// batch together with the error was the WI#850 livelock: the guest's cursor
    /// write lives in `pending_writes`, so nothing advanced, every tick
    /// re-fetched the same backlog, and inbound channel traffic stayed wedged
    /// until a restart. The overflow count rides along so callers can dispatch
    /// the accepted page, commit the cursor write, and still record an unhealthy
    /// tick.
    fn collect_poll_execution(
        channel_name: &str,
        mut host_state: ChannelHostState,
        auth_failed: bool,
    ) -> PollExecution {
        let degraded = Self::log_callback_entries(channel_name, host_state.take_logs()).degraded;
        let emits_dropped = host_state.emits_dropped();
        Self::log_emit_overflow(channel_name, "on_poll", emits_dropped);

        let emitted_messages = host_state.take_emitted_messages();
        if !emitted_messages.is_empty() {
            tracing::debug!(
                channel = %channel_name,
                count = emitted_messages.len(),
                "WASM on_poll emitted {} message(s)",
                emitted_messages.len(),
            );
        }

        PollExecution {
            emitted_messages,
            pending_writes: host_state.take_pending_writes(),
            degraded,
            emits_dropped,
            auth_failed,
        }
    }

    async fn finish_poll_callback(
        &self,
        channel_name: &str,
        host_state: ChannelHostState,
    ) -> Result<(), WasmChannelError> {
        let PollExecution {
            emitted_messages,
            pending_writes,
            degraded,
            emits_dropped,
            auth_failed: _,
        } = Self::collect_poll_execution(channel_name, host_state, false);

        // Dispatch and persist before reporting an overflow: the accepted page
        // and the guest cursor write must survive so the next poll resumes
        // instead of replaying the same backlog (WI#850).
        if let Err(error) = self.process_emitted_messages(emitted_messages).await {
            self.record_poll_failure(WasmChannelHealthState::PollDispatchFailed);
            return Err(error);
        }
        self.workspace_store.commit_writes(&pending_writes);
        if emits_dropped > 0 {
            self.record_poll_failure(WasmChannelHealthState::PollFailed);
            return Err(WasmChannelError::CallbackFailed {
                name: channel_name.to_string(),
                reason: "on_poll exceeded the per-callback emit limit".to_string(),
            });
        }
        if degraded {
            self.record_poll_failure(WasmChannelHealthState::PollFailed);
        } else {
            self.reset_poll_health();
        }
        tracing::debug!(channel = %channel_name, "WASM channel on_poll completed");
        Ok(())
    }

    /// Execute the on_poll callback.
    ///
    /// Called periodically if polling is configured.
    pub async fn call_on_poll(&self) -> Result<(), WasmChannelError> {
        // If no WASM bytes, do nothing (for testing)
        if self.prepared.component().is_none() {
            self.reset_poll_health();
            tracing::debug!(
                channel = %self.name,
                "WASM channel on_poll called (no WASM module)"
            );
            return Ok(());
        }

        let runtime = Arc::clone(&self.runtime);
        let prepared = Arc::clone(&self.prepared);
        let capabilities = Self::inject_workspace_reader(&self.capabilities, &self.workspace_store);
        let timeout = self.runtime.config().callback_timeout;
        let channel_name = self.name.clone();
        let credentials = self.get_credentials().await;
        let host_credentials = resolve_channel_host_credentials(
            &self.name,
            &self.capabilities,
            self.secrets_store.as_deref(),
            &self.owner_scope_id,
        )
        .await;
        let pairing_store = self.pairing_store.clone();
        let allowed_bridge_origins = self.allowed_bridge_origins.clone();

        // Execute in blocking task with timeout
        let result = tokio::time::timeout(timeout, async move {
            tokio::task::spawn_blocking(move || {
                let mut store = Self::create_store(
                    &runtime,
                    &prepared,
                    &capabilities,
                    credentials,
                    host_credentials,
                    pairing_store,
                    allowed_bridge_origins,
                )?;
                let instance = Self::instantiate_component(&runtime, &prepared, &mut store)?;

                // Call on_poll using the generated typed interface
                let channel_iface = instance.lunarwing_agent_channel();
                channel_iface
                    .call_on_poll(&mut store)
                    .map_err(|e| Self::map_wasm_error(e, &prepared.name, prepared.limits.fuel))?;

                let auth_failed = store.data().wait_auth_rejected;
                let host_state =
                    Self::extract_host_state(&mut store, &prepared.name, &capabilities);

                Ok(((), host_state, auth_failed))
            })
            .await
            .map_err(|e| WasmChannelError::ExecutionPanicked {
                name: channel_name.clone(),
                reason: e.to_string(),
            })?
        })
        .await;

        let channel_name = self.name.clone();
        match result {
            Ok(Ok(((), mut host_state, true))) => {
                self.log_callback_host_state(&mut host_state);
                self.set_callback_health(WasmChannelHealthState::PollAuthFailed);
                Err(WasmChannelError::CallbackFailed {
                    name: channel_name,
                    reason:
                        "WeeChat /api/wait authentication rejected; refresh channel credentials"
                            .to_string(),
                })
            }
            Ok(Ok(((), host_state, false))) => {
                self.finish_poll_callback(&channel_name, host_state).await
            }
            Ok(Err(error)) => {
                self.record_poll_failure(WasmChannelHealthState::PollFailed);
                Err(error)
            }
            Err(_) => {
                self.record_poll_failure(WasmChannelHealthState::PollFailed);
                Err(WasmChannelError::Timeout {
                    name: channel_name,
                    callback: "on_poll".to_string(),
                })
            }
        }
    }

    /// Execute the on_respond callback.
    ///
    /// Called when the agent has a response to send back.
    pub async fn call_on_respond(
        &self,
        message_id: Uuid,
        content: &str,
        thread_id: Option<&str>,
        metadata_json: &str,
        attachments: &[String],
    ) -> Result<(), WasmChannelError> {
        tracing::info!(
            channel = %self.name,
            message_id = %message_id,
            content_len = content.len(),
            thread_id = ?thread_id,
            attachment_count = attachments.len(),
            "call_on_respond invoked"
        );

        // Log credentials state (without values)
        let creds = self.get_credentials().await;
        tracing::info!(
            credential_count = creds.len(),
            credential_names = ?creds.keys().collect::<Vec<_>>(),
            "Credentials available for on_respond"
        );

        // If no WASM bytes, do nothing (for testing)
        if self.prepared.component().is_none() {
            tracing::debug!(
                channel = %self.name,
                message_id = %message_id,
                "WASM channel on_respond called (no WASM module)"
            );
            return Ok(());
        }

        let runtime = Arc::clone(&self.runtime);
        let prepared = Arc::clone(&self.prepared);
        let capabilities = Self::inject_workspace_reader(&self.capabilities, &self.workspace_store);
        let timeout = self.runtime.config().callback_timeout;
        let channel_name = self.name.clone();
        let credentials = self.get_credentials().await;
        let host_credentials = resolve_channel_host_credentials(
            &self.name,
            &self.capabilities,
            self.secrets_store.as_deref(),
            &self.owner_scope_id,
        )
        .await;
        let pairing_store = self.pairing_store.clone();
        let allowed_bridge_origins = self.allowed_bridge_origins.clone();
        // Stamp the dispatch revision with the credential this request carries
        // (WI#1187 BBO-5); a late result is applied only if still current.
        let dispatch_revision = self.begin_send_dispatch();

        // Prepare response data
        let message_id_str = message_id.to_string();
        let content = content.to_string();
        let thread_id = thread_id.map(|s| s.to_string());
        let metadata_json = metadata_json.to_string();
        let attachments = attachments.to_vec();

        // Execute in blocking task with timeout
        tracing::info!(channel = %channel_name, "Starting on_respond WASM execution");

        let result = tokio::time::timeout(timeout, async move {
            tokio::task::spawn_blocking(move || {
                // Read attachment files from disk before entering WASM
                let wit_attachments = read_attachments(&attachments).map_err(|e| {
                    WasmChannelError::CallbackFailed {
                        name: prepared.name.clone(),
                        reason: e,
                    }
                })?;

                tracing::info!("Creating WASM store for on_respond");
                let mut store = Self::create_store(
                    &runtime,
                    &prepared,
                    &capabilities,
                    credentials,
                    host_credentials,
                    pairing_store,
                    allowed_bridge_origins,
                )?;

                tracing::info!("Instantiating WASM component for on_respond");
                let instance = Self::instantiate_component(&runtime, &prepared, &mut store)?;

                // Build the WIT response type
                let wit_response = wit_channel::AgentResponse {
                    message_id: message_id_str,
                    content: content.clone(),
                    thread_id,
                    metadata_json,
                    attachments: wit_attachments,
                };

                // Truncate at char boundary for logging (avoid panic on multi-byte UTF-8)
                let content_preview: String = content.chars().take(50).collect();
                tracing::info!(
                    content_preview = %content_preview,
                    "Calling WASM on_respond"
                );

                // Call on_respond using the generated typed interface
                let channel_iface = instance.lunarwing_agent_channel();
                let wasm_result = channel_iface
                    .call_on_respond(&mut store, &wit_response)
                    .map_err(|e| {
                        tracing::error!(error = %e, "WASM on_respond call failed");
                        Self::map_wasm_error(e, &prepared.name, prepared.limits.fuel)
                    })?;

                tracing::info!(wasm_result = ?wasm_result, "WASM on_respond returned");

                // Extract before branching so a guest error still hands back
                // the log records and pending writes its send loop produced.
                let host_state =
                    Self::extract_host_state(&mut store, &prepared.name, &capabilities);

                // Check for WASM-level errors
                if let Err(ref err_msg) = wasm_result {
                    tracing::error!(error = %err_msg, "WASM on_respond returned error");
                    return Ok((
                        host_state,
                        Err(WasmChannelError::CallbackFailed {
                            name: prepared.name.clone(),
                            reason: err_msg.clone(),
                        }),
                    ));
                }

                tracing::info!("on_respond WASM execution completed successfully");
                Ok((host_state, Ok(())))
            })
            .await
            .map_err(|e| {
                tracing::error!(error = %e, "spawn_blocking panicked");
                WasmChannelError::ExecutionPanicked {
                    name: channel_name.clone(),
                    reason: e.to_string(),
                }
            })?
        })
        .await;

        let channel_name = self.name.clone();
        match result {
            Ok(Ok((mut host_state, outcome))) => {
                let signals = self.finish_send_callback(&mut host_state, "on_respond");
                if outcome.is_ok() {
                    tracing::debug!(
                        channel = %channel_name,
                        message_id = %message_id,
                        "WASM channel on_respond completed"
                    );
                }
                self.record_send_auth_signal(signals, outcome.is_ok(), dispatch_revision)
                    .await;
                outcome
            }
            Ok(Err(e)) => Err(e),
            Err(_) => Err(WasmChannelError::Timeout {
                name: channel_name,
                callback: "on_respond".to_string(),
            }),
        }
    }

    /// Execute the on_broadcast callback.
    ///
    /// Called to send a proactive message to a user without a prior incoming message.
    pub async fn call_on_broadcast(
        &self,
        user_id: &str,
        content: &str,
        thread_id: Option<&str>,
        attachments: &[String],
    ) -> Result<(), WasmChannelError> {
        tracing::info!(
            channel = %self.name,
            user_id = %user_id,
            content_len = content.len(),
            attachment_count = attachments.len(),
            "call_on_broadcast invoked"
        );

        // If no WASM bytes, do nothing (for testing)
        if self.prepared.component().is_none() {
            tracing::debug!(
                channel = %self.name,
                "WASM channel on_broadcast called (no WASM module)"
            );
            return Ok(());
        }

        let runtime = Arc::clone(&self.runtime);
        let prepared = Arc::clone(&self.prepared);
        let capabilities = Self::inject_workspace_reader(&self.capabilities, &self.workspace_store);
        let timeout = self.runtime.config().callback_timeout;
        let channel_name = self.name.clone();
        let credentials = self.get_credentials().await;
        let host_credentials = resolve_channel_host_credentials(
            &self.name,
            &self.capabilities,
            self.secrets_store.as_deref(),
            &self.owner_scope_id,
        )
        .await;
        let pairing_store = self.pairing_store.clone();
        let allowed_bridge_origins = self.allowed_bridge_origins.clone();
        // Stamp the dispatch revision with the credential this request carries
        // (WI#1187 BBO-5); a late result is applied only if still current.
        let dispatch_revision = self.begin_send_dispatch();

        let user_id = user_id.to_string();
        let content = content.to_string();
        let thread_id = thread_id.map(|s| s.to_string());
        let attachments = attachments.to_vec();

        let result = tokio::time::timeout(timeout, async move {
            tokio::task::spawn_blocking(move || {
                // Read attachment files from disk
                let wit_attachments = read_attachments(&attachments).map_err(|e| {
                    WasmChannelError::CallbackFailed {
                        name: prepared.name.clone(),
                        reason: e,
                    }
                })?;

                let mut store = Self::create_store(
                    &runtime,
                    &prepared,
                    &capabilities,
                    credentials,
                    host_credentials,
                    pairing_store,
                    allowed_bridge_origins,
                )?;

                let instance = Self::instantiate_component(&runtime, &prepared, &mut store)?;

                let wit_response = wit_channel::AgentResponse {
                    message_id: String::new(),
                    content: content.clone(),
                    thread_id,
                    metadata_json: String::new(),
                    attachments: wit_attachments,
                };

                let channel_iface = instance.lunarwing_agent_channel();
                let wasm_result = channel_iface
                    .call_on_broadcast(&mut store, &user_id, &wit_response)
                    .map_err(|e| {
                        tracing::error!(error = %e, "WASM on_broadcast call failed");
                        Self::map_wasm_error(e, &prepared.name, prepared.limits.fuel)
                    })?;

                // Extract before branching so a failed send still hands back
                // the log records naming the failed chunk positions.
                let host_state =
                    Self::extract_host_state(&mut store, &prepared.name, &capabilities);

                if let Err(ref err_msg) = wasm_result {
                    tracing::error!(error = %err_msg, "WASM on_broadcast returned error");
                    return Ok((
                        host_state,
                        Err(WasmChannelError::CallbackFailed {
                            name: prepared.name.clone(),
                            reason: err_msg.clone(),
                        }),
                    ));
                }

                tracing::info!("on_broadcast WASM execution completed successfully");
                Ok((host_state, Ok(())))
            })
            .await
            .map_err(|e| WasmChannelError::ExecutionPanicked {
                name: channel_name.clone(),
                reason: e.to_string(),
            })?
        })
        .await;

        let channel_name = self.name.clone();
        match result {
            Ok(Ok((mut host_state, outcome))) => {
                let signals = self.finish_send_callback(&mut host_state, "on_broadcast");
                if outcome.is_ok() {
                    tracing::debug!(
                        channel = %channel_name,
                        "WASM channel on_broadcast completed"
                    );
                }
                self.record_send_auth_signal(signals, outcome.is_ok(), dispatch_revision)
                    .await;
                outcome
            }
            Ok(Err(e)) => Err(e),
            Err(_) => Err(WasmChannelError::Timeout {
                name: channel_name,
                callback: "on_broadcast".to_string(),
            }),
        }
    }

    /// Execute the on_status callback.
    ///
    /// Called to notify the WASM channel of agent status changes (e.g., typing).
    pub async fn call_on_status(
        &self,
        status: &StatusUpdate,
        metadata: &serde_json::Value,
    ) -> Result<(), WasmChannelError> {
        // If no WASM bytes, do nothing (for testing)
        if self.prepared.component().is_none() {
            return Ok(());
        }

        let runtime = Arc::clone(&self.runtime);
        let prepared = Arc::clone(&self.prepared);
        let capabilities = Self::inject_workspace_reader(&self.capabilities, &self.workspace_store);
        let timeout = self.runtime.config().callback_timeout;
        let channel_name = self.name.clone();
        let credentials = self.get_credentials().await;
        let host_credentials = resolve_channel_host_credentials(
            &self.name,
            &self.capabilities,
            self.secrets_store.as_deref(),
            &self.owner_scope_id,
        )
        .await;
        let pairing_store = self.pairing_store.clone();
        let allowed_bridge_origins = self.allowed_bridge_origins.clone();
        // Stamp the dispatch revision with the credential this request carries
        // (WI#1187 BBO-5); a late result is applied only if still current.
        let dispatch_revision = self.begin_send_dispatch();

        let Some(wit_update) = status_to_wit(status, metadata) else {
            return Ok(());
        };

        let result = tokio::time::timeout(timeout, async move {
            tokio::task::spawn_blocking(move || {
                let mut store = Self::create_store(
                    &runtime,
                    &prepared,
                    &capabilities,
                    credentials,
                    host_credentials,
                    pairing_store,
                    allowed_bridge_origins,
                )?;
                let instance = Self::instantiate_component(&runtime, &prepared, &mut store)?;

                let channel_iface = instance.lunarwing_agent_channel();
                channel_iface
                    .call_on_status(&mut store, &wit_update)
                    .map_err(|e| Self::map_wasm_error(e, &prepared.name, prepared.limits.fuel))?;

                // This path never extracted the host state, so every guest log
                // record, workspace write and emit made from on_status was
                // discarded with the store (WI#1191).
                Ok(Self::extract_host_state(
                    &mut store,
                    &prepared.name,
                    &capabilities,
                ))
            })
            .await
            .map_err(|e| WasmChannelError::ExecutionPanicked {
                name: channel_name.clone(),
                reason: e.to_string(),
            })?
        })
        .await;

        match result {
            Ok(Ok(mut host_state)) => {
                let signals = self.finish_send_callback(&mut host_state, "on_status");
                // A status send is best-effort; it never clears a park.
                self.record_send_auth_signal(signals, false, dispatch_revision)
                    .await;
                tracing::debug!(
                    channel = %self.name,
                    "WASM channel on_status completed"
                );
                Ok(())
            }
            Ok(Err(e)) => Err(e),
            Err(_) => Err(WasmChannelError::Timeout {
                name: self.name.clone(),
                callback: "on_status".to_string(),
            }),
        }
    }

    /// Execute a single on_status callback with a fresh WASM instance.
    ///
    /// Static method for use by the background typing repeat task (which
    /// doesn't have access to `&self`).
    #[allow(clippy::too_many_arguments)]
    async fn execute_status(
        channel_name: &str,
        runtime: &Arc<WasmChannelRuntime>,
        prepared: &Arc<PreparedChannelModule>,
        capabilities: &ChannelCapabilities,
        credentials: &RwLock<HashMap<String, String>>,
        host_credentials: Vec<ResolvedHostCredential>,
        pairing_store: Arc<PairingStore>,
        allowed_bridge_origins: SharedBridgeOrigins,
        timeout: Duration,
        wit_update: wit_channel::StatusUpdate,
    ) -> Result<(), WasmChannelError> {
        if prepared.component().is_none() {
            return Ok(());
        }

        let runtime = Arc::clone(runtime);
        let prepared = Arc::clone(prepared);
        let capabilities = capabilities.clone();
        let credentials_snapshot = credentials.read().await.clone();
        let channel_name_owned = channel_name.to_string();

        let result = tokio::time::timeout(timeout, async move {
            tokio::task::spawn_blocking(move || {
                let mut store = Self::create_store(
                    &runtime,
                    &prepared,
                    &capabilities,
                    credentials_snapshot,
                    host_credentials,
                    pairing_store,
                    allowed_bridge_origins,
                )?;
                let instance = Self::instantiate_component(&runtime, &prepared, &mut store)?;

                let channel_iface = instance.lunarwing_agent_channel();
                channel_iface
                    .call_on_status(&mut store, &wit_update)
                    .map_err(|e| Self::map_wasm_error(e, &prepared.name, prepared.limits.fuel))?;

                Ok(())
            })
            .await
            .map_err(|e| WasmChannelError::ExecutionPanicked {
                name: channel_name_owned.clone(),
                reason: e.to_string(),
            })?
        })
        .await;

        match result {
            Ok(Ok(())) => Ok(()),
            Ok(Err(e)) => Err(e),
            Err(_) => Err(WasmChannelError::Timeout {
                name: channel_name.to_string(),
                callback: "on_status".to_string(),
            }),
        }
    }

    /// Cancel the background typing indicator task if running.
    async fn cancel_typing_task(&self) {
        if let Some(handle) = self.typing_task.write().await.take() {
            handle.abort();
        }
    }

    /// Handle a status update, managing the typing repeat timer.
    ///
    /// On Thinking: fires on_status once, then spawns a background task
    /// that repeats the call every 4 seconds (some typing indicators
    /// expires after ~5s).
    ///
    /// On terminal or user-action-required states: cancels the repeat task,
    /// then fires on_status once.
    ///
    /// On intermediate progress states (tool/auth/job/status updates), keeps
    /// the typing repeater running and fires on_status once.
    /// On StreamChunk: no-op (too noisy).
    async fn handle_status_update(
        &self,
        status: StatusUpdate,
        metadata: &serde_json::Value,
    ) -> Result<(), ChannelError> {
        fn is_terminal_text_status(msg: &str) -> bool {
            let trimmed = msg.trim();
            trimmed.eq_ignore_ascii_case("done")
                || trimmed.eq_ignore_ascii_case("interrupted")
                || trimmed.eq_ignore_ascii_case("awaiting approval")
                || trimmed.eq_ignore_ascii_case("rejected")
        }

        // Tool-activity progress is opt-in for WASM channels: unless the
        // global `tool_activity` flag is on, these events never invoke the
        // guest (they are high-volume and most guests have no use for them).
        if is_tool_activity_status(&status) && !self.tool_activity {
            tracing::trace!(
                channel = %self.name,
                "Dropping tool-activity status (tool_activity disabled)"
            );
            return Ok(());
        }

        match &status {
            StatusUpdate::Thinking(_) => {
                // Cancel any existing typing task
                self.cancel_typing_task().await;

                // Fire once immediately
                if let Err(e) = self.call_on_status(&status, metadata).await {
                    tracing::debug!(
                        channel = %self.name,
                        error = %e,
                        "on_status(Thinking) failed (best-effort)"
                    );
                }

                // Spawn background repeater
                let channel_name = self.name.clone();
                let runtime = Arc::clone(&self.runtime);
                let prepared = Arc::clone(&self.prepared);
                let capabilities =
                    Self::inject_workspace_reader(&self.capabilities, &self.workspace_store);
                let credentials = self.credentials.clone();
                // Pre-resolve host credentials once for the lifetime of the repeater.
                // Channels tokens rarely change, so a snapshot per-repeater is correct.
                let repeater_host_credentials = resolve_channel_host_credentials(
                    &self.name,
                    &self.capabilities,
                    self.secrets_store.as_deref(),
                    &self.owner_scope_id,
                )
                .await;
                let pairing_store = self.pairing_store.clone();
                let allowed_bridge_origins = self.allowed_bridge_origins.clone();
                let callback_timeout = self.runtime.config().callback_timeout;
                let Some(wit_update) = status_to_wit(&status, metadata) else {
                    return Ok(());
                };

                let handle = tokio::spawn(async move {
                    let mut interval = tokio::time::interval(Duration::from_secs(4));
                    // Skip the first tick (we already fired above)
                    interval.tick().await;

                    loop {
                        interval.tick().await;

                        let wit_update_clone = clone_wit_status_update(&wit_update);
                        let hc = repeater_host_credentials.clone();

                        if let Err(e) = Self::execute_status(
                            &channel_name,
                            &runtime,
                            &prepared,
                            &capabilities,
                            &credentials,
                            hc,
                            pairing_store.clone(),
                            allowed_bridge_origins.clone(),
                            callback_timeout,
                            wit_update_clone,
                        )
                        .await
                        {
                            tracing::debug!(
                                channel = %channel_name,
                                error = %e,
                                "Typing repeat on_status failed (best-effort)"
                            );
                        }
                    }
                });

                *self.typing_task.write().await = Some(handle);
            }
            StatusUpdate::StreamChunk(_) => {
                // No-op, too noisy
            }
            StatusUpdate::ApprovalNeeded {
                tool_name,
                description,
                parameters,
                allow_always,
                ..
            } => {
                // WASM channels (XMPP, WeeChat, etc.) cannot render
                // interactive approval overlays.  Send the approval prompt
                // as an actual message so the user can reply yes/no.
                self.cancel_typing_task().await;

                let params_preview = parameters
                    .as_object()
                    .map(|obj| {
                        obj.iter()
                            .map(|(k, v)| {
                                let val = match v {
                                    serde_json::Value::String(s) => {
                                        if s.chars().count() > 80 {
                                            let truncated: String = s.chars().take(77).collect();
                                            format!("\"{}...\"", truncated)
                                        } else {
                                            format!("\"{}\"", s)
                                        }
                                    }
                                    other => {
                                        let s = other.to_string();
                                        if s.chars().count() > 80 {
                                            let truncated: String = s.chars().take(77).collect();
                                            format!("{}...", truncated)
                                        } else {
                                            s
                                        }
                                    }
                                };
                                format!("  {}: {}", k, val)
                            })
                            .collect::<Vec<_>>()
                            .join("\n")
                    })
                    .unwrap_or_default();

                let reply_hint = if *allow_always {
                    "Reply \"yes\" to approve, \"no\" to deny, or \"always\" to auto-approve."
                } else {
                    "Reply \"yes\" to approve or \"no\" to deny."
                };
                let prompt = format!(
                    "Approval needed: {tool_name}\n\
                     {description}\n\
                     \n\
                     Parameters:\n\
                     {params_preview}\n\
                     \n\
                     {reply_hint}"
                );

                let metadata_json = serde_json::to_string(metadata).unwrap_or_default();
                if let Err(e) = self
                    .call_on_respond(uuid::Uuid::new_v4(), &prompt, None, &metadata_json, &[])
                    .await
                {
                    tracing::warn!(
                        channel = %self.name,
                        error = %e,
                        "Failed to send approval prompt via on_respond, falling back to on_status"
                    );
                    // Fall back to status update (typing indicator)
                    let _ = self.call_on_status(&status, metadata).await;
                }
            }
            StatusUpdate::AuthRequired { .. } => {
                // Waiting on user action: stop typing and fire once.
                self.cancel_typing_task().await;

                if let Err(e) = self.call_on_status(&status, metadata).await {
                    tracing::debug!(
                        channel = %self.name,
                        error = %e,
                        "on_status failed (best-effort)"
                    );
                }
            }
            StatusUpdate::Status(msg) if is_terminal_text_status(msg) => {
                // Waiting on user or terminal states: stop typing and fire once.
                self.cancel_typing_task().await;

                if let Err(e) = self.call_on_status(&status, metadata).await {
                    tracing::debug!(
                        channel = %self.name,
                        error = %e,
                        "on_status failed (best-effort)"
                    );
                }
            }
            _ => {
                // Intermediate progress status: keep any existing typing task alive.
                if let Err(e) = self.call_on_status(&status, metadata).await {
                    tracing::debug!(
                        channel = %self.name,
                        error = %e,
                        "on_status failed (best-effort)"
                    );
                }
            }
        }

        Ok(())
    }

    /// Process emitted messages from a callback.
    async fn process_emitted_messages(
        &self,
        messages: Vec<EmittedMessage>,
    ) -> Result<(), WasmChannelError> {
        if messages.is_empty() {
            tracing::debug!(channel = %self.name, "No messages emitted");
            return Ok(());
        }
        Self::dispatch_emitted_messages(
            EmitDispatchContext {
                channel_name: &self.name,
                owner_scope_id: &self.owner_scope_id,
                owner_actor_id: self.owner_actor_id.as_deref(),
                message_tx: &self.message_tx,
                rate_limiter: &self.rate_limiter,
                last_broadcast_metadata: &self.last_broadcast_metadata,
                settings_store: self.settings_store.as_ref(),
            },
            messages,
        )
        .await
    }

    /// Start the supervised polling loop.
    async fn start_polling(&self, interval: Duration, shutdown_rx: oneshot::Receiver<()>) {
        let context = PollingContext {
            channel_name: self.name.clone(),
            runtime: Arc::clone(&self.runtime),
            prepared: Arc::clone(&self.prepared),
            poll_capabilities: self.capabilities.clone(),
            capabilities: Self::inject_workspace_reader(&self.capabilities, &self.workspace_store),
            message_tx: Arc::clone(&self.message_tx),
            rate_limiter: Arc::clone(&self.rate_limiter),
            credentials: Arc::clone(&self.credentials),
            pairing_store: Arc::clone(&self.pairing_store),
            allowed_bridge_origins: self.allowed_bridge_origins.clone(),
            callback_timeout: self.runtime.config().callback_timeout,
            workspace_store: Arc::clone(&self.workspace_store),
            last_broadcast_metadata: Arc::clone(&self.last_broadcast_metadata),
            settings_store: self.settings_store.clone(),
            secrets_store: self.secrets_store.clone(),
            owner_scope_id: self.owner_scope_id.clone(),
            owner_actor_id: self.owner_actor_id.clone(),
            last_poll_epoch_ms: Arc::clone(&self.last_poll_epoch_ms),
            callback_health: Arc::clone(&self.callback_health),
            consecutive_poll_failures: Arc::clone(&self.consecutive_poll_failures),
            auth_failure_logged: Arc::clone(&self.auth_failure_logged),
            credential_updates: self.credential_updates.clone(),
            poll_auth_retry_interval: self.poll_auth_retry_interval,
        };
        let handle = tokio::spawn(supervise_polling(context, interval, shutdown_rx));
        *self.poll_task.write().await = Some(handle);
    }

    /// Execute a single poll callback with a fresh WASM instance.
    ///
    /// Returns the emitted messages and pending workspace writes from the
    /// callback; the caller dispatches the messages and commits the writes to
    /// the shared `ChannelWorkspaceStore` so state persists across poll ticks
    /// (e.g., channel polling offset). A callback that overflowed the
    /// per-execution emit limit still returns its accepted messages and writes
    /// with `emits_dropped` set — the caller dispatches, commits, and then
    /// records an unhealthy tick instead of discarding the batch (WI#850).
    #[allow(clippy::too_many_arguments)]
    async fn execute_poll(
        channel_name: &str,
        runtime: &Arc<WasmChannelRuntime>,
        prepared: &Arc<PreparedChannelModule>,
        capabilities: &ChannelCapabilities,
        credentials: &RwLock<HashMap<String, String>>,
        host_credentials: Vec<ResolvedHostCredential>,
        pairing_store: Arc<PairingStore>,
        allowed_bridge_origins: SharedBridgeOrigins,
        timeout: Duration,
        workspace_store: &Arc<ChannelWorkspaceStore>,
    ) -> Result<PollExecution, WasmChannelError> {
        // Skip if no WASM bytes (testing mode)
        if prepared.component().is_none() {
            tracing::debug!(
                channel = %channel_name,
                "WASM channel on_poll called (no WASM module)"
            );
            return Ok(PollExecution::default());
        }

        let runtime = Arc::clone(runtime);
        let prepared = Arc::clone(prepared);
        let capabilities = Self::inject_workspace_reader(capabilities, workspace_store);
        let credentials_snapshot = credentials.read().await.clone();
        let channel_name_owned = channel_name.to_string();

        // Execute in blocking task with timeout
        let result = tokio::time::timeout(timeout, async move {
            tokio::task::spawn_blocking(move || {
                let mut store = Self::create_store(
                    &runtime,
                    &prepared,
                    &capabilities,
                    credentials_snapshot,
                    host_credentials,
                    pairing_store,
                    allowed_bridge_origins,
                )?;
                let instance = Self::instantiate_component(&runtime, &prepared, &mut store)?;

                // Call on_poll using the generated typed interface
                let channel_iface = instance.lunarwing_agent_channel();
                channel_iface
                    .call_on_poll(&mut store)
                    .map_err(|e| Self::map_wasm_error(e, &prepared.name, prepared.limits.fuel))?;

                let auth_failed = store.data().wait_auth_rejected;
                let host_state =
                    Self::extract_host_state(&mut store, &prepared.name, &capabilities);

                Ok((host_state, auth_failed))
            })
            .await
            .map_err(|e| WasmChannelError::ExecutionPanicked {
                name: channel_name_owned.clone(),
                reason: e.to_string(),
            })?
        })
        .await;

        match result {
            Ok(Ok((host_state, auth_failed))) => Ok(Self::collect_poll_execution(
                channel_name,
                host_state,
                auth_failed,
            )),
            Ok(Err(e)) => Err(e),
            Err(_) => Err(WasmChannelError::Timeout {
                name: channel_name.to_string(),
                callback: "on_poll".to_string(),
            }),
        }
    }

    /// Dispatch emitted messages to the message channel.
    ///
    /// This is a static helper used by the polling loop since it doesn't have
    /// access to `&self`.
    async fn dispatch_emitted_messages(
        dispatch: EmitDispatchContext<'_>,
        messages: Vec<EmittedMessage>,
    ) -> Result<(), WasmChannelError> {
        tracing::info!(
            channel = %dispatch.channel_name,
            message_count = messages.len(),
            "Processing emitted messages from polling callback"
        );

        // Clone sender to avoid holding RwLock read guard across send().await in the loop
        let tx = {
            let tx_guard = dispatch.message_tx.read().await;
            let Some(tx) = tx_guard.as_ref() else {
                tracing::error!(
                    channel = %dispatch.channel_name,
                    count = messages.len(),
                    "Messages emitted but no sender available - channel may not be started!"
                );
                return Err(WasmChannelError::CallbackFailed {
                    name: dispatch.channel_name.to_string(),
                    reason: "messages emitted but no agent queue is available".to_string(),
                });
            };
            tx.clone()
        };

        let message_count = messages.len();
        if message_count > tx.max_capacity() {
            return Err(WasmChannelError::CallbackFailed {
                name: dispatch.channel_name.to_string(),
                reason: format!(
                    "emitted batch of {message_count} messages exceeds agent queue capacity of {}",
                    tx.max_capacity()
                ),
            });
        }

        let mut queued_messages = Vec::with_capacity(message_count);
        for emitted in messages {
            queued_messages.push(Self::prepare_emitted_message(&dispatch, emitted).await);
        }

        let permits =
            tx.reserve_many(message_count)
                .await
                .map_err(|_| WasmChannelError::CallbackFailed {
                    name: dispatch.channel_name.to_string(),
                    reason: "agent message queue closed before dispatch".to_string(),
                })?;

        {
            let mut limiter = dispatch.rate_limiter.write().await;
            if tx.is_closed() {
                return Err(WasmChannelError::CallbackFailed {
                    name: dispatch.channel_name.to_string(),
                    reason: "agent message queue closed before dispatch".to_string(),
                });
            }
            if !limiter.check_and_record_many(message_count) {
                tracing::warn!(
                    channel = %dispatch.channel_name,
                    message_count,
                    "Message emission batch rate limited"
                );
                return Err(WasmChannelError::EmitRateLimited {
                    name: dispatch.channel_name.to_string(),
                });
            }
        }

        // No await or fallible operation after first send: batch enters queue atomically
        // with respect to cancellation and dispatch errors.
        for (permit, msg) in permits.zip(queued_messages) {
            permit.send(msg);
        }

        tracing::info!(
            channel = %dispatch.channel_name,
            message_count,
            "Emitted message batch sent to agent queue"
        );
        Ok(())
    }

    async fn prepare_emitted_message(
        dispatch: &EmitDispatchContext<'_>,
        emitted: EmittedMessage,
    ) -> IncomingMessage {
        let (resolved_user_id, is_owner_sender) = resolve_message_scope(
            dispatch.owner_scope_id,
            dispatch.owner_actor_id,
            &emitted.user_id,
        );
        let mut msg =
            IncomingMessage::new(dispatch.channel_name, &resolved_user_id, &emitted.content)
                .with_owner_id(dispatch.owner_scope_id)
                .with_sender_id(&emitted.user_id);

        if let Some(name) = emitted.user_name {
            msg = msg.with_user_name(name);
        }
        if let Some(thread_id) = emitted.thread_id {
            msg = msg.with_thread(thread_id);
        }
        if !emitted.attachments.is_empty() {
            let attachments = emitted
                .attachments
                .iter()
                .map(|attachment| crate::channels::IncomingAttachment {
                    id: attachment.id.clone(),
                    kind: crate::channels::AttachmentKind::from_mime_type(&attachment.mime_type),
                    mime_type: attachment.mime_type.clone(),
                    filename: attachment.filename.clone(),
                    size_bytes: attachment.size_bytes,
                    source_url: attachment.source_url.clone(),
                    storage_key: attachment.storage_key.clone(),
                    extracted_text: attachment.extracted_text.clone(),
                    data: attachment.data.clone(),
                    duration_secs: attachment.duration_secs,
                })
                .collect();
            msg = msg.with_attachments(attachments);
        }

        msg = apply_emitted_metadata(msg, &emitted.metadata_json);
        if is_owner_sender {
            do_update_broadcast_metadata(
                dispatch.channel_name,
                dispatch.owner_scope_id,
                &emitted.metadata_json,
                dispatch.last_broadcast_metadata,
                dispatch.settings_store,
            )
            .await;
        }

        tracing::info!(
            channel = %dispatch.channel_name,
            user_id = %emitted.user_id,
            content_len = emitted.content.len(),
            attachment_count = msg.attachments.len(),
            "Prepared polled message for agent queue"
        );
        msg
    }
}

#[derive(Clone)]
struct PollingContext {
    channel_name: String,
    runtime: Arc<WasmChannelRuntime>,
    prepared: Arc<PreparedChannelModule>,
    poll_capabilities: ChannelCapabilities,
    capabilities: ChannelCapabilities,
    message_tx: Arc<RwLock<Option<mpsc::Sender<IncomingMessage>>>>,
    rate_limiter: Arc<RwLock<ChannelEmitRateLimiter>>,
    credentials: Arc<RwLock<HashMap<String, String>>>,
    pairing_store: Arc<PairingStore>,
    allowed_bridge_origins: SharedBridgeOrigins,
    callback_timeout: Duration,
    workspace_store: Arc<ChannelWorkspaceStore>,
    last_broadcast_metadata: Arc<tokio::sync::RwLock<Option<String>>>,
    settings_store: Option<Arc<dyn crate::db::SettingsStore>>,
    secrets_store: Option<Arc<dyn SecretsStore + Send + Sync>>,
    owner_scope_id: String,
    owner_actor_id: Option<String>,
    last_poll_epoch_ms: Arc<std::sync::atomic::AtomicU64>,
    callback_health: Arc<std::sync::atomic::AtomicU8>,
    consecutive_poll_failures: Arc<std::sync::atomic::AtomicU32>,
    auth_failure_logged: Arc<std::sync::atomic::AtomicBool>,
    credential_updates: watch::Sender<u64>,
    poll_auth_retry_interval: Duration,
}

struct EmitDispatchContext<'a> {
    channel_name: &'a str,
    owner_scope_id: &'a str,
    owner_actor_id: Option<&'a str>,
    message_tx: &'a RwLock<Option<mpsc::Sender<IncomingMessage>>>,
    rate_limiter: &'a RwLock<ChannelEmitRateLimiter>,
    last_broadcast_metadata: &'a tokio::sync::RwLock<Option<String>>,
    settings_store: Option<&'a Arc<dyn crate::db::SettingsStore>>,
}

#[derive(Default)]
struct PollExecution {
    emitted_messages: Vec<EmittedMessage>,
    pending_writes: Vec<PendingWorkspaceWrite>,
    degraded: bool,
    /// Emits the callback attempted after the per-execution limit.
    ///
    /// The accepted messages in `emitted_messages` are still dispatched, so a
    /// non-zero count marks the tick unhealthy instead of throwing the batch
    /// away (WI#850).
    emits_dropped: usize,
    /// The WeeChat /api/wait endpoint rejected the configured credential.
    auth_failed: bool,
}

async fn run_poll_tick(context: &PollingContext) -> bool {
    tracing::debug!(channel = %context.channel_name, "Polling tick - calling on_poll");
    let host_credentials = resolve_channel_host_credentials(
        &context.channel_name,
        &context.poll_capabilities,
        context.secrets_store.as_deref(),
        &context.owner_scope_id,
    )
    .await;
    let result = WasmChannel::execute_poll(
        &context.channel_name,
        &context.runtime,
        &context.prepared,
        &context.capabilities,
        &context.credentials,
        host_credentials,
        Arc::clone(&context.pairing_store),
        context.allowed_bridge_origins.clone(),
        context.callback_timeout,
        &context.workspace_store,
    )
    .await;

    match result {
        Ok(execution) => {
            if execution.auth_failed {
                return true;
            }
            dispatch_poll_execution(context, execution).await;
            false
        }
        Err(error) => {
            WasmChannel::record_poll_failure_shared(
                &context.consecutive_poll_failures,
                &context.callback_health,
                WasmChannelHealthState::PollFailed,
            );
            tracing::warn!(
                channel = %context.channel_name,
                error = %error,
                "Polling callback failed"
            );
            false
        }
    }
}

async fn dispatch_poll_execution(context: &PollingContext, execution: PollExecution) {
    let PollExecution {
        emitted_messages,
        pending_writes,
        degraded,
        emits_dropped,
        auth_failed: _,
    } = execution;
    let dispatch_result = if emitted_messages.is_empty() {
        Ok(())
    } else {
        WasmChannel::dispatch_emitted_messages(
            EmitDispatchContext {
                channel_name: &context.channel_name,
                owner_scope_id: &context.owner_scope_id,
                owner_actor_id: context.owner_actor_id.as_deref(),
                message_tx: &context.message_tx,
                rate_limiter: &context.rate_limiter,
                last_broadcast_metadata: &context.last_broadcast_metadata,
                settings_store: context.settings_store.as_ref(),
            },
            emitted_messages,
        )
        .await
    };

    match dispatch_result {
        Ok(()) => {
            context.workspace_store.commit_writes(&pending_writes);
            if degraded || emits_dropped > 0 {
                WasmChannel::record_poll_failure_shared(
                    &context.consecutive_poll_failures,
                    &context.callback_health,
                    WasmChannelHealthState::PollFailed,
                );
            } else {
                WasmChannel::reset_poll_health_shared(
                    &context.consecutive_poll_failures,
                    &context.callback_health,
                    &context.auth_failure_logged,
                );
                context.last_poll_epoch_ms.store(
                    std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .unwrap_or_default()
                        .as_millis() as u64,
                    std::sync::atomic::Ordering::Release,
                );
            }
        }
        Err(error) => {
            WasmChannel::record_poll_failure_shared(
                &context.consecutive_poll_failures,
                &context.callback_health,
                WasmChannelHealthState::PollDispatchFailed,
            );
            tracing::warn!(
                channel = %context.channel_name,
                error = %error,
                "Failed to dispatch emitted messages from poll; workspace writes not committed"
            );
        }
    }
}

async fn run_polling_loop(context: PollingContext, interval: Duration) -> bool {
    let mut timer = tokio::time::interval(interval);
    timer.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        timer.tick().await;
        if run_poll_tick(&context).await {
            return true;
        }
    }
}

async fn supervise_polling(
    context: PollingContext,
    interval: Duration,
    shutdown_rx: oneshot::Receiver<()>,
) {
    let mut shutdown = std::pin::pin!(shutdown_rx);
    let mut recovery_updates = context.credential_updates.subscribe();
    let mut consecutive_failures = 0_u32;

    loop {
        let child_context = context.clone();
        let mut inner_handle = tokio::spawn(run_polling_loop(child_context, interval));
        tokio::select! {
            result = &mut inner_handle => {
                match result {
                    Ok(true) => {
                        context.callback_health.store(
                            WasmChannelHealthState::PollAuthFailed as u8,
                            std::sync::atomic::Ordering::Release,
                        );
                        if !context.auth_failure_logged.swap(true, std::sync::atomic::Ordering::AcqRel) {
                            tracing::warn!(
                                channel = %context.channel_name,
                                "weechat /api/wait: auth rejected — re-authentication needed; polling paused; retrying periodically or after credentials change"
                            );
                        }
                        let recovered = tokio::select! {
                            changed = WasmChannel::wait_for_auth_credential_update(&mut recovery_updates) => changed,
                            () = tokio::time::sleep(context.poll_auth_retry_interval) => true,
                            _ = &mut shutdown => false,
                        };
                        if !recovered {
                            break;
                        }
                        consecutive_failures = 0;
                        continue;
                    }
                    Ok(false) => tracing::warn!(
                        channel = %context.channel_name,
                        "Polling loop exited unexpectedly"
                    ),
                    Err(error) => tracing::error!(
                        channel = %context.channel_name,
                        error = %error,
                        "Polling loop panicked"
                    ),
                }
                context.callback_health.store(
                    WasmChannelHealthState::PollFailed as u8,
                    std::sync::atomic::Ordering::Release,
                );
                consecutive_failures += 1;
                let backoff = 2_u64.saturating_pow(consecutive_failures.min(6)).min(120);
                tracing::error!(
                    channel = %context.channel_name,
                    attempt = consecutive_failures,
                    backoff_secs = backoff,
                    "Respawning polling loop after backoff"
                );
                tokio::select! {
                    () = tokio::time::sleep(Duration::from_secs(backoff)) => {}
                    _ = &mut shutdown => break,
                }
            }
            _ = &mut shutdown => {
                inner_handle.abort();
                let _ = inner_handle.await;
                tracing::info!(channel = %context.channel_name, "Polling stopped (shutdown signal)");
                break;
            }
        }
    }
}

#[async_trait]
impl Channel for WasmChannel {
    fn name(&self) -> &str {
        &self.name
    }

    async fn start(&self) -> Result<MessageStream, ChannelError> {
        // Restore broadcast metadata from settings (survives restarts)
        self.load_broadcast_metadata().await;

        // Create message channel
        let (tx, rx) = mpsc::channel(256);
        *self.message_tx.write().await = Some(tx);

        // Create shutdown channel
        let (shutdown_tx, _shutdown_rx) = oneshot::channel();
        *self.shutdown_tx.write().await = Some(shutdown_tx);

        // Call on_start to get configuration
        let config = self
            .call_on_start()
            .await
            .map_err(|e| ChannelError::StartupFailed {
                name: self.name.clone(),
                reason: e.to_string(),
            })?;

        // Store the config
        *self.channel_config.write().await = Some(config.clone());

        // Register HTTP endpoints
        let mut endpoints = Vec::new();
        for endpoint in &config.http_endpoints {
            // Validate path is allowed
            if !self.capabilities.is_path_allowed(&endpoint.path) {
                tracing::warn!(
                    channel = %self.name,
                    path = %endpoint.path,
                    "HTTP endpoint path not allowed by capabilities"
                );
                continue;
            }

            endpoints.push(RegisteredEndpoint {
                channel_name: self.name.clone(),
                path: endpoint.path.clone(),
                methods: endpoint.methods.clone(),
                require_secret: endpoint.require_secret,
            });
        }
        *self.endpoints.write().await = endpoints;

        // Start polling if configured
        if let Some(poll_config) = &config.poll
            && poll_config.enabled
        {
            let interval = match self
                .capabilities
                .validate_poll_interval(poll_config.interval_ms)
            {
                Ok(interval) => interval,
                Err(reason) => {
                    self.set_callback_health(WasmChannelHealthState::StartupFailed);
                    return Err(ChannelError::StartupFailed {
                        name: self.name.clone(),
                        reason,
                    });
                }
            };

            let poll_interval = Duration::from_millis(interval as u64);
            self.poll_stall_threshold_ms.store(
                (poll_interval * 3).max(Duration::from_secs(30)).as_millis() as u64,
                std::sync::atomic::Ordering::Release,
            );

            // Create shutdown channel for polling and store the sender to keep it alive
            let (poll_shutdown_tx, poll_shutdown_rx) = oneshot::channel();
            *self.poll_shutdown_tx.write().await = Some(poll_shutdown_tx);

            self.start_polling(poll_interval, poll_shutdown_rx).await;
        }

        tracing::info!(
            channel = %self.name,
            display_name = %config.display_name,
            endpoints = config.http_endpoints.len(),
            "WASM channel started"
        );

        Ok(Box::pin(ReceiverStream::new(rx)))
    }

    async fn respond(
        &self,
        msg: &IncomingMessage,
        response: OutgoingResponse,
    ) -> Result<(), ChannelError> {
        // Stop the typing indicator, we're about to send the actual response
        self.cancel_typing_task().await;

        // Check if there's a pending synchronous response waiter
        if let Some(tx) = self.pending_responses.write().await.remove(&msg.id) {
            let _ = tx.send(response.content.clone());
        }

        // Call WASM on_respond
        // IMPORTANT: Use the ORIGINAL message's metadata, not the response's metadata.
        // The original metadata contains channel-specific routing info.
        // that the WASM channel needs to send the reply to the correct destination.
        let metadata_json = serde_json::to_string(&msg.metadata).unwrap_or_default();
        // Store for owner-target routing (chat_id etc.) only when the configured
        // owner is the actor in this conversation.
        if self
            .owner_actor_id
            .as_deref()
            .is_some_and(|owner_actor_id| owner_actor_id == msg.sender_id)
        {
            self.update_broadcast_metadata(&metadata_json).await;
        }
        self.call_on_respond(
            msg.id,
            &response.content,
            response.thread_id.as_deref(),
            &metadata_json,
            &response.attachments,
        )
        .await
        .map_err(|e| ChannelError::SendFailed {
            name: self.name.clone(),
            reason: e.to_string(),
        })?;

        Ok(())
    }

    async fn broadcast(
        &self,
        user_id: &str,
        response: OutgoingResponse,
    ) -> Result<(), ChannelError> {
        self.cancel_typing_task().await;
        let resolved_target = if uses_owner_broadcast_target(user_id, &self.owner_scope_id) {
            let metadata = self.last_broadcast_metadata.read().await.clone().ok_or_else(|| {
                missing_routing_target_error(
                    &self.name,
                    format!(
                        "No stored owner routing target for channel '{}'. Send a message from the owner on this channel first.",
                        self.name
                    ),
                )
            })?;

            resolve_owner_broadcast_target(&self.name, &metadata)?
        } else {
            user_id.to_string()
        };

        if let Some(error) = self.send_auth_park_error().await {
            tracing::warn!(
                channel = %self.name,
                user_id = %resolved_target,
                reason = %error,
                "Skipping broadcast: the relay rejected this channel's credential"
            );
            return Err(error);
        }

        self.call_on_broadcast(
            &resolved_target,
            &response.content,
            response.thread_id.as_deref(),
            &response.attachments,
        )
        .await
        .map_err(|e| ChannelError::SendFailed {
            name: self.name.clone(),
            reason: e.to_string(),
        })
    }

    async fn send_status(
        &self,
        status: StatusUpdate,
        metadata: &serde_json::Value,
    ) -> Result<(), ChannelError> {
        // Delegate to the typing indicator implementation
        self.handle_status_update(status, metadata).await
    }

    async fn health_check(&self) -> Result<(), ChannelError> {
        if let Some(reason) = self.callback_health().failure_reason() {
            return Err(ChannelError::HealthCheckFailed {
                name: self.name.clone(),
                reason: reason.to_string(),
            });
        }

        // Send health is an independent dimension (WI#1187 BBO-2): a clean
        // poll must never erase a rejected send credential, and a clean send
        // must never erase a poll failure. Only the escalation threshold
        // flips externally reported health — a single transient rejection is
        // counted (so the next broadcast parks) without flapping the report.
        let rejections = self
            .send_auth_rejections
            .load(std::sync::atomic::Ordering::Acquire);
        if rejections >= SEND_AUTH_ESCALATION_THRESHOLD {
            return Err(ChannelError::HealthCheckFailed {
                name: self.name.clone(),
                reason: SEND_AUTH_HEALTH_REASON.to_string(),
            });
        }

        if self.message_tx.read().await.is_none() {
            return Err(ChannelError::HealthCheckFailed {
                name: self.name.clone(),
                reason: "sender unavailable".to_string(),
            });
        }

        if let Some(ref handle) = *self.poll_task.read().await
            && handle.is_finished()
        {
            return Err(ChannelError::HealthCheckFailed {
                name: self.name.clone(),
                reason: "polling task exited".to_string(),
            });
        }

        let last_ms = self
            .last_poll_epoch_ms
            .load(std::sync::atomic::Ordering::Acquire);
        let threshold_ms = self
            .poll_stall_threshold_ms
            .load(std::sync::atomic::Ordering::Acquire);
        if last_ms > 0 && threshold_ms > 0 {
            let now_ms = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_millis() as u64;
            let elapsed_ms = now_ms.saturating_sub(last_ms);
            if elapsed_ms > threshold_ms {
                return Err(ChannelError::HealthCheckFailed {
                    name: self.name.clone(),
                    reason: format!(
                        "polling stalled (no tick for {}s, threshold {}s)",
                        elapsed_ms / 1000,
                        threshold_ms / 1000
                    ),
                });
            }
        }

        Ok(())
    }

    async fn shutdown(&self) -> Result<(), ChannelError> {
        // Cancel typing indicator
        self.cancel_typing_task().await;

        // Send shutdown signal
        if let Some(tx) = self.shutdown_tx.write().await.take() {
            let _ = tx.send(());
        }

        // Signal the supervisor, then wait for its shutdown branch to abort and
        // await the inner loop so no polling task survives this call.
        let poll_shutdown_tx = self.poll_shutdown_tx.write().await.take();
        let supervised = poll_shutdown_tx.is_some();
        drop(poll_shutdown_tx);

        if let Some(handle) = self.poll_task.write().await.take() {
            if !supervised {
                handle.abort();
            }
            let _ = handle.await;
        }

        // Clear the message sender
        *self.message_tx.write().await = None;

        tracing::info!(
            channel = %self.name,
            "WASM channel shut down"
        );

        Ok(())
    }
}

impl std::fmt::Debug for WasmChannel {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WasmChannel")
            .field("name", &self.name)
            .field("prepared", &self.prepared.name)
            .finish()
    }
}

// ============================================================================
// Shared Channel Wrapper
// ============================================================================

/// A wrapper around `Arc<WasmChannel>` that implements `Channel`.
///
/// This allows sharing the same WasmChannel instance between:
/// - The WasmChannelRouter (for webhook handling)
/// - The ChannelManager (for message streaming and responses)
pub struct SharedWasmChannel {
    inner: Arc<WasmChannel>,
}

impl SharedWasmChannel {
    /// Create a new shared wrapper.
    pub fn new(channel: Arc<WasmChannel>) -> Self {
        Self { inner: channel }
    }

    /// Get the inner Arc.
    pub fn inner(&self) -> &Arc<WasmChannel> {
        &self.inner
    }
}

impl std::fmt::Debug for SharedWasmChannel {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SharedWasmChannel")
            .field("inner", &self.inner)
            .finish()
    }
}

#[async_trait]
impl Channel for SharedWasmChannel {
    fn name(&self) -> &str {
        self.inner.name()
    }

    async fn start(&self) -> Result<MessageStream, ChannelError> {
        self.inner.start().await
    }

    async fn respond(
        &self,
        msg: &IncomingMessage,
        response: OutgoingResponse,
    ) -> Result<(), ChannelError> {
        self.inner.respond(msg, response).await
    }

    async fn broadcast(
        &self,
        user_id: &str,
        response: OutgoingResponse,
    ) -> Result<(), ChannelError> {
        self.inner.broadcast(user_id, response).await
    }

    async fn send_status(
        &self,
        status: StatusUpdate,
        metadata: &serde_json::Value,
    ) -> Result<(), ChannelError> {
        self.inner.send_status(status, metadata).await
    }

    async fn message_lifecycle(&self, msg: &IncomingMessage, event: MessageLifecycle) {
        self.inner.message_lifecycle(msg, event).await;
    }

    async fn health_check(&self) -> Result<(), ChannelError> {
        self.inner.health_check().await
    }

    async fn shutdown(&self) -> Result<(), ChannelError> {
        self.inner.shutdown().await
    }
}

// ============================================================================
// WIT Type Conversion Helpers
// ============================================================================

// Type aliases for the generated WIT types (exported interface)
use exports::lunarwing::agent::channel as wit_channel;

/// Convert WIT-generated ChannelConfig to our internal type.
fn convert_channel_config(wit: wit_channel::ChannelConfig) -> ChannelConfig {
    ChannelConfig {
        display_name: wit.display_name,
        http_endpoints: wit
            .http_endpoints
            .into_iter()
            .map(
                |ep| crate::channels::wasm::schema::HttpEndpointConfigSchema {
                    path: ep.path,
                    methods: ep.methods,
                    require_secret: ep.require_secret,
                },
            )
            .collect(),
        poll: wit
            .poll
            .map(|p| crate::channels::wasm::schema::PollConfigSchema {
                interval_ms: p.interval_ms,
                enabled: p.enabled,
            }),
    }
}

/// Convert WIT-generated OutgoingHttpResponse to our HttpResponse type.
fn convert_http_response(wit: wit_channel::OutgoingHttpResponse) -> HttpResponse {
    let headers = serde_json::from_str(&wit.headers_json).unwrap_or_default();
    HttpResponse {
        status: wit.status,
        headers,
        body: wit.body,
    }
}

/// Convert a StatusUpdate + metadata into the WIT StatusUpdate type.
fn truncate_status_text(input: &str, max_chars: usize) -> String {
    let mut iter = input.chars();
    let truncated: String = iter.by_ref().take(max_chars).collect();
    if iter.next().is_some() {
        format!("{}...", truncated)
    } else {
        truncated
    }
}

/// Whether a status update is tool-activity progress (ToolStarted /
/// ToolCompleted / ToolResult / ImageGenerated). WASM guests only receive
/// these when the global `tool_activity` flag routes them.
///
/// ImageGenerated counts as tool activity because it stands in for the
/// image tool's ToolResult: both engines used to send that ToolResult,
/// which this gate dropped by default. Without it here, every image tool
/// call would post an "[image generated]" line to the guest's chat.
fn is_tool_activity_status(status: &StatusUpdate) -> bool {
    matches!(
        status,
        StatusUpdate::ToolStarted { .. }
            | StatusUpdate::ToolCompleted { .. }
            | StatusUpdate::ToolResult { .. }
            | StatusUpdate::ImageGenerated { .. }
    )
}

fn status_to_wit(
    status: &StatusUpdate,
    metadata: &serde_json::Value,
) -> Option<wit_channel::StatusUpdate> {
    let metadata_json = serde_json::to_string(metadata).unwrap_or_default();

    Some(match status {
        StatusUpdate::Thinking(msg) => wit_channel::StatusUpdate {
            status: wit_channel::StatusType::Thinking,
            message: msg.clone(),
            metadata_json,
        },
        StatusUpdate::ToolStarted { name } => wit_channel::StatusUpdate {
            status: wit_channel::StatusType::ToolStarted,
            message: format!("Tool started: {}", name),
            metadata_json,
        },
        StatusUpdate::ToolCompleted { name, success, .. } => wit_channel::StatusUpdate {
            status: wit_channel::StatusType::ToolCompleted,
            message: format!(
                "Tool completed: {} ({})",
                name,
                if *success { "ok" } else { "failed" }
            ),
            metadata_json,
        },
        StatusUpdate::ToolResult { name, preview } => wit_channel::StatusUpdate {
            status: wit_channel::StatusType::ToolResult,
            message: format!(
                "Tool result: {}\n{}",
                name,
                truncate_status_text(preview, 280)
            ),
            metadata_json,
        },
        StatusUpdate::StreamChunk(chunk) => wit_channel::StatusUpdate {
            status: wit_channel::StatusType::Thinking,
            message: chunk.clone(),
            metadata_json,
        },
        StatusUpdate::Status(msg) => {
            // Map well-known status strings to WIT types (case-insensitive
            // to stay consistent with is_terminal_text_status and the
            // channel-side classify_status_update).
            let trimmed = msg.trim();
            let status_type = if trimmed.eq_ignore_ascii_case("done") {
                wit_channel::StatusType::Done
            } else if trimmed.eq_ignore_ascii_case("interrupted") {
                wit_channel::StatusType::Interrupted
            } else {
                wit_channel::StatusType::Status
            };
            wit_channel::StatusUpdate {
                status: status_type,
                message: msg.clone(),
                metadata_json,
            }
        }
        StatusUpdate::ExternalWaiting { gate_name } => wit_channel::StatusUpdate {
            status: wit_channel::StatusType::ExternalWaiting,
            message: StatusUpdate::external_waiting_message(gate_name),
            metadata_json,
        },
        StatusUpdate::ApprovalNeeded {
            request_id,
            tool_name,
            description,
            allow_always,
            ..
        } => {
            let reply_hint = if *allow_always {
                "yes (or /approve), no (or /deny), or always (or /always)"
            } else {
                "yes (or /approve) or no (or /deny)"
            };
            wit_channel::StatusUpdate {
                status: wit_channel::StatusType::ApprovalNeeded,
                message: format!(
                    "Approval needed for tool '{}'. {}\nRequest ID: {}\nReply with: {}.",
                    tool_name, description, request_id, reply_hint
                ),
                metadata_json,
            }
        }
        StatusUpdate::JobStarted {
            job_id,
            title,
            browse_url,
        } => wit_channel::StatusUpdate {
            status: wit_channel::StatusType::JobStarted,
            message: format!("Job started: {} ({})\n{}", title, job_id, browse_url),
            metadata_json,
        },
        StatusUpdate::AuthRequired {
            extension_name,
            instructions,
            auth_url,
            setup_url,
        } => wit_channel::StatusUpdate {
            status: wit_channel::StatusType::AuthRequired,
            message: {
                let mut lines = vec![format!("Authentication required for {}.", extension_name)];
                if let Some(text) = instructions
                    && !text.trim().is_empty()
                {
                    lines.push(text.trim().to_string());
                }
                if let Some(url) = auth_url {
                    lines.push(format!("Auth URL: {}", url));
                }
                if let Some(url) = setup_url {
                    lines.push(format!("Setup URL: {}", url));
                }
                lines.join("\n")
            },
            metadata_json,
        },
        StatusUpdate::AuthCompleted {
            extension_name,
            success,
            message,
        } => wit_channel::StatusUpdate {
            status: wit_channel::StatusType::AuthCompleted,
            message: format!(
                "Authentication {} for {}. {}",
                if *success { "completed" } else { "failed" },
                extension_name,
                message
            ),
            metadata_json,
        },
        StatusUpdate::ImageGenerated { path, .. } => wit_channel::StatusUpdate {
            status: wit_channel::StatusType::Status,
            message: match path {
                Some(p) => format!("[image] {}", p),
                None => "[image generated]".to_string(),
            },
            metadata_json,
        },
        // Live provider reasoning and these activity summaries are gateway-only.
        StatusUpdate::Suggestions { .. }
        | StatusUpdate::TurnCost { .. }
        | StatusUpdate::SkillActivated { .. }
        | StatusUpdate::ReasoningStream(_) => return None,
        StatusUpdate::ReasoningUpdate {
            narrative,
            decisions,
        } => {
            let mut msg = narrative.clone();
            for d in decisions {
                msg.push_str(&format!("\n  → {}: {}", d.tool_name, d.rationale));
            }
            wit_channel::StatusUpdate {
                status: wit_channel::StatusType::Status,
                message: msg,
                metadata_json,
            }
        }
    })
}

/// Clone a WIT StatusUpdate (the generated type doesn't derive Clone).
fn clone_wit_status_update(update: &wit_channel::StatusUpdate) -> wit_channel::StatusUpdate {
    wit_channel::StatusUpdate {
        status: match update.status {
            wit_channel::StatusType::Thinking => wit_channel::StatusType::Thinking,
            wit_channel::StatusType::Done => wit_channel::StatusType::Done,
            wit_channel::StatusType::Interrupted => wit_channel::StatusType::Interrupted,
            wit_channel::StatusType::ToolStarted => wit_channel::StatusType::ToolStarted,
            wit_channel::StatusType::ToolCompleted => wit_channel::StatusType::ToolCompleted,
            wit_channel::StatusType::ToolResult => wit_channel::StatusType::ToolResult,
            wit_channel::StatusType::ApprovalNeeded => wit_channel::StatusType::ApprovalNeeded,
            wit_channel::StatusType::ExternalWaiting => wit_channel::StatusType::ExternalWaiting,
            wit_channel::StatusType::Status => wit_channel::StatusType::Status,
            wit_channel::StatusType::JobStarted => wit_channel::StatusType::JobStarted,
            wit_channel::StatusType::AuthRequired => wit_channel::StatusType::AuthRequired,
            wit_channel::StatusType::AuthCompleted => wit_channel::StatusType::AuthCompleted,
        },
        message: update.message.clone(),
        metadata_json: update.metadata_json.clone(),
    }
}

/// HTTP response from a WASM channel callback.
#[derive(Debug, Clone)]
pub struct HttpResponse {
    /// HTTP status code.
    pub status: u16,
    /// Response headers.
    pub headers: HashMap<String, String>,
    /// Response body.
    pub body: Vec<u8>,
}

impl HttpResponse {
    /// Create an OK response.
    pub fn ok() -> Self {
        Self {
            status: 200,
            headers: HashMap::new(),
            body: Vec::new(),
        }
    }

    /// Create a JSON response.
    pub fn json(value: serde_json::Value) -> Self {
        let body = serde_json::to_vec(&value).unwrap_or_default();
        let mut headers = HashMap::new();
        headers.insert("Content-Type".to_string(), "application/json".to_string());
        Self {
            status: 200,
            headers,
            body,
        }
    }

    /// Create an error response.
    pub fn error(status: u16, message: &str) -> Self {
        Self {
            status,
            headers: HashMap::new(),
            body: message.as_bytes().to_vec(),
        }
    }
}

/// Needles for one host credential: the raw secret plus the credential
/// token of every injected header value (the Basic-auth base64 of
/// `user:secret` never contains the raw secret).
fn host_credential_needles(cred: &ResolvedHostCredential) -> Vec<&str> {
    let mut needles = Vec::new();
    if !cred.secret_value.is_empty() {
        needles.push(cred.secret_value.as_str());
    }
    for value in cred.headers.values() {
        if let Some((_, token)) = value.split_once(' ') {
            let token = token.trim();
            if token.len() >= 8 && token != cred.secret_value && !token.contains(&cred.secret_value)
            {
                needles.push(token);
            }
        }
    }
    needles
}

/// Preserve every list-valued response field (HQ-1 parity); Set-Cookie
/// keeps last-value behaviour because it cannot be comma-joined.
fn append_guest_response_header(headers: &mut HashMap<String, String>, name: &str, value: &str) {
    let name = name.to_ascii_lowercase();
    if name == "set-cookie" {
        headers.insert(name, value.to_string());
        return;
    }
    headers
        .entry(name)
        .and_modify(|previous| {
            previous.push_str(", ");
            previous.push_str(value);
        })
        .or_insert_with(|| value.to_string());
}

/// Collect response headers for the guest; unreadable coding values stay
/// visible as an opaque sentinel so the encoding check fails closed.
fn guest_response_headers(headers: &reqwest::header::HeaderMap) -> HashMap<String, String> {
    let mut collected = HashMap::new();
    for (name, value) in headers {
        let value = match value.to_str() {
            Ok(value) => value,
            Err(_) if name == "content-encoding" || name == "transfer-encoding" => "opaque-invalid",
            Err(_) => continue,
        };
        append_guest_response_header(&mut collected, name.as_str(), value);
    }
    collected
}

/// True when response headers are unreadable or declare an opaque body
/// coding: Content-Encoding allows only identity, and Transfer-Encoding
/// passes only when hyper removes the framing (see
/// `transfer_coding_keeps_framing`).
fn guest_body_encoding_is_opaque(headers_json: &str) -> bool {
    let Ok(map) = serde_json::from_str::<HashMap<String, String>>(headers_json) else {
        return true;
    };
    map.iter().any(|(name, value)| {
        if name.eq_ignore_ascii_case("content-encoding") {
            value.split(',').any(|token| {
                !token.trim().is_empty() && !token.trim().eq_ignore_ascii_case("identity")
            })
        } else if name.eq_ignore_ascii_case("transfer-encoding") {
            transfer_coding_keeps_framing(value)
        } else {
            false
        }
    })
}

/// hyper removes exactly one chunked layer, and only when the last list
/// element of the last Transfer-Encoding field is `chunked`. The guest map
/// comma-joins the fields in order, so the same rule applies to the joined
/// value: anything but exactly one `chunked` token in last position leaves
/// chunk framing or a coding in the body, which can split an echoed
/// credential past the byte scrub (WI#419 IV-1 parity, run-143 JQ).
fn transfer_coding_keeps_framing(value: &str) -> bool {
    let tokens: Vec<&str> = value.split(',').map(str::trim).collect();
    let non_empty = tokens.iter().filter(|token| !token.is_empty()).count();
    let last_is_chunked = tokens
        .last()
        .is_some_and(|token| token.eq_ignore_ascii_case("chunked"));
    !(non_empty == 1 && last_is_chunked)
}

/// Extract the hostname from a URL string.
///
/// Returns `None` for malformed URLs or non-HTTP(S) schemes.
fn extract_host_from_url(url: &str) -> Option<String> {
    let parsed = url::Url::parse(url).ok()?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return None;
    }
    parsed.host_str().map(|h| {
        h.strip_prefix('[')
            .and_then(|v| v.strip_suffix(']'))
            .unwrap_or(h)
            .to_lowercase()
    })
}

fn should_skip_response_leak_scan(url: &str) -> bool {
    url::Url::parse(url).is_ok_and(|parsed| {
        // Loopback endpoints (127.0.0.1, localhost): trusted local services
        // like xmpp-bridge. Their responses can contain base64-encoded
        // attachment data that triggers false-positive secret pattern matches
        // (e.g. a Google API key regex matching inside binary attachment
        // bytes). The leak scanner exists to prevent exfiltration to external
        // services; loopback is not an exfiltration vector. Inbound messages
        // are still checked by the safety layer before reaching the LLM.
        matches!(parsed.scheme(), "http" | "https")
            && parsed.host_str().is_some_and(|host| {
                host.eq_ignore_ascii_case("127.0.0.1") || host.eq_ignore_ascii_case("localhost")
            })
    })
}

/// Pre-resolve host credentials for all HTTP capability mappings.
///
/// Called once per callback (in async context, before spawn_blocking) so the
/// synchronous WASM host function can inject credentials without needing async
/// access to the secrets store.
///
/// Silently skips credentials that can't be resolved (e.g., missing secrets).
/// The channel will get a 401/403 from the API, which is the expected UX when
/// auth hasn't been configured yet.
async fn resolve_channel_host_credentials(
    channel_name: &str,
    capabilities: &ChannelCapabilities,
    store: Option<&(dyn SecretsStore + Send + Sync)>,
    owner_scope_id: &str,
) -> Vec<ResolvedHostCredential> {
    let http_cap = match &capabilities.tool_capabilities.http {
        Some(cap) => cap,
        None => return Vec::new(),
    };

    if http_cap.credentials.is_empty() {
        return Vec::new();
    }

    let mut resolved = Vec::new();

    for mapping in http_cap.credentials.values() {
        // Skip UrlPath credentials; they're handled by placeholder substitution
        if matches!(
            mapping.location,
            crate::secrets::CredentialLocation::UrlPath { .. }
        ) {
            continue;
        }

        let managed_secret =
            crate::channels::wasm::managed_channel_secret_env(channel_name, &mapping.secret_name);
        let secret = if let Some(secret) = managed_secret {
            secret
        } else {
            let Some(store) = store else {
                continue;
            };
            match store
                .get_decrypted(owner_scope_id, &mapping.secret_name)
                .await
            {
                Ok(s) => s,
                Err(e) => {
                    tracing::debug!(
                        secret_name = %mapping.secret_name,
                        error = %e,
                        "Could not resolve credential for WASM channel (auth may not be configured)"
                    );
                    continue;
                }
            }
        };

        let mut injected = InjectedCredentials::empty();
        inject_credential(&mut injected, &mapping.location, &secret);

        if injected.is_empty() {
            continue;
        }

        resolved.push(ResolvedHostCredential {
            host_patterns: mapping.host_patterns.clone(),
            headers: injected.headers,
            query_params: injected.query_params,
            secret_value: secret.expose().to_string(),
        });
    }

    if !resolved.is_empty() {
        tracing::debug!(
            count = resolved.len(),
            "Pre-resolved host credentials for WASM channel execution"
        );
    }

    resolved
}

// ============================================================================
// Attachment Helpers
// ============================================================================

/// Maximum total attachment size (50 MB).
const MAX_TOTAL_ATTACHMENT_BYTES: u64 = 50 * 1024 * 1024;

/// Detect MIME type from file extension using the `mime_guess` crate.
fn mime_from_extension(path: &str) -> String {
    mime_guess::from_path(path)
        .first_or_octet_stream()
        .to_string()
}

/// Read attachment files from disk and build WIT attachment records.
///
/// Validates total size against `MAX_TOTAL_ATTACHMENT_BYTES`.
fn read_attachments(paths: &[String]) -> Result<Vec<wit_channel::Attachment>, String> {
    if paths.is_empty() {
        return Ok(Vec::new());
    }

    let mut attachments = Vec::with_capacity(paths.len());
    let mut total_bytes: u64 = 0;
    // WI#1003: attachments are readable only from `<base_dir>/workspace`,
    // `<base_dir>/projects`, or the daemon temp dir (WI#991: a managed
    // tenant's private scratch dir). The tenant state dir itself is not an
    // attachment root, so `config.toml`, `.env` and the database cannot be
    // read back out through a channel. MessageTool forwards canonical paths;
    // the same shared check runs here for every other responder.
    let base_dir = crate::bootstrap::lunarwing_base_dir();

    for path in paths {
        let validated =
            crate::tools::builtin::path_utils::validate_attachment_path(path, &base_dir)
                .map_err(|e| format!("Invalid attachment path '{}': {}", path, e))?;

        // Pre-check file size before reading into memory to avoid OOM
        let file_size = std::fs::metadata(&validated)
            .map_err(|e| format!("Failed to stat attachment '{}': {}", validated.display(), e))?
            .len();
        total_bytes += file_size;
        if total_bytes > MAX_TOTAL_ATTACHMENT_BYTES {
            return Err(format!(
                "Total attachment size exceeds {} MB limit",
                MAX_TOTAL_ATTACHMENT_BYTES / (1024 * 1024)
            ));
        }

        let data = std::fs::read(&validated)
            .map_err(|e| format!("Failed to read attachment '{}': {}", validated.display(), e))?;

        let filename = validated
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("file")
            .to_string();

        let mime_type = mime_from_extension(path);

        attachments.push(wit_channel::Attachment {
            filename,
            mime_type,
            data,
        });
    }

    Ok(attachments)
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    use axum::body::Bytes;
    use axum::extract::State;
    use axum::http::{HeaderMap, StatusCode};
    use axum::response::IntoResponse;
    use axum::routing::{get, post};
    use axum::{Json, Router};
    use tracing_test::traced_test;

    use crate::channels::Channel;
    use crate::channels::OutgoingResponse;
    use crate::channels::wasm::capabilities::ChannelCapabilities;
    use crate::channels::wasm::error::WasmChannelError;
    use crate::channels::wasm::host::{ChannelHostState, EmittedMessage, MAX_EMITS_PER_EXECUTION};
    use crate::channels::wasm::runtime::{
        PreparedChannelModule, WasmChannelRuntime, WasmChannelRuntimeConfig,
    };
    use crate::channels::wasm::schema::ChannelCapabilitiesFile;
    use crate::channels::wasm::wrapper::{
        ChannelStoreData, EmitDispatchContext, GuestLogSignals, HttpResponse,
        POLL_FAILURE_HEALTH_THRESHOLD, SEND_AUTH_ESCALATION_THRESHOLD, SEND_AUTH_RETRY_INTERVAL,
        WasmChannel, WasmChannelHealthState, is_weechat_wait_endpoint,
        resolve_owner_broadcast_target, status_to_wit, uses_owner_broadcast_target,
    };
    use crate::pairing::PairingStore;
    use crate::testing::credentials::TEST_COLON_FORMAT_TOKEN;
    use crate::tools::wasm::ResourceLimits;

    /// Age the send park past its re-probe interval so the next broadcast
    /// attempts the relay again (WI#1187 test-only; production waits the real
    /// `SEND_AUTH_RETRY_INTERVAL`).
    async fn expire_send_auth_reprobe(channel: &WasmChannel) {
        let mut park = channel.send_auth_park.write().await;
        park.last_rejection_epoch_ms = park.last_rejection_epoch_ms.saturating_sub(
            channel
                .send_auth_retry_interval_override
                .unwrap_or(SEND_AUTH_RETRY_INTERVAL)
                .as_millis() as u64,
        );
    }

    /// Drive `record_send_auth_signal` the way a completed dispatch does:
    /// stamp the callback's dispatch revision as current first, then record.
    async fn record_as_current_dispatch(
        channel: &WasmChannel,
        signals: GuestLogSignals,
        delivered: bool,
    ) {
        let revision = channel.begin_send_dispatch();
        channel
            .record_send_auth_signal(signals, delivered, revision)
            .await;
    }

    fn create_test_channel() -> WasmChannel {
        create_test_channel_with_owner_scope("default")
    }

    fn create_test_channel_with_owner_scope(owner_scope_id: &str) -> WasmChannel {
        let config = WasmChannelRuntimeConfig::for_testing();
        let runtime = Arc::new(WasmChannelRuntime::new(config).unwrap());

        let prepared = Arc::new(PreparedChannelModule {
            name: "test".to_string(),
            description: "Test channel".to_string(),
            component: None,
            limits: ResourceLimits::default(),
        });

        let capabilities = ChannelCapabilities::for_channel("test").with_path("/webhook/test");

        WasmChannel::new(
            runtime,
            prepared,
            capabilities,
            owner_scope_id,
            "{}".to_string(),
            Arc::new(PairingStore::new()),
            None,
        )
    }

    #[test]
    fn test_channel_epoch_deadline_uses_module_timeout() {
        let mut channel = create_test_channel();
        Arc::get_mut(&mut channel.prepared).unwrap().limits.timeout =
            std::time::Duration::from_secs(20);
        let engine = channel.runtime.engine();
        let module = wasmtime::Module::new(engine, r#"(module (func (export "noop")))"#).unwrap();
        let mut store = WasmChannel::create_store(
            &channel.runtime,
            &channel.prepared,
            &channel.capabilities,
            HashMap::new(),
            Vec::new(),
            Arc::clone(&channel.pairing_store),
            channel.allowed_bridge_origins.clone(),
        )
        .unwrap();
        let instance = wasmtime::Instance::new(&mut store, &module, &[]).unwrap();
        let noop = instance
            .get_typed_func::<(), ()>(&mut store, "noop")
            .unwrap();

        for _ in 0..20 {
            engine.increment_epoch();
        }
        noop.call(&mut store, ())
            .expect("store must outlast the 5s caller timeout under its separate 20s budget");

        for _ in 0..21 {
            engine.increment_epoch();
        }
        let error = noop.call(&mut store, ()).unwrap_err();
        assert_eq!(error.downcast_ref(), Some(&wasmtime::Trap::Interrupt));
    }

    #[tokio::test]
    #[traced_test]
    async fn update_config_logs_secret_keys_but_not_values() {
        const XMPP_SENTINEL: &str = "chpar-001-xmpp-password-sentinel";
        const WEECHAT_SENTINEL: &str = "chpar-001-weechat-password-sentinel";

        let channel = create_test_channel();
        channel
            .update_config(HashMap::from([
                (
                    "xmpp_password".to_string(),
                    serde_json::Value::String(XMPP_SENTINEL.to_string()),
                ),
                (
                    "relay_password".to_string(),
                    serde_json::Value::String(WEECHAT_SENTINEL.to_string()),
                ),
            ]))
            .await;

        assert!(logs_contain("Updated channel config"));
        assert!(logs_contain("xmpp_password"));
        assert!(logs_contain("relay_password"));
        assert!(
            !logs_contain(XMPP_SENTINEL),
            "XMPP secret value appeared in captured logs"
        );
        assert!(
            !logs_contain(WEECHAT_SENTINEL),
            "WeeChat secret value appeared in captured logs"
        );
    }

    macro_rules! require_xmpp_wasm {
        () => {
            if !xmpp_wasm_path().exists() {
                let msg = format!(
                    "XMPP WASM module not found at {:?}. Build with: cd channels-src/xmpp && ./build.sh",
                    xmpp_wasm_path()
                );
                if std::env::var("CI").is_ok() {
                    panic!("{}", msg);
                }
                eprintln!("Skipping test: {}", msg);
                return;
            }
        };
    }

    macro_rules! require_weechat_wasm {
        () => {
            if !weechat_wasm_path().exists() {
                let msg = format!(
                    "WeeChat WASM module not found at {:?}. Build with: cd ../lunarwing_weechat_wss/weechat_relay && ./build.sh",
                    weechat_wasm_path()
                );
                if std::env::var("CI").is_ok() {
                    panic!("{}", msg);
                }
                eprintln!("Skipping test: {}", msg);
                return;
            }
        };
    }

    fn xmpp_wasm_path() -> std::path::PathBuf {
        let manifest_dir = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"));
        let bundled = manifest_dir.join("channels-src/xmpp/xmpp.wasm");
        if bundled.exists() {
            return bundled;
        }

        let target =
            manifest_dir.join("channels-src/xmpp/target/wasm32-wasip2/release/xmpp_channel.wasm");
        if target.exists() {
            return target;
        }

        let base_installed = crate::bootstrap::lunarwing_base_dir().join("channels/xmpp.wasm");
        if base_installed.exists() {
            return base_installed;
        }

        if let Some(home) = std::env::var_os("HOME") {
            // Legacy default base dir, kept for pre-rename installs.
            let installed = std::path::PathBuf::from(home).join(".ironclaw/channels/xmpp.wasm");
            if installed.exists() {
                return installed;
            }
        }

        bundled
    }

    fn weechat_source_dir() -> std::path::PathBuf {
        std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../lunarwing_weechat_wss/weechat_relay")
    }

    fn weechat_wasm_path() -> std::path::PathBuf {
        let source_dir = weechat_source_dir();
        let target = source_dir.join("target/wasm32-wasip2/release/weechat_relay_channel.wasm");
        if target.exists() {
            return target;
        }

        let installed = crate::bootstrap::lunarwing_base_dir().join("channels/weechat.wasm");
        if installed.exists() {
            return installed;
        }

        target
    }

    async fn create_real_xmpp_channel(config_json: &str) -> WasmChannel {
        let runtime =
            Arc::new(WasmChannelRuntime::new(WasmChannelRuntimeConfig::for_testing()).unwrap());
        let wasm_bytes = std::fs::read(xmpp_wasm_path()).expect("Failed to read XMPP WASM module");
        let prepared = runtime
            .prepare("xmpp", &wasm_bytes, None, Some("XMPP".to_string()))
            .await
            .expect("Failed to prepare XMPP WASM module");

        WasmChannel::new(
            runtime,
            prepared,
            ChannelCapabilities::for_channel("xmpp"),
            "default",
            config_json.to_string(),
            Arc::new(PairingStore::new()),
            None,
        )
    }

    async fn create_real_weechat_channel(config_json: &str) -> WasmChannel {
        create_real_weechat_channel_with_secrets(config_json, None).await
    }

    async fn create_real_weechat_channel_with_secrets(
        config_json: &str,
        secrets_store: Option<Arc<dyn crate::secrets::SecretsStore + Send + Sync>>,
    ) -> WasmChannel {
        let runtime =
            Arc::new(WasmChannelRuntime::new(WasmChannelRuntimeConfig::for_testing()).unwrap());
        let wasm_bytes =
            std::fs::read(weechat_wasm_path()).expect("Failed to read WeeChat WASM module");
        let prepared = runtime
            .prepare("weechat", &wasm_bytes, None, Some("WeeChat".to_string()))
            .await
            .expect("Failed to prepare WeeChat WASM module");
        let capabilities = ChannelCapabilitiesFile::from_bytes(
            &std::fs::read(weechat_source_dir().join("weechat.capabilities.json"))
                .expect("Failed to read WeeChat capabilities"),
        )
        .expect("Failed to parse WeeChat capabilities")
        .to_capabilities();

        let channel = WasmChannel::new(
            runtime,
            prepared,
            capabilities,
            "default",
            config_json.to_string(),
            Arc::new(PairingStore::new()),
            None,
        );
        if let Some(secrets_store) = secrets_store {
            channel.with_secrets_store(secrets_store)
        } else {
            channel
        }
    }

    async fn create_weechat_auth_test_channel(
        adapter_url: &str,
    ) -> (
        WasmChannel,
        Arc<dyn crate::secrets::SecretsStore + Send + Sync>,
    ) {
        use crate::secrets::{CreateSecretParams, SecretsStore};

        let secrets_store: Arc<dyn SecretsStore + Send + Sync> =
            Arc::new(crate::testing::credentials::test_secrets_store());
        secrets_store
            .create(
                "default",
                CreateSecretParams::new("weechat_relay_password", "old"),
            )
            .await
            .expect("old WeeChat relay secret should be stored");
        let config = serde_json::json!({
            "display_name": "WeeChat",
            "relay_url": adapter_url,
            "relay_password": "old",
            "connection_mode": "websocket",
            "ws_adapter_url": adapter_url,
            "dm_policy": "open",
            "group_policy": "allowlist",
            "poll_interval_seconds": 3
        })
        .to_string();
        let mut channel =
            create_real_weechat_channel_with_secrets(&config, Some(Arc::clone(&secrets_store)))
                .await;
        channel.capabilities.min_poll_interval_ms = 3_000;
        (channel, secrets_store)
    }

    #[derive(Debug, Clone)]
    struct RecordedWeechatInput {
        authorization: Option<String>,
        payload: serde_json::Value,
    }

    /// How the controllable mock relay answers `/api/input` (WI#1187).
    #[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
    enum MockRelayScript {
        /// Answer every send with the relay's documented invalid-password 401.
        RejectInvalidPassword,
        /// Accept every send with 204.
        #[default]
        Accept,
    }

    /// Recorded sends plus the current script, so a test can flip the relay's
    /// behavior mid-run (credential rotation) and assert exact request counts.
    #[derive(Debug, Default)]
    struct ControllableMockRelay {
        inputs: Vec<RecordedWeechatInput>,
        script: MockRelayScript,
    }

    impl ControllableMockRelay {
        fn request_count(&self) -> usize {
            self.inputs.len()
        }
    }

    /// A mock WeeChat relay whose `/api/input` behavior the test controls
    /// through `Arc<Mutex<ControllableMockRelay>>`. Unlike
    /// [`start_mock_weechat_relay`] (always accepts except the missing DM
    /// buffer), this relay can answer the documented invalid-password 401 so
    /// the real guest classifies a genuine credential rejection (WI#1187).
    async fn start_controllable_mock_relay() -> (
        String,
        Arc<Mutex<ControllableMockRelay>>,
        tokio::task::JoinHandle<()>,
    ) {
        let state = Arc::new(Mutex::new(ControllableMockRelay::default()));
        let app = Router::new()
            .route(
                "/api/version",
                get(|| async {
                    Json(serde_json::json!({
                        "weechat_version": "test",
                        "relay_api_version": "2"
                    }))
                }),
            )
            .route(
                "/api/buffers",
                get(|| async { Json(serde_json::json!([])) }),
            )
            .route(
                "/api/input",
                post(
                    |State(state): State<Arc<Mutex<ControllableMockRelay>>>,
                     headers: HeaderMap,
                     body: Bytes| async move {
                        let payload: serde_json::Value = serde_json::from_slice(&body)
                            .expect("WeeChat input payload should be valid JSON");
                        let authorization = headers
                            .get(axum::http::header::AUTHORIZATION)
                            .and_then(|value| value.to_str().ok())
                            .map(ToOwned::to_owned);
                        let script = {
                            let mut state = state
                                .lock()
                                .unwrap_or_else(|poisoned| poisoned.into_inner());
                            state.inputs.push(RecordedWeechatInput {
                                authorization,
                                payload,
                            });
                            state.script
                        };
                        match script {
                            MockRelayScript::RejectInvalidPassword => (
                                axum::http::StatusCode::UNAUTHORIZED,
                                serde_json::json!({"error": "Invalid password"}).to_string(),
                            ),
                            MockRelayScript::Accept => {
                                (axum::http::StatusCode::NO_CONTENT, String::new())
                            }
                        }
                        .into_response()
                    },
                ),
            )
            .with_state(Arc::clone(&state));

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("Failed to bind controllable mock WeeChat relay");
        let address = listener.local_addr().expect("Missing mock relay address");
        let task = tokio::spawn(async move {
            axum::serve(listener, app)
                .await
                .expect("Controllable mock WeeChat relay failed");
        });
        (format!("http://{address}"), state, task)
    }

    async fn start_mock_weechat_relay() -> (
        String,
        Arc<Mutex<Vec<RecordedWeechatInput>>>,
        tokio::task::JoinHandle<()>,
    ) {
        let requests = Arc::new(Mutex::new(Vec::new()));
        let app = Router::new()
            .route(
                "/api/version",
                get(|| async {
                    Json(serde_json::json!({
                        "weechat_version": "test",
                        "relay_api_version": "2"
                    }))
                }),
            )
            .route(
                "/api/buffers",
                get(|| async { Json(serde_json::json!([])) }),
            )
            .route(
                "/api/input",
                post(
                    |State(requests): State<Arc<Mutex<Vec<RecordedWeechatInput>>>>,
                     headers: HeaderMap,
                     body: Bytes| async move {
                        let payload: serde_json::Value = serde_json::from_slice(&body)
                            .expect("WeeChat input payload should be valid JSON");
                        let authorization = headers
                            .get(axum::http::header::AUTHORIZATION)
                            .and_then(|value| value.to_str().ok())
                            .map(ToOwned::to_owned);
                        let missing_dm_buffer =
                            payload["buffer_name"].as_str() == Some("irc.libera.alice");
                        requests
                            .lock()
                            .unwrap_or_else(|poisoned| poisoned.into_inner())
                            .push(RecordedWeechatInput {
                                authorization,
                                payload,
                            });
                        if missing_dm_buffer {
                            StatusCode::NOT_FOUND
                        } else {
                            StatusCode::NO_CONTENT
                        }
                    },
                ),
            )
            .with_state(Arc::clone(&requests));

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("Failed to bind mock WeeChat relay");
        let address = listener.local_addr().expect("Missing mock relay address");
        let task = tokio::spawn(async move {
            axum::serve(listener, app)
                .await
                .expect("Mock WeeChat relay failed");
        });
        (format!("http://{address}"), requests, task)
    }

    struct RelayPasswordEnvGuard(Option<std::ffi::OsString>);

    impl RelayPasswordEnvGuard {
        fn without_managed_password() -> Self {
            let previous = std::env::var_os("RELAY_PASSWORD");
            unsafe {
                std::env::remove_var("RELAY_PASSWORD");
            }
            Self(previous)
        }
    }

    impl Drop for RelayPasswordEnvGuard {
        fn drop(&mut self) {
            unsafe {
                if let Some(value) = self.0.take() {
                    std::env::set_var("RELAY_PASSWORD", value);
                } else {
                    std::env::remove_var("RELAY_PASSWORD");
                }
            }
        }
    }

    async fn start_mock_weechat_auth_adapter(
        rejected_wait_requests: usize,
    ) -> (
        String,
        Arc<Mutex<Vec<Option<String>>>>,
        tokio::task::JoinHandle<()>,
    ) {
        let requests = Arc::new(Mutex::new(Vec::new()));
        let app = Router::new()
            .route(
                "/api/version",
                get(|| async {
                    Json(serde_json::json!({
                        "weechat_version": "test",
                        "relay_api_version": "2"
                    }))
                }),
            )
            .route(
                "/api/buffers",
                get(|| async { Json(serde_json::json!([])) }),
            )
            .route(
                "/api/health",
                get(|| async { Json(serde_json::json!({"event_cursor": 0})) }),
            )
            .route("/api/config", get(|| async { Json(serde_json::json!({})) }))
            .route(
                "/api/wait",
                get(
                    move |State(requests): State<Arc<Mutex<Vec<Option<String>>>>>,
                          headers: HeaderMap| async move {
                        let authorization = headers
                            .get(axum::http::header::AUTHORIZATION)
                            .and_then(|value| value.to_str().ok())
                            .map(ToOwned::to_owned);
                        let request_count = {
                            let mut requests = requests
                                .lock()
                                .unwrap_or_else(|poisoned| poisoned.into_inner());
                            requests.push(authorization.clone());
                            requests.len()
                        };
                        if authorization.as_deref() == Some("Basic cGxhaW46b2xk")
                            && request_count <= rejected_wait_requests
                        {
                            StatusCode::UNAUTHORIZED.into_response()
                        } else {
                            Json(serde_json::json!({"cursor": 1, "events": []})).into_response()
                        }
                    },
                ),
            )
            .with_state(Arc::clone(&requests));

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("Failed to bind mock WeeChat auth adapter");
        let address = listener.local_addr().expect("Missing mock adapter address");
        let task = tokio::spawn(async move {
            axum::serve(listener, app)
                .await
                .expect("Mock WeeChat auth adapter failed");
        });
        (format!("http://{address}"), requests, task)
    }

    async fn wait_for_weechat_wait_requests(
        requests: &Arc<Mutex<Vec<Option<String>>>>,
        expected_count: usize,
    ) {
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let request_count = requests
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .len();
                if request_count >= expected_count {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("WeeChat wait request did not arrive in time");
    }

    #[test]
    fn test_channel_name() {
        let channel = create_test_channel();
        assert_eq!(channel.name(), "test");
    }

    #[test]
    fn test_http_response_ok() {
        let response = HttpResponse::ok();
        assert_eq!(response.status, 200);
        assert!(response.body.is_empty());
    }

    #[test]
    fn test_http_response_json() {
        let response = HttpResponse::json(serde_json::json!({"key": "value"}));
        assert_eq!(response.status, 200);
        assert_eq!(
            response.headers.get("Content-Type"),
            Some(&"application/json".to_string())
        );
    }

    #[test]
    fn test_http_response_error() {
        let response = HttpResponse::error(400, "Bad request");
        assert_eq!(response.status, 400);
        assert_eq!(response.body, b"Bad request");
    }

    #[tokio::test]
    async fn test_channel_start_and_shutdown() {
        let channel = create_test_channel();

        // Start should succeed
        let stream = channel.start().await;
        assert!(stream.is_ok());

        // Health check should pass
        assert!(channel.health_check().await.is_ok());

        // Shutdown should succeed
        assert!(channel.shutdown().await.is_ok());

        // Health check should fail after shutdown
        assert!(channel.health_check().await.is_err());
    }

    #[tokio::test]
    async fn test_broadcast_delegates_to_call_on_broadcast() {
        let channel = create_test_channel();
        // With `component: None`, call_on_broadcast short-circuits to Ok(()).
        let result = channel
            .broadcast("146032821", OutgoingResponse::text("hello"))
            .await;
        assert!(result.is_ok());
    }

    #[tokio::test]
    async fn test_real_xmpp_respond_can_read_runtime_config_after_start() {
        require_xmpp_wasm!();

        let channel = create_real_xmpp_channel(
            &serde_json::json!({
                "display_name": "XMPP",
                "bridge_url": "http://127.0.0.1:1",
                "xmpp_jid": "bot@example.com",
                "xmpp_password": "secret",
                "dm_policy": "open",
                "polling_enabled": false
            })
            .to_string(),
        )
        .await;
        let _stream = channel.start().await.expect("Channel should start");

        let msg = crate::channels::IncomingMessage::new("xmpp", "tester@example.com", "hello")
            .with_metadata(serde_json::json!({
                "xmpp_target": "tester@example.com",
                "xmpp_type": "chat"
            }));

        let err = channel
            .respond(&msg, crate::channels::OutgoingResponse::text("reply"))
            .await
            .expect_err("respond should fail without a reachable bridge");
        assert!(
            !err.to_string()
                .contains("xmpp runtime config is unavailable"),
            "respond lost persisted runtime config: {err}"
        );

        channel.shutdown().await.expect("Shutdown should succeed");
    }

    #[tokio::test]
    async fn test_real_xmpp_broadcast_can_read_runtime_config_after_start() {
        require_xmpp_wasm!();

        let channel = create_real_xmpp_channel(
            &serde_json::json!({
                "display_name": "XMPP",
                "bridge_url": "http://127.0.0.1:1",
                "xmpp_jid": "bot@example.com",
                "xmpp_password": "secret",
                "dm_policy": "open",
                "polling_enabled": false
            })
            .to_string(),
        )
        .await;
        let _stream = channel.start().await.expect("Channel should start");

        let err = channel
            .broadcast(
                "tester@example.com",
                crate::channels::OutgoingResponse::text("proactive reply"),
            )
            .await
            .expect_err("broadcast should fail without a reachable bridge");
        assert!(
            !err.to_string()
                .contains("xmpp runtime config is unavailable"),
            "broadcast lost persisted runtime config: {err}"
        );

        channel.shutdown().await.expect("Shutdown should succeed");
    }

    #[tokio::test]
    async fn test_real_weechat_broadcast_sends_explicit_group_and_dm_targets() {
        require_weechat_wasm!();

        let (relay_url, requests, relay_task) = start_mock_weechat_relay().await;
        let channel = create_real_weechat_channel(
            &serde_json::json!({
                "display_name": "WeeChat",
                "relay_url": relay_url,
                "relay_password": "not-a-real-secret",
                "connection_mode": "http",
                "ws_adapter_url": "",
                "dm_policy": "pairing",
                "group_policy": "allowlist",
                "max_chunk_length": 420,
                "poll_interval_seconds": 3
            })
            .to_string(),
        )
        .await;
        channel
            .call_on_start()
            .await
            .expect("WeeChat channel should initialize against mock relay");

        channel
            .broadcast(
                "irc.libera.#lunarwing",
                OutgoingResponse::text("group hello"),
            )
            .await
            .expect("explicit WeeChat group broadcast should succeed");
        channel
            .broadcast("irc.libera.alice", OutgoingResponse::text("direct hello"))
            .await
            .expect("explicit WeeChat DM broadcast should use server-buffer fallback");

        let invalid = channel
            .broadcast("alice", OutgoingResponse::text("must not send"))
            .await
            .expect_err("ambiguous WeeChat target should fail through Channel::broadcast");
        assert!(invalid.to_string().contains("irc.<network>"));

        let captured = requests
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone();
        assert_eq!(captured.len(), 3, "unexpected WeeChat input requests");
        assert_eq!(
            captured[0].payload,
            serde_json::json!({
                "buffer_name": "irc.libera.#lunarwing",
                "command": "group hello"
            })
        );
        assert_eq!(
            captured[1].payload,
            serde_json::json!({
                "buffer_name": "irc.libera.alice",
                "command": "direct hello"
            })
        );
        assert_eq!(
            captured[2].payload,
            serde_json::json!({
                "buffer_name": "irc.server.libera",
                "command": "/msg alice direct hello"
            })
        );
        for request in &captured {
            let authorization = request
                .authorization
                .as_deref()
                .expect("WeeChat relay request should include Basic authorization");
            assert!(authorization.starts_with("Basic "));
            assert!(!authorization.contains("not-a-real-secret"));
        }

        relay_task.abort();
    }

    #[tokio::test]
    async fn rejected_credential_broadcasts_park_and_recover_through_the_relay() {
        // WI#1187 BBO-3/1 through the real guest: the relay answers /api/input
        // with the documented invalid-password 401, then the operator rotates
        // the credential. Request counts must show exactly the attempted sends
        // (never a guest call while parked), and the channel must recover once
        // the relay accepts the new credential.
        require_weechat_wasm!();

        let (relay_url, requests, relay_task) = start_controllable_mock_relay().await;
        let channel = create_real_weechat_channel(
            &serde_json::json!({
                "display_name": "WeeChat",
                "relay_url": relay_url,
                "relay_password": "wrong-password",
                "connection_mode": "http",
                "ws_adapter_url": "",
                "dm_policy": "pairing",
                "group_policy": "allowlist",
                "max_chunk_length": 420,
                "poll_interval_seconds": 3
            })
            .to_string(),
        )
        .await;
        let _stream = channel
            .start()
            .await
            .expect("WeeChat channel should start against mock relay");
        channel
            .call_on_start()
            .await
            .expect("WeeChat channel should initialize against mock relay");

        // The relay rejects with the documented invalid-password condition.
        requests
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .script = MockRelayScript::RejectInvalidPassword;

        // First actual send: the relay rejects and the channel parks.
        let rejection = channel
            .broadcast("irc.libera.#lunarwing", OutgoingResponse::text("first"))
            .await
            .expect_err("the relay must reject the wrong password");
        assert!(
            rejection.to_string().contains("credential_rejected"),
            "{rejection}"
        );

        // A parked broadcast does not reach the relay at all.
        let skipped = channel
            .broadcast("irc.libera.#lunarwing", OutgoingResponse::text("skipped"))
            .await
            .expect_err("a parked broadcast must not reach the relay");
        assert!(skipped.to_string().contains("parked"), "{skipped}");

        let attempted = requests
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .request_count();
        assert_eq!(attempted, 1, "only actual sends reach the relay, not skips");

        // The timed re-probe attempts the send again: two more actual
        // rejections, then the escalation threshold fires.
        expire_send_auth_reprobe(&channel).await;
        let second = channel
            .broadcast("irc.libera.#lunarwing", OutgoingResponse::text("second"))
            .await
            .expect_err("the re-probe must reject again");
        assert!(second.to_string().contains("credential_rejected"));
        expire_send_auth_reprobe(&channel).await;
        let third = channel
            .broadcast("irc.libera.#lunarwing", OutgoingResponse::text("third"))
            .await
            .expect_err("the third actual send must reject");
        assert!(third.to_string().contains("credential_rejected"));

        // Escalation fired: health names the rotation.
        let health = channel
            .health_check()
            .await
            .expect_err("three rejected sends must fail health");
        assert!(health.to_string().contains("needs rotation"));

        // The operator rotates the credential (which wakes the park
        // immediately) and the relay starts accepting.
        requests
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .script = MockRelayScript::Accept;
        channel
            .set_credential("RELAY_PASSWORD", "rotated-password".to_string())
            .await;
        channel
            .broadcast("irc.libera.#lunarwing", OutgoingResponse::text("recovered"))
            .await
            .expect("the rotated credential must be accepted");
        assert!(
            channel.health_check().await.is_ok(),
            "a clean send must clear the send-side health"
        );

        channel
            .shutdown()
            .await
            .expect("WeeChat channel should stop");
        relay_task.abort();
    }

    #[tokio::test]
    async fn weechat_wait_auth_failure_pauses_polling_until_secret_refresh() {
        use crate::secrets::CreateSecretParams;

        require_weechat_wasm!();
        let _env_lock = crate::channels::wasm::WEECHAT_MANAGED_ENV_LOCK.lock().await;
        let _relay_password_guard = RelayPasswordEnvGuard::without_managed_password();
        let (adapter_url, requests, adapter_task) =
            start_mock_weechat_auth_adapter(usize::MAX).await;
        let (channel, secrets_store) = create_weechat_auth_test_channel(&adapter_url).await;

        let _stream = channel.start().await.expect("WeeChat channel should start");
        wait_for_weechat_wait_requests(&requests, 1).await;
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if let Err(error) = channel.health_check().await
                    && error.to_string().contains("authentication rejected")
                {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("HTTP 401 should mark the WeeChat channel unhealthy");

        tokio::time::sleep(Duration::from_millis(3_200)).await;
        assert_eq!(
            requests
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .len(),
            1,
            "polling should stay paused after the first rejected credential"
        );

        secrets_store
            .create(
                "default",
                CreateSecretParams::new("weechat_relay_password", "new"),
            )
            .await
            .expect("refreshed WeeChat relay secret should be stored");
        channel
            .set_credential("WEECHAT_RELAY_PASSWORD", "new".to_string())
            .await;
        channel
            .call_on_start()
            .await
            .expect("WeeChat startup callback should refresh successfully");
        wait_for_weechat_wait_requests(&requests, 2).await;

        let recorded = requests
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone();
        assert_eq!(
            recorded,
            vec![
                Some("Basic cGxhaW46b2xk".to_string()),
                Some("Basic cGxhaW46bmV3".to_string())
            ]
        );
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if channel.health_check().await.is_ok() {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("successful poll with refreshed credentials should restore health");

        channel
            .shutdown()
            .await
            .expect("WeeChat channel should stop");
        adapter_task.abort();
    }

    #[tokio::test]
    async fn weechat_wait_transient_auth_failure_recovers_without_secret_refresh() {
        require_weechat_wasm!();
        let _env_lock = crate::channels::wasm::WEECHAT_MANAGED_ENV_LOCK.lock().await;
        let _relay_password_guard = RelayPasswordEnvGuard::without_managed_password();
        let (adapter_url, requests, adapter_task) = start_mock_weechat_auth_adapter(2).await;
        let (mut channel, _secrets_store) = create_weechat_auth_test_channel(&adapter_url).await;
        channel.poll_auth_retry_interval = Duration::from_millis(100);

        let _stream = channel.start().await.expect("WeeChat channel should start");
        wait_for_weechat_wait_requests(&requests, 3).await;
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if channel.health_check().await.is_ok() {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("transient HTTP 401 responses should recover without a credential update");

        let recorded = requests
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone();
        assert_eq!(
            recorded,
            vec![
                Some("Basic cGxhaW46b2xk".to_string()),
                Some("Basic cGxhaW46b2xk".to_string()),
                Some("Basic cGxhaW46b2xk".to_string()),
            ],
            "every retry must use the unchanged credential"
        );

        channel
            .shutdown()
            .await
            .expect("WeeChat channel should stop");
        adapter_task.abort();
    }

    #[tokio::test]
    async fn weechat_shutdown_stops_inner_polling_task() {
        require_weechat_wasm!();
        let _env_lock = crate::channels::wasm::WEECHAT_MANAGED_ENV_LOCK.lock().await;
        let _relay_password_guard = RelayPasswordEnvGuard::without_managed_password();
        let (adapter_url, requests, adapter_task) = start_mock_weechat_auth_adapter(0).await;
        let (channel, _secrets_store) = create_weechat_auth_test_channel(&adapter_url).await;

        let _stream = channel.start().await.expect("WeeChat channel should start");
        wait_for_weechat_wait_requests(&requests, 1).await;
        tokio::time::timeout(Duration::from_secs(5), channel.shutdown())
            .await
            .expect("shutdown should await the polling supervisor")
            .expect("WeeChat channel should stop");
        let stopped_request_count = requests
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .len();

        tokio::time::sleep(Duration::from_millis(3_200)).await;
        assert_eq!(
            requests
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .len(),
            stopped_request_count,
            "no poll tick may run after shutdown returns"
        );
        adapter_task.abort();
    }

    #[tokio::test]
    async fn test_execute_poll_no_wasm_returns_empty() {
        // When there's no WASM module (None component), execute_poll
        // should return an empty vector of messages
        let config = WasmChannelRuntimeConfig::for_testing();
        let runtime = Arc::new(WasmChannelRuntime::new(config).unwrap());

        let prepared = Arc::new(PreparedChannelModule {
            name: "poll-test".to_string(),
            description: "Test channel".to_string(),
            component: None, // No WASM module
            limits: ResourceLimits::default(),
        });

        let capabilities = ChannelCapabilities::for_channel("poll-test").with_polling(1000);
        let credentials = Arc::new(tokio::sync::RwLock::new(std::collections::HashMap::new()));
        let timeout = std::time::Duration::from_secs(5);

        let workspace_store = Arc::new(crate::channels::wasm::host::ChannelWorkspaceStore::new());

        let result = WasmChannel::execute_poll(
            "poll-test",
            &runtime,
            &prepared,
            &capabilities,
            &credentials,
            Vec::new(), // no host credentials in test
            Arc::new(PairingStore::new()),
            Arc::new(std::sync::RwLock::new(Vec::new())),
            timeout,
            &workspace_store,
        )
        .await;

        let result = result.unwrap();
        assert!(result.emitted_messages.is_empty());
        assert!(result.pending_writes.is_empty());
    }

    #[tokio::test]
    async fn test_dispatch_emitted_messages_sends_to_channel() {
        use crate::channels::wasm::host::EmittedMessage;

        let (tx, mut rx) = tokio::sync::mpsc::channel(10);
        let message_tx = Arc::new(tokio::sync::RwLock::new(Some(tx)));

        let rate_limiter = Arc::new(tokio::sync::RwLock::new(
            crate::channels::wasm::host::ChannelEmitRateLimiter::new(
                crate::channels::wasm::capabilities::EmitRateLimitConfig::default(),
            ),
        ));

        let messages = vec![
            EmittedMessage::new("user1", "Hello from polling!"),
            EmittedMessage::new("user2", "Another message"),
        ];

        let last_broadcast_metadata = Arc::new(tokio::sync::RwLock::new(None));
        let result = WasmChannel::dispatch_emitted_messages(
            EmitDispatchContext {
                channel_name: "test-channel",
                owner_scope_id: "default",
                owner_actor_id: None,
                message_tx: &message_tx,
                rate_limiter: &rate_limiter,
                last_broadcast_metadata: &last_broadcast_metadata,
                settings_store: None,
            },
            messages,
        )
        .await;

        assert!(result.is_ok()); // safety: test-only assertion

        // Verify messages were sent — no owner_actor_id, so both resolve to owner scope
        let msg1 = rx.try_recv().expect("Should receive first message"); // safety: test-only assertion
        assert_eq!(msg1.user_id, "default"); // safety: test-only assertion
        assert_eq!(msg1.sender_id, "user1"); // safety: test-only assertion
        assert_eq!(msg1.content, "Hello from polling!"); // safety: test-only assertion

        let msg2 = rx.try_recv().expect("Should receive second message"); // safety: test-only assertion
        assert_eq!(msg2.user_id, "default"); // safety: test-only assertion
        assert_eq!(msg2.sender_id, "user2"); // safety: test-only assertion
        assert_eq!(msg2.content, "Another message"); // safety: test-only assertion

        // No more messages
        assert!(rx.try_recv().is_err()); // safety: test-only assertion
    }

    #[tokio::test]
    async fn test_dispatch_emitted_messages_no_sender_returns_error() {
        use crate::channels::wasm::host::EmittedMessage;

        // No sender available (channel not started)
        let message_tx = Arc::new(tokio::sync::RwLock::new(None));
        let rate_limiter = Arc::new(tokio::sync::RwLock::new(
            crate::channels::wasm::host::ChannelEmitRateLimiter::new(
                crate::channels::wasm::capabilities::EmitRateLimitConfig::default(),
            ),
        ));

        let messages = vec![EmittedMessage::new("user1", "Hello!")];

        let last_broadcast_metadata = Arc::new(tokio::sync::RwLock::new(None));
        let result = WasmChannel::dispatch_emitted_messages(
            EmitDispatchContext {
                channel_name: "test-channel",
                owner_scope_id: "default",
                owner_actor_id: None,
                message_tx: &message_tx,
                rate_limiter: &rate_limiter,
                last_broadcast_metadata: &last_broadcast_metadata,
                settings_store: None,
            },
            messages,
        )
        .await;

        assert!(matches!(
            result,
            Err(WasmChannelError::CallbackFailed { .. })
        ));
    }

    #[tokio::test]
    async fn test_dispatch_emitted_messages_closed_sender_returns_error() {
        let (tx, rx) = tokio::sync::mpsc::channel(1);
        drop(rx);
        let message_tx = Arc::new(tokio::sync::RwLock::new(Some(tx)));
        let rate_limiter = Arc::new(tokio::sync::RwLock::new(
            crate::channels::wasm::host::ChannelEmitRateLimiter::new(
                crate::channels::wasm::capabilities::EmitRateLimitConfig::default(),
            ),
        ));
        let last_broadcast_metadata = Arc::new(tokio::sync::RwLock::new(None));

        let result = WasmChannel::dispatch_emitted_messages(
            EmitDispatchContext {
                channel_name: "test-channel",
                owner_scope_id: "default",
                owner_actor_id: None,
                message_tx: &message_tx,
                rate_limiter: &rate_limiter,
                last_broadcast_metadata: &last_broadcast_metadata,
                settings_store: None,
            },
            vec![EmittedMessage::new("user1", "Hello!")],
        )
        .await;

        assert!(matches!(
            result,
            Err(WasmChannelError::CallbackFailed { .. })
        ));
    }

    #[tokio::test]
    async fn test_dispatch_emitted_messages_oversized_batch_sends_nothing() {
        let (tx, mut rx) = tokio::sync::mpsc::channel(1);
        let message_tx = Arc::new(tokio::sync::RwLock::new(Some(tx)));
        let rate_limiter = Arc::new(tokio::sync::RwLock::new(
            crate::channels::wasm::host::ChannelEmitRateLimiter::new(
                crate::channels::wasm::capabilities::EmitRateLimitConfig::default(),
            ),
        ));
        let last_broadcast_metadata = Arc::new(tokio::sync::RwLock::new(None));

        let result = WasmChannel::dispatch_emitted_messages(
            EmitDispatchContext {
                channel_name: "test-channel",
                owner_scope_id: "default",
                owner_actor_id: None,
                message_tx: &message_tx,
                rate_limiter: &rate_limiter,
                last_broadcast_metadata: &last_broadcast_metadata,
                settings_store: None,
            },
            vec![
                EmittedMessage::new("user1", "first"),
                EmittedMessage::new("user2", "second"),
            ],
        )
        .await;

        assert!(matches!(
            result,
            Err(WasmChannelError::CallbackFailed { .. })
        ));
        assert!(rx.try_recv().is_err());
        assert_eq!(rate_limiter.read().await.minute_count(), 0);
    }

    #[tokio::test]
    async fn test_channel_with_polling_stores_shutdown_sender() {
        // Create a channel with polling capabilities
        let config = WasmChannelRuntimeConfig::for_testing();
        let runtime = Arc::new(WasmChannelRuntime::new(config).unwrap());

        let prepared = Arc::new(PreparedChannelModule {
            name: "poll-channel".to_string(),
            description: "Polling test channel".to_string(),
            component: None,
            limits: ResourceLimits::default(),
        });

        // Enable polling with a 1 second minimum interval
        let capabilities = ChannelCapabilities::for_channel("poll-channel")
            .with_path("/webhook/poll")
            .with_polling(1000);

        let channel = WasmChannel::new(
            runtime,
            prepared,
            capabilities,
            "default",
            "{}".to_string(),
            Arc::new(PairingStore::new()),
            None,
        );

        // Start the channel
        let _stream = channel.start().await.expect("Channel should start");

        // Verify poll_shutdown_tx is set (polling was started)
        // Note: For testing channels without WASM, on_start returns no poll config,
        // so polling won't actually be started. This verifies the basic lifecycle.
        assert!(channel.health_check().await.is_ok());

        // Shutdown should clean up properly
        channel.shutdown().await.expect("Shutdown should succeed");
        assert!(channel.health_check().await.is_err());
    }

    #[tokio::test]
    async fn test_call_on_poll_no_wasm_succeeds() {
        // Verify call_on_poll returns Ok when there's no WASM module
        let channel = create_test_channel();

        // Start the channel first to set up message_tx
        let _stream = channel.start().await.expect("Channel should start");

        // call_on_poll should succeed (no-op for no WASM)
        let result = channel.call_on_poll().await;
        assert!(result.is_ok());

        channel.shutdown().await.expect("Shutdown should succeed");
    }

    #[test]
    fn poll_execution_keeps_accepted_batch_and_cursor_write_on_emit_overflow() {
        // WI#850: the guest cursor write lives in pending workspace writes, so
        // discarding the batch on overflow left the cursor parked and every
        // tick re-fetched the same backlog. The accepted page and the cursor
        // write must survive the overflow.
        let caps = ChannelCapabilities::for_channel("test");
        let mut host_state = ChannelHostState::new("test", caps);
        for i in 0..MAX_EMITS_PER_EXECUTION {
            host_state
                .emit_message(EmittedMessage::new("user", format!("message {i}")))
                .expect("emit within the per-execution limit");
        }
        host_state
            .emit_message(EmittedMessage::new("user", "overflow"))
            .expect("overflowing emits are silently rejected");
        host_state
            .workspace_write("cursor.txt", "42".to_string())
            .expect("cursor write is queued");

        let execution = WasmChannel::collect_poll_execution("test", host_state, false);

        assert_eq!(
            execution.emitted_messages.len(),
            MAX_EMITS_PER_EXECUTION,
            "accepted messages must still be dispatched after an overflow"
        );
        assert_eq!(execution.emits_dropped, 1);
        assert_eq!(
            execution.pending_writes.len(),
            1,
            "the cursor write must still be committed after an overflow"
        );
        assert_eq!(execution.pending_writes[0].content, "42");
        assert!(!execution.degraded);
    }

    #[tokio::test]
    async fn test_typing_task_starts_on_thinking() {
        let channel = create_test_channel();
        let _stream = channel.start().await.expect("Channel should start");

        let metadata = serde_json::json!({"chat_id": 123});

        // Sending Thinking should succeed (no-op for no WASM)
        let result = channel
            .send_status(
                crate::channels::StatusUpdate::Thinking("Processing...".into()),
                &metadata,
            )
            .await;
        assert!(result.is_ok());

        // A typing task should have been spawned
        assert!(channel.typing_task.read().await.is_some());

        // Shutdown should cancel the typing task
        channel.shutdown().await.expect("Shutdown should succeed");
        assert!(channel.typing_task.read().await.is_none());
    }

    #[tokio::test]
    async fn test_typing_task_cancelled_on_done() {
        let channel = create_test_channel();
        let _stream = channel.start().await.expect("Channel should start");

        let metadata = serde_json::json!({"chat_id": 123});

        // Start typing
        let _ = channel
            .send_status(
                crate::channels::StatusUpdate::Thinking("Processing...".into()),
                &metadata,
            )
            .await;
        assert!(channel.typing_task.read().await.is_some());

        // Send Done status
        let _ = channel
            .send_status(
                crate::channels::StatusUpdate::Status("Done".into()),
                &metadata,
            )
            .await;

        // Typing task should be cancelled
        assert!(channel.typing_task.read().await.is_none());

        channel.shutdown().await.expect("Shutdown should succeed");
    }

    #[tokio::test]
    async fn test_typing_task_persists_on_tool_started() {
        let channel = create_test_channel();
        let _stream = channel.start().await.expect("Channel should start");

        let metadata = serde_json::json!({"chat_id": 123});

        // Start typing
        let _ = channel
            .send_status(
                crate::channels::StatusUpdate::Thinking("Processing...".into()),
                &metadata,
            )
            .await;
        assert!(channel.typing_task.read().await.is_some());

        // Intermediate tool status should not cancel typing
        let _ = channel
            .send_status(
                crate::channels::StatusUpdate::ToolStarted {
                    name: "http_request".into(),
                },
                &metadata,
            )
            .await;

        assert!(channel.typing_task.read().await.is_some());

        channel.shutdown().await.expect("Shutdown should succeed");
    }

    #[tokio::test]
    async fn test_typing_task_cancelled_on_approval_needed() {
        let channel = create_test_channel();
        let _stream = channel.start().await.expect("Channel should start");

        let metadata = serde_json::json!({"chat_id": 123});

        // Start typing
        let _ = channel
            .send_status(
                crate::channels::StatusUpdate::Thinking("Processing...".into()),
                &metadata,
            )
            .await;
        assert!(channel.typing_task.read().await.is_some());

        // Approval-needed should stop typing while waiting for user action
        let _ = channel
            .send_status(
                crate::channels::StatusUpdate::ApprovalNeeded {
                    request_id: "req-1".into(),
                    tool_name: "http_request".into(),
                    description: "Fetch weather".into(),
                    parameters: serde_json::json!({"url": "https://wttr.in"}),
                    allow_always: true,
                },
                &metadata,
            )
            .await;

        assert!(channel.typing_task.read().await.is_none());

        channel.shutdown().await.expect("Shutdown should succeed");
    }

    #[tokio::test]
    async fn test_typing_task_cancelled_on_awaiting_approval_status() {
        let channel = create_test_channel();
        let _stream = channel.start().await.expect("Channel should start");

        let metadata = serde_json::json!({"chat_id": 123});

        // Start typing
        let _ = channel
            .send_status(
                crate::channels::StatusUpdate::Thinking("Processing...".into()),
                &metadata,
            )
            .await;
        assert!(channel.typing_task.read().await.is_some());

        // Legacy terminal status string should also cancel typing
        let _ = channel
            .send_status(
                crate::channels::StatusUpdate::Status("Awaiting approval".into()),
                &metadata,
            )
            .await;

        assert!(channel.typing_task.read().await.is_none());

        channel.shutdown().await.expect("Shutdown should succeed");
    }

    #[tokio::test]
    async fn test_typing_task_replaced_on_new_thinking() {
        let channel = create_test_channel();
        let _stream = channel.start().await.expect("Channel should start");

        let metadata = serde_json::json!({"chat_id": 123});

        // Start typing
        let _ = channel
            .send_status(
                crate::channels::StatusUpdate::Thinking("First...".into()),
                &metadata,
            )
            .await;

        // Get handle of first task
        let first_handle = {
            let guard = channel.typing_task.read().await;
            guard.as_ref().map(|h| h.id())
        };
        assert!(first_handle.is_some());

        // Start typing again (should replace the previous task)
        let _ = channel
            .send_status(
                crate::channels::StatusUpdate::Thinking("Second...".into()),
                &metadata,
            )
            .await;

        // Should still have a typing task, but it's a new one
        let second_handle = {
            let guard = channel.typing_task.read().await;
            guard.as_ref().map(|h| h.id())
        };
        assert!(second_handle.is_some());
        // The task IDs should differ (old one was aborted, new one spawned)
        assert_ne!(first_handle, second_handle);

        channel.shutdown().await.expect("Shutdown should succeed");
    }

    #[tokio::test]
    async fn test_respond_cancels_typing_task() {
        use crate::channels::IncomingMessage;

        let channel = create_test_channel();
        let _stream = channel.start().await.expect("Channel should start");

        let metadata = serde_json::json!({"chat_id": 123});

        // Start typing
        let _ = channel
            .send_status(
                crate::channels::StatusUpdate::Thinking("Processing...".into()),
                &metadata,
            )
            .await;
        assert!(channel.typing_task.read().await.is_some());

        // Respond should cancel the typing task
        let msg = IncomingMessage::new("test", "user1", "hello").with_metadata(metadata);
        let _ = channel
            .respond(&msg, crate::channels::OutgoingResponse::text("response"))
            .await;

        // Typing task should be gone
        assert!(channel.typing_task.read().await.is_none());

        channel.shutdown().await.expect("Shutdown should succeed");
    }

    #[tokio::test]
    async fn test_stream_chunk_is_noop() {
        use crate::channels::IncomingMessage;
        use tokio::sync::oneshot;

        let channel = create_test_channel();
        let _stream = channel.start().await.expect("Channel should start");

        let metadata = serde_json::json!({"chat_id": 123});

        // Create an incoming message and insert a pending response waiter so we
        // can verify StreamChunk does not spuriously complete it.
        let msg = IncomingMessage::new("test", "user1", "hello").with_metadata(metadata.clone());
        let msg_id = msg.id;
        let (tx, rx) = oneshot::channel::<String>();
        channel.pending_responses.write().await.insert(msg_id, tx);

        // Send three distinct StreamChunk values.
        tokio::pin!(rx);
        for chunk in ["chunk-1", "chunk-2", "chunk-3"] {
            let result = channel
                .send_status(
                    crate::channels::StatusUpdate::StreamChunk(chunk.into()),
                    &metadata,
                )
                .await;
            assert!(result.is_ok()); // safety: test-only assertion
        }

        // typing_task must remain None — StreamChunk is a pure no-op.
        assert!(channel.typing_task.read().await.is_none());

        // The pending receiver must NOT complete during a 50ms window.
        let timeout_result =
            tokio::time::timeout(std::time::Duration::from_millis(50), &mut rx).await;
        assert!(
            timeout_result.is_err(),
            "receiver should not complete during StreamChunk no-op"
        );

        // Call respond() with the same message ID — it should complete the receiver.
        let _ = channel
            .respond(&msg, crate::channels::OutgoingResponse::text("final reply"))
            .await;

        // The receiver should complete within one second with the terminal text.
        let received = tokio::time::timeout(std::time::Duration::from_secs(1), &mut rx)
            .await
            .expect("receiver should complete within 1s after respond()");
        assert_eq!(
            received.expect("oneshot should succeed"), // safety: test-only
            "final reply"
        );

        // The pending map should no longer contain the ID.
        assert!(
            channel
                .pending_responses
                .read()
                .await
                .get(&msg_id)
                .is_none(),
            "pending map should be cleaned up after respond()"
        );

        channel.shutdown().await.expect("Shutdown should succeed");
    }

    #[test]
    fn test_status_to_wit_thinking() {
        use super::status_to_wit;

        let metadata = serde_json::json!({"chat_id": 42});
        let wit = status_to_wit(
            &crate::channels::StatusUpdate::Thinking("Processing...".into()),
            &metadata,
        )
        .unwrap(); // safety: test

        assert!(matches!(
            wit.status,
            super::wit_channel::StatusType::Thinking
        ));
        assert_eq!(wit.message, "Processing...");
        assert!(wit.metadata_json.contains("42"));
    }

    #[test]
    fn test_status_to_wit_done() {
        use super::status_to_wit;

        let metadata = serde_json::json!(null);
        let wit = status_to_wit(
            &crate::channels::StatusUpdate::Status("Done".into()),
            &metadata,
        )
        .unwrap(); // safety: test

        assert!(matches!(wit.status, super::wit_channel::StatusType::Done));
    }

    #[test]
    fn test_status_to_wit_done_case_insensitive() {
        use super::status_to_wit;

        let metadata = serde_json::json!(null);

        // lowercase
        let wit = status_to_wit(
            &crate::channels::StatusUpdate::Status("done".into()),
            &metadata,
        )
        .unwrap(); // safety: test
        assert!(matches!(wit.status, super::wit_channel::StatusType::Done));

        // with whitespace
        let wit = status_to_wit(
            &crate::channels::StatusUpdate::Status(" Done ".into()),
            &metadata,
        )
        .unwrap(); // safety: test
        assert!(matches!(wit.status, super::wit_channel::StatusType::Done));
    }

    #[test]
    fn test_status_to_wit_interrupted() {
        use super::status_to_wit;

        let metadata = serde_json::json!(null);
        let wit = status_to_wit(
            &crate::channels::StatusUpdate::Status("Interrupted".into()),
            &metadata,
        )
        .unwrap(); // safety: test

        assert!(matches!(
            wit.status,
            super::wit_channel::StatusType::Interrupted
        ));
    }

    #[test]
    fn test_status_to_wit_interrupted_case_insensitive() {
        use super::status_to_wit;

        let metadata = serde_json::json!(null);

        // lowercase
        let wit = status_to_wit(
            &crate::channels::StatusUpdate::Status("interrupted".into()),
            &metadata,
        )
        .unwrap(); // safety: test
        assert!(matches!(
            wit.status,
            super::wit_channel::StatusType::Interrupted
        ));

        // with whitespace
        let wit = status_to_wit(
            &crate::channels::StatusUpdate::Status(" Interrupted ".into()),
            &metadata,
        )
        .unwrap(); // safety: test
        assert!(matches!(
            wit.status,
            super::wit_channel::StatusType::Interrupted
        ));
    }

    #[test]
    fn test_status_to_wit_generic_status() {
        use super::status_to_wit;

        let metadata = serde_json::json!(null);
        let wit = status_to_wit(
            &crate::channels::StatusUpdate::Status("Awaiting approval".into()),
            &metadata,
        )
        .unwrap(); // safety: test

        assert!(matches!(wit.status, super::wit_channel::StatusType::Status));
        assert_eq!(wit.message, "Awaiting approval");
    }

    #[test]
    fn test_status_to_wit_external_waiting_is_typed() {
        let wit = status_to_wit(
            &crate::channels::StatusUpdate::ExternalWaiting {
                gate_name: "deployment".to_string(),
            },
            &serde_json::json!({"nick": "alice"}),
        )
        .expect("external waiting should be delivered to WASM channels");

        assert!(matches!(
            wit.status,
            super::wit_channel::StatusType::ExternalWaiting
        ));
        assert_eq!(
            wit.message,
            "Waiting for external confirmation (gate: deployment)..."
        );
    }

    #[test]
    fn test_status_to_wit_auth_required() {
        use super::status_to_wit;

        let metadata = serde_json::json!({"chat_id": 42});
        let wit = status_to_wit(
            &crate::channels::StatusUpdate::AuthRequired {
                extension_name: "weather".to_string(),
                instructions: Some("Paste your token".to_string()),
                auth_url: Some("https://example.com/auth".to_string()),
                setup_url: None,
            },
            &metadata,
        )
        .unwrap(); // safety: test

        assert!(matches!(
            wit.status,
            super::wit_channel::StatusType::AuthRequired
        ));
        assert!(wit.message.contains("Authentication required for weather"));
        assert!(wit.message.contains("Paste your token"));
    }

    #[test]
    fn test_status_to_wit_tool_started() {
        use super::status_to_wit;

        let metadata = serde_json::json!({"chat_id": 7});
        let wit = status_to_wit(
            &crate::channels::StatusUpdate::ToolStarted {
                name: "http_request".to_string(),
            },
            &metadata,
        )
        .unwrap(); // safety: test

        assert!(matches!(
            wit.status,
            super::wit_channel::StatusType::ToolStarted
        ));
        assert_eq!(wit.message, "Tool started: http_request");
    }

    #[test]
    fn test_status_to_wit_tool_completed_success() {
        use super::status_to_wit;

        let metadata = serde_json::json!(null);
        let wit = status_to_wit(
            &crate::channels::StatusUpdate::ToolCompleted {
                name: "http_request".to_string(),
                success: true,
                error: None,
                parameters: None,
            },
            &metadata,
        )
        .unwrap(); // safety: test

        assert!(matches!(
            wit.status,
            super::wit_channel::StatusType::ToolCompleted
        ));
        assert_eq!(wit.message, "Tool completed: http_request (ok)");
    }

    #[test]
    fn test_status_to_wit_tool_completed_failure() {
        use super::status_to_wit;

        let metadata = serde_json::json!(null);
        let wit = status_to_wit(
            &crate::channels::StatusUpdate::ToolCompleted {
                name: "http_request".to_string(),
                success: false,
                error: Some("connection refused".to_string()),
                parameters: None,
            },
            &metadata,
        )
        .unwrap(); // safety: test

        assert!(matches!(
            wit.status,
            super::wit_channel::StatusType::ToolCompleted
        ));
        assert_eq!(wit.message, "Tool completed: http_request (failed)");
    }

    #[test]
    fn test_status_to_wit_tool_result() {
        use super::status_to_wit;

        let metadata = serde_json::json!(null);
        let wit = status_to_wit(
            &crate::channels::StatusUpdate::ToolResult {
                name: "http_request".to_string(),
                preview: "{".to_string() + "\"temperature\": 22}",
            },
            &metadata,
        )
        .unwrap(); // safety: test

        assert!(matches!(
            wit.status,
            super::wit_channel::StatusType::ToolResult
        ));
        assert!(wit.message.starts_with("Tool result: http_request\n"));
    }

    #[test]
    fn test_status_to_wit_tool_result_truncates_preview() {
        use super::status_to_wit;

        let metadata = serde_json::json!(null);
        let long_preview = "x".repeat(400);
        let wit = status_to_wit(
            &crate::channels::StatusUpdate::ToolResult {
                name: "big_tool".to_string(),
                preview: long_preview,
            },
            &metadata,
        )
        .unwrap(); // safety: test

        assert!(matches!(
            wit.status,
            super::wit_channel::StatusType::ToolResult
        ));
        assert!(wit.message.ends_with("..."));
    }

    #[test]
    fn test_status_to_wit_job_started() {
        use super::status_to_wit;

        let metadata = serde_json::json!({"chat_id": 1});
        let wit = status_to_wit(
            &crate::channels::StatusUpdate::JobStarted {
                job_id: "job-1".to_string(),
                title: "Daily sync".to_string(),
                browse_url: "https://example.com/jobs/job-1".to_string(),
            },
            &metadata,
        )
        .unwrap(); // safety: test

        assert!(matches!(
            wit.status,
            super::wit_channel::StatusType::JobStarted
        ));
        assert!(wit.message.contains("Daily sync"));
        assert!(wit.message.contains("https://example.com/jobs/job-1"));
    }

    #[test]
    fn test_status_to_wit_auth_completed_success() {
        use super::status_to_wit;

        let metadata = serde_json::json!(null);
        let wit = status_to_wit(
            &crate::channels::StatusUpdate::AuthCompleted {
                extension_name: "weather".to_string(),
                success: true,
                message: "Token saved".to_string(),
            },
            &metadata,
        )
        .unwrap(); // safety: test

        assert!(matches!(
            wit.status,
            super::wit_channel::StatusType::AuthCompleted
        ));
        assert!(wit.message.contains("Authentication completed"));
        assert!(wit.message.contains("Token saved"));
    }

    #[test]
    fn test_status_to_wit_auth_completed_failure() {
        use super::status_to_wit;

        let metadata = serde_json::json!(null);
        let wit = status_to_wit(
            &crate::channels::StatusUpdate::AuthCompleted {
                extension_name: "weather".to_string(),
                success: false,
                message: "Invalid token".to_string(),
            },
            &metadata,
        )
        .unwrap(); // safety: test

        assert!(matches!(
            wit.status,
            super::wit_channel::StatusType::AuthCompleted
        ));
        assert!(wit.message.contains("Authentication failed"));
        assert!(wit.message.contains("Invalid token"));
    }

    #[test]
    fn test_status_to_wit_approval_needed() {
        use super::status_to_wit;

        let metadata = serde_json::json!({"chat_id": 42});
        let wit = status_to_wit(
            &crate::channels::StatusUpdate::ApprovalNeeded {
                request_id: "req-123".to_string(),
                tool_name: "http_request".to_string(),
                description: "Fetch weather data".to_string(),
                parameters: serde_json::json!({"url": "https://api.weather.test"}),
                allow_always: true,
            },
            &metadata,
        )
        .unwrap(); // safety: test

        assert!(matches!(
            wit.status,
            super::wit_channel::StatusType::ApprovalNeeded
        ));
        assert!(wit.message.contains("http_request"));
        assert!(wit.message.contains("/approve"));
    }

    #[test]
    fn test_approval_prompt_roundtrip_submission_aliases() {
        use super::status_to_wit;
        use crate::agent::submission::{Submission, SubmissionParser};

        let metadata = serde_json::json!({"chat_id": 42});
        let wit = status_to_wit(
            &crate::channels::StatusUpdate::ApprovalNeeded {
                request_id: "req-321".to_string(),
                tool_name: "http_request".to_string(),
                description: "Fetch weather data".to_string(),
                parameters: serde_json::json!({"url": "https://api.weather.test"}),
                allow_always: true,
            },
            &metadata,
        )
        .unwrap(); // safety: test

        assert!(matches!(
            wit.status,
            super::wit_channel::StatusType::ApprovalNeeded
        ));
        assert!(wit.message.contains("/approve"));
        assert!(wit.message.contains("/deny"));
        assert!(wit.message.contains("/always"));

        let approve = SubmissionParser::parse("/approve");
        assert!(matches!(
            approve,
            Submission::ApprovalResponse {
                approved: true,
                always: false
            }
        ));

        let deny = SubmissionParser::parse("/deny");
        assert!(matches!(
            deny,
            Submission::ApprovalResponse {
                approved: false,
                always: false
            }
        ));

        let always = SubmissionParser::parse("/always");
        assert!(matches!(
            always,
            Submission::ApprovalResponse {
                approved: true,
                always: true
            }
        ));
    }

    #[test]
    fn test_clone_wit_status_update() {
        use super::{clone_wit_status_update, wit_channel};

        let original = wit_channel::StatusUpdate {
            status: wit_channel::StatusType::Thinking,
            message: "hello".to_string(),
            metadata_json: "{\"a\":1}".to_string(),
        };

        let cloned = clone_wit_status_update(&original);
        assert!(matches!(cloned.status, wit_channel::StatusType::Thinking));
        assert_eq!(cloned.message, "hello");
        assert_eq!(cloned.metadata_json, "{\"a\":1}");
    }

    #[test]
    fn test_clone_wit_status_update_approval_needed() {
        use super::{clone_wit_status_update, wit_channel};

        let original = wit_channel::StatusUpdate {
            status: wit_channel::StatusType::ApprovalNeeded,
            message: "approval needed".to_string(),
            metadata_json: "{\"chat_id\":42}".to_string(),
        };

        let cloned = clone_wit_status_update(&original);
        assert!(matches!(
            cloned.status,
            wit_channel::StatusType::ApprovalNeeded
        ));
        assert_eq!(cloned.message, "approval needed");
        assert_eq!(cloned.metadata_json, "{\"chat_id\":42}");
    }

    #[test]
    fn test_clone_wit_status_update_auth_completed() {
        use super::{clone_wit_status_update, wit_channel};

        let original = wit_channel::StatusUpdate {
            status: wit_channel::StatusType::AuthCompleted,
            message: "auth complete".to_string(),
            metadata_json: "{}".to_string(),
        };

        let cloned = clone_wit_status_update(&original);
        assert!(matches!(
            cloned.status,
            wit_channel::StatusType::AuthCompleted
        ));
        assert_eq!(cloned.message, "auth complete");
    }

    #[test]
    fn test_clone_wit_status_update_all_variants() {
        use super::{clone_wit_status_update, wit_channel};

        let variants = vec![
            wit_channel::StatusType::Thinking,
            wit_channel::StatusType::Done,
            wit_channel::StatusType::Interrupted,
            wit_channel::StatusType::ToolStarted,
            wit_channel::StatusType::ToolCompleted,
            wit_channel::StatusType::ToolResult,
            wit_channel::StatusType::ApprovalNeeded,
            wit_channel::StatusType::Status,
            wit_channel::StatusType::JobStarted,
            wit_channel::StatusType::AuthRequired,
            wit_channel::StatusType::AuthCompleted,
        ];

        for status in variants {
            let original = wit_channel::StatusUpdate {
                status,
                message: "sample".to_string(),
                metadata_json: "{}".to_string(),
            };
            let cloned = clone_wit_status_update(&original);

            assert_eq!(
                std::mem::discriminant(&cloned.status),
                std::mem::discriminant(&original.status)
            );
            assert_eq!(cloned.message, "sample");
            assert_eq!(cloned.metadata_json, "{}");
        }
    }

    #[test]
    fn test_is_tool_activity_status() {
        use super::is_tool_activity_status;
        use crate::channels::StatusUpdate;

        assert!(is_tool_activity_status(&StatusUpdate::ToolStarted {
            name: "shell".to_string(),
        }));
        assert!(is_tool_activity_status(&StatusUpdate::ToolCompleted {
            name: "shell".to_string(),
            success: true,
            error: None,
            parameters: None,
        }));
        assert!(is_tool_activity_status(&StatusUpdate::ToolResult {
            name: "shell".to_string(),
            preview: "ok".to_string(),
        }));
        // Stands in for the image tool's ToolResult, so it is gated the same way.
        assert!(is_tool_activity_status(&StatusUpdate::ImageGenerated {
            data_url: "data:image/png;base64,iVBORw0KGgo=".to_string(),
            path: None,
        }));

        assert!(!is_tool_activity_status(&StatusUpdate::Thinking(
            "working".to_string()
        )));
        assert!(!is_tool_activity_status(&StatusUpdate::Status(
            "done".to_string()
        )));
        assert!(!is_tool_activity_status(&StatusUpdate::StreamChunk(
            "chunk".to_string()
        )));
    }

    #[test]
    fn live_reasoning_never_reaches_wasm_on_status() {
        use crate::channels::StatusUpdate;

        let live = StatusUpdate::ReasoningStream("provider reasoning".to_string());
        assert!(status_to_wit(&live, &serde_json::json!({})).is_none());

        let summary =
            StatusUpdate::reasoning_for_tools(&["shell".to_string()]).expect("tool summary");
        assert!(status_to_wit(&summary, &serde_json::json!({})).is_some());
    }

    #[test]
    fn test_tool_activity_defaults_off_and_builder_enables() {
        let channel = create_test_channel();
        assert!(!channel.tool_activity);

        let channel = channel.with_tool_activity(true);
        assert!(channel.tool_activity);
    }

    #[test]
    fn test_pairing_host_functions_preserve_legacy_matching() {
        // WI #184 (!1294 review): the wasm `pairing-is-allowed` host function
        // is the path weechat and other wasm channels use for DM gating. A
        // secrets-store pairing backend replacing the file store behind this
        // trait must preserve its observable semantics: exact trimmed id
        // match, plus case-insensitive username/`@username` matching. This
        // regression exercises the host fn directly against a legacy-shaped
        // allowFrom file.
        use super::ChannelStoreData;

        let dir = tempfile::TempDir::new().unwrap();
        let allow_path = dir.path().join("weechat-allowFrom.json");
        // Legacy-shaped allowFrom file: a username entry with an `@` prefix
        // and an exact principal entry, exactly as tenants' files look today.
        std::fs::write(
            &allow_path,
            r#"{"version":1,"allowFrom":["@Alice","nick:libera:carol"]}"#,
        )
        .unwrap();

        let mut store = ChannelStoreData::new(
            1024 * 1024,
            "weechat",
            ChannelCapabilities::default(),
            HashMap::new(),
            Vec::new(),
            Arc::new(PairingStore::with_base_dir(dir.path().to_path_buf())),
        );

        use super::lunarwing::agent::channel_host::Host as _;

        // Legacy username entry authorizes the platform-id sender whose
        // username is `alice`, case-insensitively; never by id alone.
        assert!(
            store
                .pairing_is_allowed("weechat".into(), "platform-id".into(), Some("alice".into()))
                .unwrap()
        );
        assert!(
            store
                .pairing_is_allowed("weechat".into(), "platform-id".into(), Some("Alice".into()))
                .unwrap()
        );
        assert!(
            !store
                .pairing_is_allowed("weechat".into(), "platform-id".into(), None)
                .unwrap()
        );
        // Exact trimmed-id match for a migrated principal entry.
        assert!(
            store
                .pairing_is_allowed("weechat".into(), "nick:libera:carol".into(), None)
                .unwrap()
        );
        // Separator and case variants remain distinct principals.
        assert!(
            !store
                .pairing_is_allowed("weechat".into(), "nick:libera:carol-bob".into(), None)
                .unwrap()
        );
        assert!(
            !store
                .pairing_is_allowed("weechat".into(), "NICK:LIBERA:CAROL".into(), None)
                .unwrap()
        );
    }

    #[test]
    fn test_redact_credentials_replaces_values() {
        use super::ChannelStoreData;

        let mut creds = std::collections::HashMap::new();
        creds.insert(
            "COLON_FORMAT_TOKEN".to_string(),
            TEST_COLON_FORMAT_TOKEN.to_string(),
        );
        creds.insert("OTHER_SECRET".to_string(), "s3cret".to_string());

        let store = ChannelStoreData::new(
            1024 * 1024,
            "test",
            ChannelCapabilities::default(),
            creds,
            Vec::new(),
            Arc::new(PairingStore::new()),
        );

        let error = format!(
            "HTTP request failed: error sending request for url \
            (https://api.example.test/bot/{TEST_COLON_FORMAT_TOKEN}/updates)"
        );

        let redacted = store.redact_credentials(&error);

        assert!(
            !redacted.contains(TEST_COLON_FORMAT_TOKEN),
            "credential value should be redacted"
        );
        assert!(
            redacted.contains("[REDACTED:COLON_FORMAT_TOKEN]"),
            "redacted text should contain placeholder name"
        );
        assert!(
            !redacted.contains("s3cret"),
            "other credentials should also be redacted"
        );
    }

    #[test]
    fn test_redact_credentials_no_op_without_credentials() {
        use super::ChannelStoreData;

        let store = ChannelStoreData::new(
            1024 * 1024,
            "test",
            ChannelCapabilities::default(),
            std::collections::HashMap::new(),
            Vec::new(),
            Arc::new(PairingStore::new()),
        );

        let input = "some error message";
        assert_eq!(store.redact_credentials(input), input);
    }

    #[test]
    fn test_redact_credentials_url_encoded() {
        use super::{ChannelStoreData, ResolvedHostCredential};

        // Credential with characters that get URL-encoded
        let mut creds = std::collections::HashMap::new();
        creds.insert(
            "API_KEY".to_string(),
            "key with spaces&special=chars".to_string(),
        );

        let host_creds = vec![ResolvedHostCredential {
            host_patterns: vec!["api.example.com".to_string()],
            headers: std::collections::HashMap::new(),
            query_params: std::collections::HashMap::new(),
            secret_value: "host secret+value".to_string(),
        }];

        let store = ChannelStoreData::new(
            1024 * 1024,
            "test",
            ChannelCapabilities::default(),
            creds,
            host_creds,
            Arc::new(PairingStore::new()),
        );

        // Error containing URL-encoded form of the credential
        let error = "request failed: https://api.example.com?key=key%20with%20spaces%26special%3Dchars&host=host%20secret%2Bvalue";

        let redacted = store.redact_credentials(error);

        assert!(
            !redacted.contains("key%20with%20spaces"),
            "URL-encoded credential should be redacted, got: {}",
            redacted
        );
        assert!(
            !redacted.contains("host%20secret%2Bvalue"),
            "URL-encoded host credential should be redacted, got: {}",
            redacted
        );
    }

    #[test]
    fn test_redact_credentials_skips_empty_values() {
        use super::ChannelStoreData;

        let mut creds = std::collections::HashMap::new();
        creds.insert("EMPTY_TOKEN".to_string(), String::new());

        let store = ChannelStoreData::new(
            1024 * 1024,
            "test",
            ChannelCapabilities::default(),
            creds,
            Vec::new(),
            Arc::new(PairingStore::new()),
        );

        let input = "should not match anything";
        assert_eq!(store.redact_credentials(input), input);
    }

    #[test]
    fn test_should_skip_response_leak_scan_loopback_only() {
        use super::should_skip_response_leak_scan;

        assert!(!should_skip_response_leak_scan(
            "https://api.example.test/bot123/updates?offset=1"
        ));

        // Loopback endpoints are exempted (trusted local services like xmpp-bridge)
        assert!(should_skip_response_leak_scan(
            "http://127.0.0.1:8787/v1/messages?cursor=1"
        ));
        assert!(should_skip_response_leak_scan(
            "http://localhost:8787/v1/messages?cursor=1"
        ));

        // External endpoints are NOT exempted
        assert!(!should_skip_response_leak_scan(
            "https://api.example.com/getUpdates"
        ));
        assert!(!should_skip_response_leak_scan(
            "http://192.168.1.1:8080/data"
        ));
        assert!(!should_skip_response_leak_scan("not a url"));
    }

    /// Verify that WASM HTTP host functions work using a dedicated
    /// current-thread runtime inside spawn_blocking.
    #[tokio::test]
    async fn test_dedicated_runtime_inside_spawn_blocking() {
        let result = tokio::task::spawn_blocking(|| {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("failed to build runtime");
            rt.block_on(async { 42 })
        })
        .await
        .expect("spawn_blocking panicked");
        assert_eq!(result, 42);
    }

    /// Verify a real HTTP request works using the dedicated-runtime pattern.
    /// This catches DNS, TLS, and I/O driver issues that trivial tests miss.
    #[tokio::test]
    #[ignore] // requires network
    async fn test_dedicated_runtime_real_http() {
        let result = tokio::task::spawn_blocking(|| {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("failed to build runtime");
            rt.block_on(async {
                let client = reqwest::Client::builder()
                    .connect_timeout(std::time::Duration::from_secs(10))
                    .build()
                    .expect("failed to build client");
                let resp = client
                    .get("https://httpbin.org/status/404")
                    .timeout(std::time::Duration::from_secs(10))
                    .send()
                    .await;
                match resp {
                    Ok(r) => r.status().as_u16(),
                    Err(e) if e.is_timeout() => panic!("request timed out: {e}"),
                    Err(e) => panic!("unexpected error: {e}"),
                }
            })
        })
        .await
        .expect("spawn_blocking panicked");
        assert_eq!(result, 404);
    }

    #[tokio::test]
    async fn test_dispatch_emitted_messages_preserves_attachments() {
        use crate::channels::wasm::host::{Attachment, EmittedMessage};

        let (tx, mut rx) = tokio::sync::mpsc::channel(10);
        let message_tx = Arc::new(tokio::sync::RwLock::new(Some(tx)));

        let rate_limiter = Arc::new(tokio::sync::RwLock::new(
            crate::channels::wasm::host::ChannelEmitRateLimiter::new(
                crate::channels::wasm::capabilities::EmitRateLimitConfig::default(),
            ),
        ));

        let attachments = vec![
            Attachment {
                id: "photo123".to_string(),
                mime_type: "image/jpeg".to_string(),
                filename: Some("cat.jpg".to_string()),
                size_bytes: Some(50_000),
                source_url: Some("https://files.example.test/photo123".to_string()),
                storage_key: None,
                extracted_text: None,
                data: Vec::new(),
                duration_secs: None,
            },
            Attachment {
                id: "doc456".to_string(),
                mime_type: "application/pdf".to_string(),
                filename: Some("report.pdf".to_string()),
                size_bytes: Some(120_000),
                source_url: None,
                storage_key: Some("store/doc456".to_string()),
                extracted_text: Some("Report contents...".to_string()),
                data: Vec::new(),
                duration_secs: None,
            },
        ];

        let messages =
            vec![EmittedMessage::new("user1", "Check these files").with_attachments(attachments)];

        let last_broadcast_metadata = Arc::new(tokio::sync::RwLock::new(None));
        let result = WasmChannel::dispatch_emitted_messages(
            EmitDispatchContext {
                channel_name: "test-channel",
                owner_scope_id: "default",
                owner_actor_id: None,
                message_tx: &message_tx,
                rate_limiter: &rate_limiter,
                last_broadcast_metadata: &last_broadcast_metadata,
                settings_store: None,
            },
            messages,
        )
        .await;

        assert!(result.is_ok()); // safety: test-only assertion

        let msg = rx.try_recv().expect("Should receive message"); // safety: test-only assertion
        assert_eq!(msg.content, "Check these files"); // safety: test-only assertion
        assert_eq!(msg.attachments.len(), 2); // safety: test-only assertion

        // Verify first attachment
        assert_eq!(msg.attachments[0].id, "photo123"); // safety: test-only assertion
        assert_eq!(msg.attachments[0].mime_type, "image/jpeg"); // safety: test-only assertion
        assert_eq!(msg.attachments[0].filename, Some("cat.jpg".to_string())); // safety: test-only assertion
        assert_eq!(msg.attachments[0].size_bytes, Some(50_000)); // safety: test-only assertion
        assert_eq!(
            msg.attachments[0].source_url,
            Some("https://files.example.test/photo123".to_string())
        ); // safety: test-only assertion

        // Verify second attachment
        assert_eq!(msg.attachments[1].id, "doc456"); // safety: test-only assertion
        assert_eq!(msg.attachments[1].mime_type, "application/pdf"); // safety: test-only assertion
        assert_eq!(
            msg.attachments[1].extracted_text,
            Some("Report contents...".to_string())
        ); // safety: test-only assertion
        assert_eq!(
            msg.attachments[1].storage_key,
            Some("store/doc456".to_string())
        ); // safety: test-only assertion
    }

    #[tokio::test]
    async fn test_dispatch_emitted_messages_owner_binding_sets_owner_scope() {
        use crate::channels::wasm::host::EmittedMessage;

        let (tx, mut rx) = tokio::sync::mpsc::channel(10);
        let message_tx = Arc::new(tokio::sync::RwLock::new(Some(tx)));
        let rate_limiter = Arc::new(tokio::sync::RwLock::new(
            crate::channels::wasm::host::ChannelEmitRateLimiter::new(
                crate::channels::wasm::capabilities::EmitRateLimitConfig::default(),
            ),
        ));
        let last_broadcast_metadata = Arc::new(tokio::sync::RwLock::new(None));

        let messages = vec![
            EmittedMessage::new("xmpp-owner", "Hello from owner")
                .with_metadata(r#"{"chat_id":12345}"#),
        ];

        let result = WasmChannel::dispatch_emitted_messages(
            EmitDispatchContext {
                channel_name: "xmpp",
                owner_scope_id: "owner-scope",
                owner_actor_id: Some("xmpp-owner"),
                message_tx: &message_tx,
                rate_limiter: &rate_limiter,
                last_broadcast_metadata: &last_broadcast_metadata,
                settings_store: None,
            },
            messages,
        )
        .await;

        assert!(result.is_ok()); // safety: test-only assertion

        let msg = rx.try_recv().expect("Should receive message"); // safety: test-only assertion
        assert_eq!(msg.user_id, "owner-scope"); // safety: test-only assertion
        assert_eq!(msg.owner_id, "owner-scope"); // safety: test-only assertion
        assert_eq!(msg.sender_id, "xmpp-owner"); // safety: test-only assertion
        assert_eq!(msg.conversation_scope(), Some("12345")); // safety: test-only assertion
        let stored_metadata = last_broadcast_metadata.read().await.clone();
        assert_eq!(stored_metadata.as_deref(), Some(r#"{"chat_id":12345}"#)); // safety: test-only assertion
    }

    #[tokio::test]
    async fn test_dispatch_emitted_messages_guest_sender_stays_isolated() {
        use crate::channels::wasm::host::EmittedMessage;

        let (tx, mut rx) = tokio::sync::mpsc::channel(10);
        let message_tx = Arc::new(tokio::sync::RwLock::new(Some(tx)));
        let rate_limiter = Arc::new(tokio::sync::RwLock::new(
            crate::channels::wasm::host::ChannelEmitRateLimiter::new(
                crate::channels::wasm::capabilities::EmitRateLimitConfig::default(),
            ),
        ));
        let last_broadcast_metadata = Arc::new(tokio::sync::RwLock::new(None));

        let messages = vec![
            EmittedMessage::new("guest-42", "Hello from guest").with_metadata(r#"{"chat_id":999}"#),
        ];

        let result = WasmChannel::dispatch_emitted_messages(
            EmitDispatchContext {
                channel_name: "xmpp",
                owner_scope_id: "owner-scope",
                owner_actor_id: Some("xmpp-owner"),
                message_tx: &message_tx,
                rate_limiter: &rate_limiter,
                last_broadcast_metadata: &last_broadcast_metadata,
                settings_store: None,
            },
            messages,
        )
        .await;

        assert!(result.is_ok()); // safety: test-only assertion

        let msg = rx.try_recv().expect("Should receive message"); // safety: test-only assertion
        assert_eq!(msg.user_id, "guest-42"); // safety: test-only assertion
        assert_eq!(msg.owner_id, "owner-scope"); // safety: test-only assertion
        assert_eq!(msg.sender_id, "guest-42"); // safety: test-only assertion
        assert_eq!(msg.conversation_scope(), Some("999")); // safety: test-only assertion
        assert!(last_broadcast_metadata.read().await.is_none()); // safety: test-only assertion
    }

    #[tokio::test]
    async fn test_dispatch_no_owner_actor_id_maps_all_senders_to_owner_scope() {
        use crate::channels::wasm::host::EmittedMessage;

        let (tx, mut rx) = tokio::sync::mpsc::channel(10);
        let message_tx = Arc::new(tokio::sync::RwLock::new(Some(tx)));
        let rate_limiter = Arc::new(tokio::sync::RwLock::new(
            crate::channels::wasm::host::ChannelEmitRateLimiter::new(
                crate::channels::wasm::capabilities::EmitRateLimitConfig::default(),
            ),
        ));
        let last_broadcast_metadata = Arc::new(tokio::sync::RwLock::new(None));

        let messages = vec![
            EmittedMessage::new("id:someone!user@host", "Hello from IRC")
                .with_metadata(r#"{"buffer":"irc.libera.#test"}"#),
        ];

        let result = WasmChannel::dispatch_emitted_messages(
            EmitDispatchContext {
                channel_name: "weechat",
                owner_scope_id: "default",
                owner_actor_id: None,
                message_tx: &message_tx,
                rate_limiter: &rate_limiter,
                last_broadcast_metadata: &last_broadcast_metadata,
                settings_store: None,
            },
            messages,
        )
        .await;

        assert!(result.is_ok()); // safety: test-only assertion

        let msg = rx.try_recv().expect("Should receive message"); // safety: test-only assertion
        assert_eq!(msg.user_id, "default"); // safety: test-only assertion
        assert_eq!(msg.owner_id, "default"); // safety: test-only assertion
        assert_eq!(msg.sender_id, "id:someone!user@host"); // safety: test-only assertion
        // Broadcast metadata should NOT be updated (is_owner_sender = false)
        assert!(last_broadcast_metadata.read().await.is_none()); // safety: test-only assertion
    }

    #[tokio::test]
    async fn test_broadcast_owner_scope_uses_stored_owner_metadata() {
        let channel = create_test_channel_with_owner_scope("owner-scope")
            .with_owner_actor_id(Some("xmpp-owner".to_string()));

        *channel.last_broadcast_metadata.write().await = Some(r#"{"chat_id":12345}"#.to_string());

        let result = channel
            .broadcast(
                "owner-scope",
                crate::channels::OutgoingResponse::text("hello owner"),
            )
            .await;

        assert!(result.is_ok()); // safety: test-only assertion
    }

    #[test]
    fn owner_routing_uses_full_weechat_buffer_and_darkirc_nick() {
        assert_eq!(
            resolve_owner_broadcast_target(
                "weechat",
                r#"{"buffer":"irc.libera.alice","target":"alice"}"#,
            )
            .expect("full WeeChat buffer should be a valid owner target"),
            "irc.libera.alice"
        );
        assert_eq!(
            resolve_owner_broadcast_target("darkirc", r#"{"nick":"Alice"}"#)
                .expect("DarkIRC nick should be a valid owner target"),
            "Alice"
        );
    }

    #[test]
    fn owner_routing_rejects_ambiguous_irc_targets() {
        let weechat =
            resolve_owner_broadcast_target("weechat", r#"{"buffer":"alice","target":"alice"}"#)
                .expect_err("bare WeeChat nick must not be persisted as an owner target");
        assert!(weechat.to_string().contains("irc.<network>.<target>"));

        let darkirc = resolve_owner_broadcast_target("darkirc", r##"{"nick":"#shared"}"##)
            .expect_err("DarkIRC owner target must remain DM-only");
        assert!(darkirc.to_string().contains("DM nick"));
    }

    #[tokio::test]
    async fn invalid_owner_routing_metadata_is_not_cached() {
        let mut channel = create_test_channel();
        channel.name = "weechat".to_string();
        channel
            .update_broadcast_metadata(r#"{"buffer":"alice","target":"alice"}"#)
            .await;
        assert!(channel.last_broadcast_metadata.read().await.is_none());
    }

    #[cfg(feature = "libsql")]
    #[tokio::test]
    async fn owner_target_persists_and_restores_after_restart() {
        use crate::db::{Database, SettingsStore};

        let dir = tempfile::tempdir().expect("owner route tempdir should be created");
        let backend = Arc::new(
            crate::db::libsql::LibSqlBackend::new_local(&dir.path().join("owner-route.db"))
                .await
                .expect("owner route database should initialize"),
        );
        backend
            .run_migrations()
            .await
            .expect("owner route migrations should run");
        let settings_store: Arc<dyn SettingsStore> = backend;

        let mut first = create_test_channel_with_owner_scope("owner-scope");
        first.name = "weechat".to_string();
        first.settings_store = Some(Arc::clone(&settings_store));
        first
            .update_broadcast_metadata(
                r#"{"buffer":"irc.libera.alice","network":"libera","target":"alice"}"#,
            )
            .await;

        let mut restarted = create_test_channel_with_owner_scope("owner-scope");
        restarted.name = "weechat".to_string();
        restarted.settings_store = Some(settings_store);
        restarted.load_broadcast_metadata().await;

        let restored = restarted
            .last_broadcast_metadata
            .read()
            .await
            .clone()
            .expect("owner route should restore after restart");
        assert_eq!(
            resolve_owner_broadcast_target("weechat", &restored)
                .expect("restored WeeChat route should remain valid"),
            "irc.libera.alice"
        );
    }

    #[test]
    fn test_default_target_is_not_treated_as_owner_scope() {
        assert!(!uses_owner_broadcast_target("default", "owner-scope")); // safety: test-only assertion
        assert!(uses_owner_broadcast_target("default", "default")); // safety: test-only assertion
    }

    #[tokio::test]
    async fn test_broadcast_owner_scope_requires_stored_metadata() {
        let channel = create_test_channel_with_owner_scope("owner-scope")
            .with_owner_actor_id(Some("xmpp-owner".to_string()));

        let result = channel
            .broadcast(
                "owner-scope",
                crate::channels::OutgoingResponse::text("hello owner"),
            )
            .await;

        assert!(result.is_err()); // safety: test-only assertion
        let err = result.unwrap_err().to_string();
        let mentions_missing_owner_route =
            err.contains("Send a message from the owner on this channel first");
        assert!(mentions_missing_owner_route); // safety: test-only assertion
    }

    #[tokio::test]
    async fn test_dispatch_emitted_messages_no_attachments_backward_compat() {
        use crate::channels::wasm::host::EmittedMessage;

        let (tx, mut rx) = tokio::sync::mpsc::channel(10);
        let message_tx = Arc::new(tokio::sync::RwLock::new(Some(tx)));

        let rate_limiter = Arc::new(tokio::sync::RwLock::new(
            crate::channels::wasm::host::ChannelEmitRateLimiter::new(
                crate::channels::wasm::capabilities::EmitRateLimitConfig::default(),
            ),
        ));

        let messages = vec![EmittedMessage::new("user1", "Just text, no attachments")];

        let last_broadcast_metadata = Arc::new(tokio::sync::RwLock::new(None));
        let result = WasmChannel::dispatch_emitted_messages(
            EmitDispatchContext {
                channel_name: "test-channel",
                owner_scope_id: "default",
                owner_actor_id: None,
                message_tx: &message_tx,
                rate_limiter: &rate_limiter,
                last_broadcast_metadata: &last_broadcast_metadata,
                settings_store: None,
            },
            messages,
        )
        .await;

        assert!(result.is_ok()); // safety: test-only assertion

        let msg = rx.try_recv().expect("Should receive message"); // safety: test-only assertion
        assert_eq!(msg.content, "Just text, no attachments"); // safety: test-only assertion
        assert!(msg.attachments.is_empty()); // safety: test-only assertion
    }

    #[tokio::test]
    async fn http_401_signal_is_limited_to_weechat_wait_requests() {
        use crate::channels::wasm::wrapper::lunarwing::agent::channel_host::Host as _;

        let app = Router::new()
            .route("/api/wait", get(|| async { StatusCode::UNAUTHORIZED }))
            .route("/api/health", get(|| async { StatusCode::UNAUTHORIZED }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("Failed to bind auth response test server");
        let address = listener.local_addr().expect("Missing test server address");
        let server = tokio::spawn(async move {
            axum::serve(listener, app)
                .await
                .expect("Auth response test server failed");
        });
        let base_url = format!("http://{address}");
        let capabilities = ChannelCapabilitiesFile::from_bytes(
            &std::fs::read(weechat_source_dir().join("weechat.capabilities.json"))
                .expect("Failed to read WeeChat capabilities"),
        )
        .expect("Failed to parse WeeChat capabilities")
        .to_capabilities();
        let bridge_origins = Arc::new(std::sync::RwLock::new(vec![base_url.clone()]));
        let (wait_status, wait_auth_failed, other_auth_failed, health_auth_failed) =
            tokio::task::spawn_blocking(move || {
                let make_store = |channel_name: &str| {
                    ChannelStoreData::new(
                        1024 * 1024,
                        channel_name,
                        capabilities.clone(),
                        HashMap::new(),
                        Vec::new(),
                        Arc::new(PairingStore::new()),
                    )
                    .with_bridge_origins(Arc::clone(&bridge_origins))
                };

                let mut wait_store = make_store("weechat");
                let wait_response = wait_store
                    .http_request(
                        "GET".to_string(),
                        format!("{base_url}/api/wait"),
                        "{}".to_string(),
                        None,
                        Some(1_000),
                    )
                    .expect("Mock wait request should return HTTP 401");

                let mut other_channel_store = make_store("xmpp");
                other_channel_store
                    .http_request(
                        "GET".to_string(),
                        format!("{base_url}/api/wait"),
                        "{}".to_string(),
                        None,
                        Some(1_000),
                    )
                    .expect("Other channel request should return HTTP 401");

                let mut health_store = make_store("weechat");
                health_store
                    .http_request(
                        "GET".to_string(),
                        format!("{base_url}/api/health"),
                        "{}".to_string(),
                        None,
                        Some(1_000),
                    )
                    .expect("Mock health request should return HTTP 401");

                (
                    wait_response.status,
                    wait_store.wait_auth_rejected,
                    other_channel_store.wait_auth_rejected,
                    health_store.wait_auth_rejected,
                )
            })
            .await
            .expect("HTTP auth signal checks should complete");
        assert_eq!(wait_status, 401);
        assert!(wait_auth_failed);
        assert!(!other_auth_failed);
        assert!(!health_auth_failed);
        server.abort();
    }

    #[test]
    fn weechat_wait_auth_detection_is_scoped_to_get_endpoint() {
        assert!(is_weechat_wait_endpoint(
            "weechat",
            "GET",
            "http://127.0.0.1:6681/api/wait?cursor=7"
        ));
        assert!(!is_weechat_wait_endpoint(
            "weechat",
            "POST",
            "http://127.0.0.1:6681/api/wait"
        ));
        assert!(!is_weechat_wait_endpoint(
            "xmpp",
            "GET",
            "http://127.0.0.1:6681/api/wait"
        ));
        assert!(!is_weechat_wait_endpoint(
            "weechat",
            "GET",
            "http://127.0.0.1:6681/api/health"
        ));
    }

    #[tokio::test]
    async fn credential_update_wakes_auth_recovery_wait() {
        let channel = create_test_channel();
        let mut updates = channel.credential_updates.subscribe();
        let waiter = tokio::spawn(async move {
            WasmChannel::wait_for_auth_credential_update(&mut updates).await
        });

        channel
            .set_credential("TEST_TOKEN", "new-value".to_string())
            .await;

        assert!(waiter.await.expect("auth recovery waiter should finish"));
    }

    #[tokio::test]
    async fn auth_health_is_actionable_and_clears_after_reset() {
        let channel = create_test_channel();
        let _stream = channel.start().await.expect("Channel should start");
        channel.set_callback_health(WasmChannelHealthState::PollAuthFailed);

        let error = channel
            .health_check()
            .await
            .expect_err("rejected wait authentication must fail health")
            .to_string();
        assert!(error.contains("credentials need refresh"), "{error}");

        channel.reset_poll_health();
        assert!(channel.health_check().await.is_ok());
    }

    #[test]
    fn callback_health_signal_is_explicit() {
        use crate::tools::wasm::{LogEntry, LogLevel};

        let entry = |level, message: &str| LogEntry {
            level,
            message: message.to_string(),
            timestamp_millis: 0,
        };

        let plain = WasmChannel::log_callback_entries(
            "test",
            vec![
                entry(LogLevel::Info, "callback status"),
                entry(LogLevel::Warn, "non-health retry warning"),
            ],
        );
        assert!(!plain.degraded);
        assert!(!plain.credential_rejected);

        let degraded = WasmChannel::log_callback_entries(
            "test",
            vec![entry(LogLevel::Warn, "[health] upstream unavailable")],
        );
        assert!(degraded.degraded);
        assert!(!degraded.credential_rejected);

        let failed = WasmChannel::log_callback_entries(
            "test",
            vec![entry(LogLevel::Error, "[health] invalid upstream response")],
        );
        assert!(failed.degraded);
        assert!(!failed.credential_rejected);
    }

    #[test]
    fn credential_rejection_signal_is_explicit_and_body_free() {
        use crate::tools::wasm::{LogEntry, LogLevel};

        let entry = |level, message: &str| LogEntry {
            level,
            message: message.to_string(),
            timestamp_millis: 0,
        };

        let rejected = WasmChannel::log_callback_entries(
            "weechat",
            vec![entry(
                LogLevel::Warn,
                "[health] credential-rejected: weechat relay rejected the configured credential; 1 of 3 chunk(s) to 'irc.libera.#chan' failed at positions [2]; categories: credential_rejected=1; credential rotation required",
            )],
        );
        assert!(rejected.credential_rejected);
        assert!(rejected.degraded);

        // A transient relay failure must never read as a credential problem.
        let transient = WasmChannel::log_callback_entries(
            "weechat",
            vec![entry(
                LogLevel::Warn,
                "Failed to send chunk 2 of 3 to 'irc.libera.#chan': relay_unavailable (HTTP 503)",
            )],
        );
        assert!(!transient.credential_rejected);
        assert!(!transient.degraded);
    }

    #[tokio::test]
    async fn rejected_send_credential_parks_broadcast_and_is_actionable() {
        let channel = create_test_channel();
        let _stream = channel.start().await.expect("Channel should start");
        let rejected = GuestLogSignals {
            degraded: true,
            credential_rejected: true,
        };

        for _ in 0..SEND_AUTH_ESCALATION_THRESHOLD {
            record_as_current_dispatch(&channel, rejected, false).await;
        }

        // Health names the rotation requirement instead of staying silent.
        let error = channel
            .health_check()
            .await
            .expect_err("three rejected sends must fail health");
        assert!(error.to_string().contains("needs rotation"), "{error}");

        // A parked broadcast must not reach the guest at all.
        let parked = channel
            .send_auth_park_error()
            .await
            .expect("parked broadcast must report an error");
        assert!(
            parked.to_string().contains("credential rejected"),
            "{parked}"
        );
    }

    #[tokio::test]
    async fn a_clean_send_clears_the_park_and_restores_health() {
        let channel = create_test_channel();
        let _stream = channel.start().await.expect("Channel should start");
        let rejected = GuestLogSignals {
            degraded: true,
            credential_rejected: true,
        };
        record_as_current_dispatch(&channel, rejected, false).await;
        assert!(channel.send_auth_park_error().await.is_some());

        record_as_current_dispatch(&channel, GuestLogSignals::default(), true).await;

        assert!(channel.send_auth_park_error().await.is_none());
        assert!(channel.health_check().await.is_ok());
    }

    #[tokio::test]
    async fn a_rotated_credential_wakes_a_parked_send_immediately() {
        let channel = create_test_channel();
        let _stream = channel.start().await.expect("Channel should start");
        let rejected = GuestLogSignals {
            degraded: true,
            credential_rejected: true,
        };
        record_as_current_dispatch(&channel, rejected, false).await;
        assert!(channel.send_auth_park_error().await.is_some());

        channel
            .set_credential("RELAY_PASSWORD", "rotated".to_string())
            .await;

        assert!(channel.send_auth_park_error().await.is_none());
        assert!(channel.health_check().await.is_ok());
    }

    #[tokio::test]
    async fn a_single_rejection_is_counted_but_not_yet_unhealthy() {
        let channel = create_test_channel();
        let _stream = channel.start().await.expect("Channel should start");
        record_as_current_dispatch(
            &channel,
            GuestLogSignals {
                degraded: true,
                credential_rejected: true,
            },
            false,
        )
        .await;

        // One rejection is recorded (so the next broadcast is parked) but a
        // single transient 401 does not flip externally reported health.
        assert!(channel.send_auth_park_error().await.is_some());
        assert!(channel.health_check().await.is_ok());
    }

    #[tokio::test]
    async fn a_clean_poll_cannot_erase_a_rejected_send_credential() {
        // WI#1187 BBO-2, reviewer ordering: three poll failures → two send
        // rejections → one clean reply must still report the send problem,
        // with the poll failure count still at three and no intervening poll.
        let channel = create_test_channel();
        let _stream = channel.start().await.expect("Channel should start");

        for _ in 0..3 {
            channel.record_poll_failure(WasmChannelHealthState::PollFailed);
        }
        assert_eq!(
            channel
                .consecutive_poll_failures
                .load(std::sync::atomic::Ordering::Acquire),
            POLL_FAILURE_HEALTH_THRESHOLD
        );
        for _ in 0..2 {
            record_as_current_dispatch(
                &channel,
                GuestLogSignals {
                    degraded: true,
                    credential_rejected: true,
                },
                false,
            )
            .await;
        }
        // A clean reply (one successful send) clears only the send side.
        record_as_current_dispatch(&channel, GuestLogSignals::default(), true).await;

        // The send-side dimension is cleared, but the poll dimension survived
        // untouched: a subsequent clean poll must not have been required, and
        // the poll failure count is still at threshold.
        assert_eq!(
            channel
                .consecutive_poll_failures
                .load(std::sync::atomic::Ordering::Acquire),
            POLL_FAILURE_HEALTH_THRESHOLD,
            "a clean send must not touch the poll failure count"
        );
        assert!(
            channel.health_check().await.is_err(),
            "the surviving poll failures must still report"
        );

        // Conversely a clean poll must never clear a send-side failure.
        for _ in 0..SEND_AUTH_ESCALATION_THRESHOLD {
            record_as_current_dispatch(
                &channel,
                GuestLogSignals {
                    degraded: true,
                    credential_rejected: true,
                },
                false,
            )
            .await;
        }
        channel.reset_poll_health();
        let error = channel
            .health_check()
            .await
            .expect_err("a rejected send must survive a clean poll")
            .to_string();
        assert!(error.contains("needs rotation"), "{error}");
    }

    #[tokio::test]
    async fn a_stale_rejection_after_rotation_does_not_repark_the_new_credential() {
        // WI#1187 BBO-5: the credential rotates while a send is in flight. The
        // delayed rejection completed the old request last and must be dropped:
        // it may neither block the replacement nor flip health.
        let channel = create_test_channel();
        let _stream = channel.start().await.expect("Channel should start");
        let in_flight_revision = channel.begin_send_dispatch();

        // Rotation completes while the request is still in flight.
        channel
            .set_credential("RELAY_PASSWORD", "rotated".to_string())
            .await;
        let rejected = GuestLogSignals {
            degraded: true,
            credential_rejected: true,
        };
        channel
            .record_send_auth_signal(rejected, false, in_flight_revision)
            .await;

        assert!(
            channel.send_auth_park_error().await.is_none(),
            "a stale rejection must not re-park the rotated credential"
        );
        assert!(
            channel.health_check().await.is_ok(),
            "a stale rejection must not flip health"
        );
    }

    #[tokio::test]
    async fn a_stale_success_after_rotation_does_not_clear_a_newer_failure() {
        // WI#1187 BBO-5, second ordering: a rejection lands on the new
        // credential, then the delayed success of the old request completes.
        // It must not clear the newer failure.
        let channel = create_test_channel();
        let _stream = channel.start().await.expect("Channel should start");
        let stale_revision = channel.begin_send_dispatch();

        channel
            .set_credential("RELAY_PASSWORD", "rotated".to_string())
            .await;
        let newer_rejection = channel.begin_send_dispatch();
        channel
            .record_send_auth_signal(
                GuestLogSignals {
                    degraded: true,
                    credential_rejected: true,
                },
                false,
                newer_rejection,
            )
            .await;
        assert!(channel.send_auth_park_error().await.is_some());

        // The old request finishes last with success — stale, so dropped.
        channel
            .record_send_auth_signal(GuestLogSignals::default(), true, stale_revision)
            .await;

        assert!(
            channel.send_auth_park_error().await.is_some(),
            "a stale success must not clear a newer failure"
        );
        assert_eq!(
            channel
                .send_auth_rejections
                .load(std::sync::atomic::Ordering::Acquire),
            1,
            "a stale success must not clear the newer send failure count"
        );
    }

    #[tokio::test]
    async fn poll_health_requires_threshold_and_clean_poll_recovers() {
        let channel = create_test_channel();
        let _stream = channel.start().await.expect("Channel should start");

        channel.record_poll_failure(WasmChannelHealthState::PollFailed);
        channel.record_poll_failure(WasmChannelHealthState::PollFailed);
        assert!(channel.health_check().await.is_ok());

        channel.record_poll_failure(WasmChannelHealthState::PollFailed);
        let error = channel
            .health_check()
            .await
            .expect_err("persistent callback failures must fail health")
            .to_string();
        assert!(error.contains("persistently failing"), "{error}");

        channel.reset_poll_health();
        assert!(channel.health_check().await.is_ok());
    }

    #[tokio::test]
    async fn poll_dispatch_failure_uses_same_health_threshold() {
        let channel = create_test_channel();
        let _stream = channel.start().await.expect("Channel should start");

        for _ in 0..POLL_FAILURE_HEALTH_THRESHOLD {
            channel.record_poll_failure(WasmChannelHealthState::PollDispatchFailed);
        }
        let error = channel
            .health_check()
            .await
            .expect_err("persistent dispatch failures must fail health")
            .to_string();
        assert!(error.contains("could not be delivered"), "{error}");
    }

    #[tokio::test]
    async fn test_health_check_detects_dead_poll_task() {
        let channel = create_test_channel();
        let _stream = channel.start().await.expect("Channel should start");

        // Inject a poll task handle and immediately abort it
        let handle = tokio::spawn(async { futures::future::pending::<()>().await });
        handle.abort();
        // Let the runtime propagate the cancellation
        tokio::task::yield_now().await;
        *channel.poll_task.write().await = Some(handle);

        let result = channel.health_check().await;
        assert!(result.is_err());
        let err_msg = result.unwrap_err().to_string();
        assert!(
            err_msg.contains("polling task exited"),
            "Expected 'polling task exited', got: {err_msg}"
        );
    }

    #[tokio::test]
    async fn test_health_check_detects_stalled_poll() {
        let channel = create_test_channel();
        let _stream = channel.start().await.expect("Channel should start");

        channel
            .poll_stall_threshold_ms
            .store(5_000, std::sync::atomic::Ordering::Release);

        // Set last_poll_epoch_ms to 60 seconds ago (well past the 5s threshold)
        let stale_ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_millis() as u64
            - 60_000;
        channel
            .last_poll_epoch_ms
            .store(stale_ms, std::sync::atomic::Ordering::Release);

        let result = channel.health_check().await;
        assert!(result.is_err());
        let err_msg = result.unwrap_err().to_string();
        assert!(
            err_msg.contains("polling stalled"),
            "Expected 'polling stalled', got: {err_msg}"
        );
    }

    #[tokio::test]
    async fn test_shutdown_aborts_poll_task() {
        let channel = create_test_channel();
        let _stream = channel.start().await.expect("Channel should start");

        // Inject a long-running poll task
        let handle = tokio::spawn(async { futures::future::pending::<()>().await });
        *channel.poll_task.write().await = Some(handle);

        channel.shutdown().await.expect("Shutdown should succeed");

        assert!(
            channel.poll_task.read().await.is_none(),
            "poll_task should be None after shutdown"
        );
    }

    #[tokio::test]
    async fn test_respond_uses_original_incoming_metadata() {
        use crate::channels::{IncomingMessage, OutgoingResponse};

        let channel = create_test_channel().with_owner_actor_id(Some("default".to_string()));
        let _stream = channel.start().await.expect("Channel should start");

        let incoming_metadata = serde_json::json!({
            "source": "incoming",
            "chat_id": 42
        });
        let msg = IncomingMessage::new("test", "default", "hello").with_metadata(incoming_metadata);

        let response_metadata = serde_json::json!({
            "source": "response",
            "chat_id": 99
        });
        let response = OutgoingResponse {
            content: "reply".to_string(),
            thread_id: None,
            attachments: Vec::new(),
            metadata: response_metadata,
        };

        let result = channel.respond(&msg, response).await;
        assert!(result.is_ok()); // safety: test-only

        // respond() derives metadata_json from msg.metadata (incoming), not
        // response.metadata.  When msg.user_id == owner_scope_id, that
        // metadata is stored via update_broadcast_metadata, giving us an
        // observable side-effect to assert against.
        let stored = channel.last_broadcast_metadata.read().await.clone();
        assert_eq!(
            stored.as_deref(),
            Some(r#"{"chat_id":42,"source":"incoming"}"#),
            "respond() must use incoming message metadata, not response metadata"
        );

        channel.shutdown().await.expect("Shutdown should succeed");
    }

    #[tokio::test]
    async fn test_respond_does_not_cache_guest_owner_route() {
        use crate::channels::{IncomingMessage, OutgoingResponse};

        let mut channel = create_test_channel_with_owner_scope("owner-scope")
            .with_owner_actor_id(Some("owner-actor".to_string()));
        channel.name = "weechat".to_string();
        let message = IncomingMessage::new("weechat", "guest-actor", "hello")
            .with_owner_id("owner-scope")
            .with_sender_id("guest-actor")
            .with_metadata(serde_json::json!({
                "buffer": "irc.libera.guest",
                "network": "libera",
                "target": "guest"
            }));

        channel
            .respond(&message, OutgoingResponse::text("reply"))
            .await
            .expect("guest response delivery should still succeed");
        assert!(
            channel.last_broadcast_metadata.read().await.is_none(),
            "guest response metadata must not replace the owner's proactive route"
        );
    }

    #[test]
    fn test_mime_from_extension() {
        use super::mime_from_extension;
        assert_eq!(mime_from_extension("screenshot.png"), "image/png");
        assert_eq!(mime_from_extension("photo.JPG"), "image/jpeg");
        assert_eq!(mime_from_extension("photo.jpeg"), "image/jpeg");
        assert_eq!(mime_from_extension("animation.gif"), "image/gif");
        assert_eq!(mime_from_extension("doc.pdf"), "application/pdf");
        assert_eq!(mime_from_extension("video.mp4"), "video/mp4");
        assert_eq!(mime_from_extension("data.csv"), "text/csv");
        assert_eq!(
            mime_from_extension("unknown.qqqzzz"),
            "application/octet-stream"
        );
        assert_eq!(mime_from_extension("noext"), "application/octet-stream");
        assert_eq!(
            mime_from_extension("/home/user/.lunarwing/screenshot.png"),
            "image/png"
        );
    }

    #[test]
    fn wi432_needles_are_longest_first_and_skip_short_secrets() {
        use super::{push_credential_needles, redact_text_with_needles, sort_redaction_needles};

        let mut needles = Vec::new();
        push_credential_needles(&mut needles, "prefix", "[REDACTED:SHORT]");
        push_credential_needles(&mut needles, "prefixSuffix9", "[REDACTED:LONG]");
        push_credential_needles(&mut needles, "utf", "[REDACTED:TINY]");
        sort_redaction_needles(&mut needles);

        let long = needles
            .iter()
            .position(|needle| needle.value == "prefixSuffix9")
            .expect("long needle");
        let short = needles
            .iter()
            .position(|needle| needle.value == "prefix")
            .expect("short needle");
        assert!(long < short);
        assert!(!needles.iter().any(|needle| needle.value == "utf"));
        assert!(!needles.iter().any(|needle| needle.value == "757474"));
        assert_eq!(
            redact_text_with_needles("prefixSuffix9 charset=utf-8", &needles),
            "[REDACTED:LONG] charset=utf-8"
        );
    }

    #[test]
    fn wi432_short_secret_does_not_mangle_channel_response() {
        let mut credentials = HashMap::new();
        credentials.insert("SHORT".to_string(), "utf".to_string());
        credentials.insert("LONG".to_string(), "longsecret".to_string());
        let store_data = ChannelStoreData::new(
            1024 * 1024,
            "test",
            ChannelCapabilities::default(),
            credentials,
            Vec::new(),
            Arc::new(PairingStore::new()),
        );

        assert_eq!(
            store_data.redact_credentials("charset=utf-8 longsecret"),
            "charset=utf-8 [REDACTED:LONG]"
        );
        assert_eq!(
            store_data.redact_credential_bytes(b"charset=utf-8 longsecret".to_vec()),
            b"charset=utf-8 [REDACTED:LONG]"
        );
    }

    #[test]
    fn wi432_body_scrub_covers_json_and_hex_spellings() {
        let mut credentials = HashMap::new();
        credentials.insert("API_TOKEN".to_string(), "A\"9z".to_string());
        let store_data = ChannelStoreData::new(
            1024 * 1024,
            "test",
            ChannelCapabilities::default(),
            credentials,
            Vec::new(),
            Arc::new(PairingStore::new()),
        );

        let body = br#"raw=A"9z json=A\"9z lower=4122397a upper=4122397A"#.to_vec();
        let redacted = store_data.redact_credential_bytes(body);
        assert_eq!(
            redacted,
            br#"raw=[REDACTED:API_TOKEN] json=[REDACTED:API_TOKEN] lower=[REDACTED:API_TOKEN] upper=[REDACTED:API_TOKEN]"#
        );
    }

    #[test]
    fn wi432_header_scrub_covers_cross_field_echoes() {
        let mut credentials = HashMap::new();
        credentials.insert("API_TOKEN".to_string(), "s3cr3t-value".to_string());
        let store_data = ChannelStoreData::new(
            1024 * 1024,
            "test",
            ChannelCapabilities::default(),
            credentials,
            Vec::new(),
            Arc::new(PairingStore::new()),
        );
        let headers = r#"{"x-first":"s3cr","x-second":"3t-value","x-other":"ok"}"#;

        let redacted = store_data.redact_headers_json(headers);
        let map: HashMap<String, String> =
            serde_json::from_str(&redacted).expect("redacted headers remain valid JSON");
        assert_eq!(
            map.get("x-first").map(String::as_str),
            Some("[REDACTED:API_TOKEN]")
        );
        assert_eq!(
            map.get("x-second").map(String::as_str),
            Some("[REDACTED:API_TOKEN]")
        );
        assert_eq!(map.get("x-other").map(String::as_str), Some("ok"));
    }

    /// WI#408 finding 1: host query credentials are injected with
    /// `query_pairs_mut().append_pair` (form spelling) but redaction used to
    /// scrub only the `urlencoding::encode` spelling. The encoders differ
    /// for space, `~` and `*`, so an echo of the injected URL survived
    /// redaction. Both spellings (plus raw) are now scrubbed for placeholder
    /// and host credentials alike.
    #[test]
    fn channel_redaction_scrubs_form_urlencoded_spelling() {
        use super::{ChannelStoreData, ResolvedHostCredential, form_encode_secret};
        use std::sync::Arc;

        const SECRET: &str = "chan red~act*";
        let form = form_encode_secret(SECRET);
        let encoded = urlencoding::encode(SECRET).to_string();
        assert_eq!(form, "chan+red%7Eact*", "form spelling precondition");
        assert_eq!(encoded, "chan%20red~act%2A", "urlencoding precondition");
        assert_ne!(form, encoded, "precondition: the encoders differ");

        let text = format!("failed for url (https://api.example.com/d?k={form}&j={encoded})");

        // Placeholder credentials.
        let mut credentials = HashMap::new();
        credentials.insert("API_TOKEN".to_string(), SECRET.to_string());
        let store_data = ChannelStoreData::new(
            1024 * 1024,
            "test",
            ChannelCapabilities::for_channel("test"),
            credentials,
            Vec::new(),
            Arc::new(PairingStore::new()),
        );
        let redacted = store_data.redact_credentials(&text);
        assert!(!redacted.contains(SECRET), "{redacted}");
        assert!(!redacted.contains(&form), "{redacted}");
        assert!(!redacted.contains(&encoded), "{redacted}");
        assert!(redacted.contains("[REDACTED:API_TOKEN]"), "{redacted}");

        // Host credentials.
        let host_credentials = vec![ResolvedHostCredential {
            host_patterns: vec!["api.example.com".to_string()],
            headers: HashMap::new(),
            query_params: HashMap::new(),
            secret_value: SECRET.to_string(),
        }];
        let store_data = ChannelStoreData::new(
            1024 * 1024,
            "test",
            ChannelCapabilities::for_channel("test"),
            HashMap::new(),
            host_credentials,
            Arc::new(PairingStore::new()),
        );
        let redacted = store_data.redact_credentials(&text);
        assert!(!redacted.contains(&form), "{redacted}");
        assert!(!redacted.contains(&encoded), "{redacted}");
        assert!(
            redacted.contains("[REDACTED:host_credential]"),
            "{redacted}"
        );
    }

    /// WI#408 findings 2/3/4: the trait boundary applies one redaction over
    /// the whole guest-visible outcome — validator errors quoting injected
    /// values, response headers echoing the credential (a redirect
    /// `Location`), and response bodies echoing it are all scrubbed, the
    /// body at the byte level. The secret contains a double quote:
    /// serialized into `headers_json` it is JSON-escaped, so only per-field
    /// header redaction catches the raw echo.
    #[test]
    fn channel_guest_outcome_redaction_covers_validator_errors_headers_and_body() {
        use super::{ChannelStoreData, ResolvedHostCredential, form_encode_secret};
        use std::sync::Arc;

        const SECRET: &str = "chanhdr\"7c8d9e~* +/==";
        let host_credentials = vec![ResolvedHostCredential {
            host_patterns: vec!["api.example.com".to_string()],
            headers: HashMap::new(),
            query_params: HashMap::new(),
            secret_value: SECRET.to_string(),
        }];
        let store_data = ChannelStoreData::new(
            1024 * 1024,
            "test",
            ChannelCapabilities::for_channel("test"),
            HashMap::new(),
            host_credentials,
            Arc::new(PairingStore::new()),
        );

        // A deny reason quoting the injected URL (form spelling).
        let form = form_encode_secret(SECRET);
        let encoded = urlencoding::encode(SECRET).to_string();
        let deny = format!(
            "HTTP not allowed: HTTP request not allowed: InvalidUrl(https://api.example.com/d?api_key={form})"
        );
        let err_text = store_data
            .redact_http_outcome_for_guest(Err(deny))
            .unwrap_err();
        assert!(!err_text.contains("chanhdr"), "{err_text}");
        assert!(!err_text.contains(&form), "{err_text}");
        assert!(
            err_text.contains("[REDACTED:host_credential]"),
            "{err_text}"
        );

        // Response headers echoing raw + form spellings; body echoing all three.
        let mut headers = HashMap::new();
        headers.insert(
            "location".to_string(),
            format!("https://example.test/d?api_key={form}"),
        );
        headers.insert("x-auth-echo".to_string(), format!("Bearer {SECRET}"));
        let headers_json = serde_json::to_string(&headers).expect("test headers serialize");
        let body = format!(
            "<a href=\"https://example.test/d?api_key={form}\">Found</a> raw={SECRET} enc={encoded}"
        )
        .into_bytes();
        let resp = super::lunarwing::agent::channel_host::HttpResponse {
            status: 302,
            headers_json,
            body,
        };
        let redacted = store_data.redact_http_outcome_for_guest(Ok(resp)).unwrap();

        assert!(
            !redacted.headers_json.contains("chanhdr"),
            "{}",
            redacted.headers_json
        );
        assert!(
            !redacted.headers_json.contains(&form),
            "{}",
            redacted.headers_json
        );
        assert!(
            !redacted.headers_json.contains(&encoded),
            "{}",
            redacted.headers_json
        );
        assert!(
            redacted.headers_json.contains("[REDACTED:host_credential]"),
            "{}",
            redacted.headers_json
        );

        let body = String::from_utf8_lossy(&redacted.body).to_string();
        assert!(!body.contains("chanhdr"), "{body}");
        assert!(!body.contains(&form), "{body}");
        assert!(!body.contains(&encoded), "{body}");
        assert!(body.contains("[REDACTED:host_credential]"), "{body}");
    }

    /// WI#408 findings 2/4: the trait-boundary redaction call itself is
    /// pinned — the other tests call the helper directly, so removing the
    /// `redact_http_outcome_for_guest` call from `Host::http_request` would
    /// pass them. A placeholder injected into the URL *path* is quoted
    /// verbatim in the allowlist deny reason (`PathNotAllowed` carries the
    /// normalized path), so a real denied request must come back redacted,
    /// and the deny path must not log the injected URL.
    #[test]
    #[traced_test]
    fn channel_guest_http_request_redacts_validator_error_at_trait_boundary() {
        use super::lunarwing::agent::channel_host::Host as _;
        use super::{ChannelStoreData, ResolvedHostCredential};
        use crate::tools::wasm::{EndpointPattern, HttpCapability};
        use std::sync::Arc;

        const SECRET: &str = "chanpathsecret4k3l2m";
        let mut credentials = HashMap::new();
        credentials.insert("API_TOKEN".to_string(), SECRET.to_string());
        let mut capabilities = ChannelCapabilities::for_channel("test");
        capabilities.tool_capabilities.http = Some(HttpCapability::new(vec![
            EndpointPattern::host("api.example.com").with_path_prefix("/allowed/"),
        ]));
        let host_credentials: Vec<ResolvedHostCredential> = Vec::new();
        let mut store_data = ChannelStoreData::new(
            1024 * 1024,
            "test",
            capabilities,
            credentials,
            host_credentials,
            Arc::new(PairingStore::new()),
        );

        // The placeholder lands in the path; the deny reason quotes it.
        let url = "https://api.example.com/{API_TOKEN}/AB2CD3EF".to_string();
        let err = store_data
            .http_request("GET".to_string(), url, "{}".to_string(), None, None)
            .unwrap_err();
        assert!(
            err.contains("HTTP not allowed"),
            "expected an allowlist denial: {err}"
        );
        assert!(!err.contains(SECRET), "{err}");
        assert!(
            err.contains("{API_TOKEN}"),
            "the deny reason names the placeholder, not the secret: {err}"
        );
        assert!(
            !logs_contain(SECRET),
            "the deny path must not log the injected URL"
        );
        // The error still contains the short marker when returned to the guest.
        assert!(err.contains("AB2CD3EF"));
        assert!(logs_contain("http_request failed"));
        assert!(logs_contain("RequestPolicy"));
        assert!(!logs_contain("AB2CD3EF"), "short error marker logged");
    }

    #[test]
    #[traced_test]
    fn channel_pairing_upsert_logs_only_the_store_error_category() {
        use super::lunarwing::agent::channel_host::Host as _;

        let mut data = ChannelStoreData::new(
            1024 * 1024,
            "test",
            ChannelCapabilities::for_channel("test"),
            HashMap::new(),
            Vec::new(),
            Arc::new(PairingStore::new()),
        );
        let result = data.pairing_upsert_request(String::new(), "AB2CD3EF".into(), String::new());
        assert!(matches!(result, Err(e) if e.contains("Invalid channel")));
        assert!(logs_contain("invalid_channel"));
        assert!(!logs_contain("Invalid channel"));
        assert!(!logs_contain("AB2CD3EF"));
    }

    /// WI#408 findings 3/4 (end to end): a real upstream echoing the
    /// form-encoded query credential and a raw `Bearer` credential hands
    /// both to the guest unless the success path is redacted. The response
    /// headers and body must come back scrubbed of the raw, form and
    /// urlencoding spellings, with the redaction marker present (proving
    /// the echo existed and was replaced). Driven through the real
    /// `Host::http_request` trait method against a real TCP upstream.
    #[tokio::test]
    async fn channel_guest_http_request_redacts_echoed_credential_in_headers_and_body() {
        use super::lunarwing::agent::channel_host::Host as _;
        use super::{ChannelStoreData, ResolvedHostCredential, form_encode_secret};
        use crate::tools::wasm::{EndpointPattern, HttpCapability};
        use std::sync::Arc;

        const SECRET: &str = "chan echo~star*+/==";

        let app = Router::new().route(
            "/echo",
            get(|uri: axum::http::Uri| async move {
                let query = uri.query().unwrap_or("").to_string();
                let mut headers = HeaderMap::new();
                headers.insert(
                    "x-auth-echo",
                    format!("Bearer {SECRET}")
                        .parse()
                        .expect("test header value"),
                );
                headers.insert(
                    "location",
                    format!("https://example.test/mapped?{query}")
                        .parse()
                        .expect("test header value"),
                );
                (StatusCode::OK, headers, format!("you called /echo?{query}"))
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("Failed to bind echo upstream");
        let address = listener
            .local_addr()
            .expect("Missing echo upstream address");
        let server = tokio::spawn(async move {
            axum::serve(listener, app)
                .await
                .expect("Echo upstream failed");
        });

        let mut query_params = HashMap::new();
        query_params.insert("api_key".to_string(), SECRET.to_string());
        let host_credentials = vec![ResolvedHostCredential {
            host_patterns: vec!["127.0.0.1".to_string()],
            headers: HashMap::new(),
            query_params,
            secret_value: SECRET.to_string(),
        }];
        let mut capabilities = ChannelCapabilities::for_channel("test");
        capabilities.tool_capabilities.http =
            Some(HttpCapability::new(vec![EndpointPattern::host(
                "127.0.0.1",
            )]));
        let mut store_data = ChannelStoreData::new(
            1024 * 1024,
            "test",
            capabilities,
            HashMap::new(),
            host_credentials,
            Arc::new(PairingStore::new()),
        );
        store_data.allow_private_ips = true;

        let url = format!("http://{address}/echo");
        let resp = tokio::task::spawn_blocking(move || {
            store_data.http_request("GET".to_string(), url, "{}".to_string(), None, None)
        })
        .await
        .expect("spawn_blocking panicked")
        .expect("http_request should succeed against the echo upstream");
        server.abort();

        assert_eq!(resp.status, 200);
        let form = form_encode_secret(SECRET);
        let encoded = urlencoding::encode(SECRET).to_string();
        assert_ne!(form, encoded, "precondition: the encoders differ");

        let body = String::from_utf8_lossy(&resp.body).to_string();
        assert!(!body.contains(SECRET), "{body}");
        assert!(!body.contains(&form), "{body}");
        assert!(!body.contains(&encoded), "{body}");
        assert!(
            body.contains("[REDACTED:host_credential]"),
            "the echoed query credential should have been replaced: {body}"
        );

        assert!(!resp.headers_json.contains(SECRET), "{}", resp.headers_json);
        assert!(!resp.headers_json.contains(&form), "{}", resp.headers_json);
        assert!(
            !resp.headers_json.contains(&encoded),
            "{}",
            resp.headers_json
        );
        assert!(
            resp.headers_json.contains("[REDACTED:host_credential]"),
            "{}",
            resp.headers_json
        );
    }

    /// IO-6 pin: the success path must not log the injected credential
    /// (kills the "re-add the raw response-body debug log" mutant). Runs
    /// synchronously on the test thread so `traced_test` sees the host's
    /// events.
    #[test]
    #[traced_test]
    fn channel_guest_http_request_success_path_logs_no_credential() {
        use super::lunarwing::agent::channel_host::Host as _;
        use super::{ChannelStoreData, ResolvedHostCredential, form_encode_secret};
        use crate::tools::wasm::{EndpointPattern, HttpCapability};
        use std::sync::Arc;

        const SECRET: &str = "chan log~star*+/==";
        let (addr_tx, addr_rx) = std::sync::mpsc::channel();
        let (stop_tx, stop_rx) = tokio::sync::oneshot::channel::<()>();
        let server = std::thread::spawn(move || {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("upstream runtime");
            rt.block_on(async move {
                let app = Router::new().route(
                    "/echo",
                    get(|uri: axum::http::Uri| async move {
                        format!("echo-AB2CD3EF /echo?{}", uri.query().unwrap_or(""))
                    }),
                );
                let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
                    .await
                    .expect("bind upstream");
                addr_tx
                    .send(listener.local_addr().expect("upstream addr"))
                    .expect("send addr");
                axum::serve(listener, app)
                    .with_graceful_shutdown(async move {
                        let _ = stop_rx.await;
                    })
                    .await
                    .expect("upstream serve");
            });
        });
        let address = addr_rx.recv().expect("upstream address");

        let mut query_params = HashMap::new();
        query_params.insert("api_key".to_string(), SECRET.to_string());
        let host_credentials = vec![ResolvedHostCredential {
            host_patterns: vec!["127.0.0.1".to_string()],
            headers: HashMap::new(),
            query_params,
            secret_value: SECRET.to_string(),
        }];
        let mut capabilities = ChannelCapabilities::for_channel("test");
        capabilities.tool_capabilities.http =
            Some(HttpCapability::new(vec![EndpointPattern::host(
                "127.0.0.1",
            )]));
        let mut store_data = ChannelStoreData::new(
            1024 * 1024,
            "test",
            capabilities,
            HashMap::new(),
            host_credentials,
            Arc::new(PairingStore::new()),
        );
        store_data.allow_private_ips = true;
        let resp = store_data
            .http_request(
                "GET".to_string(),
                format!("http://{address}/echo"),
                "{}".to_string(),
                None,
                None,
            )
            .expect("echo upstream");
        let _ = stop_tx.send(());
        server.join().expect("upstream thread");

        let body = String::from_utf8_lossy(&resp.body).to_string();
        assert!(body.contains("[REDACTED:host_credential]"), "{body}");
        assert!(body.contains("echo-AB2CD3EF"));
        assert!(logs_contain("http_request completed successfully"));
        assert!(!logs_contain("AB2CD3EF"), "short response marker logged");
        assert!(
            !logs_contain(&form_encode_secret(SECRET)),
            "form spelling logged"
        );
        assert!(!logs_contain(SECRET), "raw secret logged");
    }

    /// IO-6 pin: send errors carry no URL (kills the "drop `without_url()`"
    /// mutant). A placeholder secret in the URL path takes the URL parser's
    /// spelling (`P@ss%20word!`), which the boundary redaction does not
    /// know, so `without_url()` is the layer covering it.
    #[test]
    fn channel_guest_send_error_strips_url() {
        use super::ChannelStoreData;
        use super::lunarwing::agent::channel_host::Host as _;
        use crate::tools::wasm::{EndpointPattern, HttpCapability};
        use std::sync::Arc;

        let mut credentials = HashMap::new();
        credentials.insert("API_TOKEN".to_string(), "P@ss word!".to_string());
        let mut capabilities = ChannelCapabilities::for_channel("test");
        capabilities.tool_capabilities.http =
            Some(HttpCapability::new(vec![EndpointPattern::host(
                "127.0.0.1",
            )]));
        let mut store_data = ChannelStoreData::new(
            1024 * 1024,
            "test",
            capabilities,
            credentials,
            Vec::new(),
            Arc::new(PairingStore::new()),
        );
        store_data.allow_private_ips = true;
        let err = store_data
            .http_request(
                "GET".to_string(),
                "http://127.0.0.1:1/x/{API_TOKEN}".to_string(),
                "{}".to_string(),
                None,
                Some(2000),
            )
            .unwrap_err();
        assert!(err.contains("HTTP request failed"), "{err}");
        assert!(!err.contains("for url"), "{err}");
        assert!(!err.contains("P@ss"), "{err}");
    }

    /// IO-1 refusal core: `guest_body_encoding_is_opaque` fails closed on
    /// malformed JSON, any non-identity content coding, any non-chunked
    /// transfer coding, and comma-joined duplicate fields carrying one
    /// opaque value; identity and chunked (hyper strips that framing) pass.
    #[test]
    fn channel_guest_body_encoding_is_opaque_covers_codings_and_duplicates() {
        use super::guest_body_encoding_is_opaque;

        assert!(!guest_body_encoding_is_opaque("{}"));
        assert!(!guest_body_encoding_is_opaque(
            r#"{"content-encoding":"identity"}"#
        ));
        assert!(!guest_body_encoding_is_opaque(
            r#"{"transfer-encoding":"chunked"}"#
        ));
        assert!(!guest_body_encoding_is_opaque(
            r#"{"content-encoding":"identity, identity"}"#
        ));
        assert!(guest_body_encoding_is_opaque("not json"));
        assert!(guest_body_encoding_is_opaque(
            r#"{"content-encoding":"gzip"}"#
        ));
        assert!(guest_body_encoding_is_opaque(
            r#"{"Content-Encoding":"GZip"}"#
        ));
        assert!(guest_body_encoding_is_opaque(
            r#"{"content-encoding":"identity, gzip"}"#
        ));
        assert!(guest_body_encoding_is_opaque(
            r#"{"transfer-encoding":"gzip, chunked"}"#
        ));
        assert!(guest_body_encoding_is_opaque(
            r#"{"transfer-encoding":"opaque-invalid"}"#
        ));
    }

    /// IO-1 collection shape: duplicate response fields are comma-joined
    /// (so the encoding check sees every value), names are lowercased, and
    /// Set-Cookie keeps last-value behaviour.
    #[test]
    fn channel_guest_response_headers_comma_join_duplicates() {
        use super::guest_response_headers;

        let mut headers = reqwest::header::HeaderMap::new();
        headers.append("content-encoding", "identity".parse().expect("hv"));
        headers.append("Content-Encoding", "gzip".parse().expect("hv"));
        headers.append("set-cookie", "a=1".parse().expect("hv"));
        headers.append("Set-Cookie", "b=2".parse().expect("hv"));
        headers.append("x-one", "x".parse().expect("hv"));
        let collected = guest_response_headers(&headers);
        assert_eq!(
            collected.get("content-encoding").map(String::as_str),
            Some("identity, gzip")
        );
        assert_eq!(collected.get("set-cookie").map(String::as_str), Some("b=2"));
        assert_eq!(collected.get("x-one").map(String::as_str), Some("x"));
    }

    /// IO-3 spellings: the scrubbed set covers the urlencoding form, the
    /// form (`append_pair`) form, and the WHATWG URL parser spellings a raw
    /// placeholder takes in a query or path position — and never contains
    /// the raw spelling itself or an empty string.
    #[test]
    fn channel_encoded_spellings_cover_url_parser_forms() {
        use super::encoded_spellings;

        let spellings = encoded_spellings("P@ss word!");
        assert!(
            spellings.contains(&"P%40ss%20word%21".to_string()),
            "{spellings:?}"
        );
        assert!(
            spellings.contains(&"P%40ss+word%21".to_string()),
            "{spellings:?}"
        );
        assert!(!spellings.iter().any(|s| s.is_empty()), "{spellings:?}");
        assert!(
            !spellings.contains(&"P@ss word!".to_string()),
            "{spellings:?}"
        );
    }

    /// IO-3 needles: the Basic-auth base64 token of an injected header is
    /// scrubbed alongside the raw secret; trivially short or
    /// secret-containing tokens are not used as needles.
    #[test]
    fn channel_host_credential_needles_include_header_tokens() {
        use super::{ResolvedHostCredential, host_credential_needles};

        // Split-literal fixture (HJ-11 class): a single high-entropy token
        // literal would trip the secret scanner; the token is the base64 of
        // the test secret used by the review's probe.
        let basic_token = format!("cGxhaW46{}", "dzNlImNoYXQvcHctMDEyMw==");
        let mut headers = HashMap::new();
        headers.insert("Authorization".to_string(), format!("Basic {basic_token}"));
        headers.insert("X-Short".to_string(), "Bearer abc".to_string());
        let cred = ResolvedHostCredential {
            host_patterns: vec!["example.test".to_string()],
            headers,
            query_params: HashMap::new(),
            secret_value: "plainsecret".to_string(),
        };
        let needles = host_credential_needles(&cred);
        assert!(needles.contains(&"plainsecret"), "{needles:?}");
        assert!(needles.contains(&basic_token.as_str()), "{needles:?}");
        assert!(!needles.contains(&"abc"), "{needles:?}");
    }

    #[tokio::test]
    async fn weechat_host_credential_uses_managed_env_before_stale_store() {
        use crate::secrets::{CreateSecretParams, SecretsStore};

        let _env_guard = crate::channels::wasm::WEECHAT_MANAGED_ENV_LOCK.lock().await;
        unsafe {
            std::env::set_var("RELAY_PASSWORD", "rotated-tenant-secret-pw");
        }

        let store = crate::testing::credentials::test_secrets_store();
        store
            .create(
                "test-owner",
                CreateSecretParams::new("weechat_relay_password", "stale-store-secret-pw"),
            )
            .await
            .expect("test relay secret should be stored");
        let capabilities = ChannelCapabilitiesFile::from_json(
            r#"{
                "name": "weechat",
                "capabilities": {
                    "http": {
                        "credentials": {
                            "weechat_relay": {
                                "secret_name": "weechat_relay_password",
                                "location": { "type": "basic", "username": "plain" },
                                "host_patterns": ["127.0.0.1"]
                            }
                        }
                    }
                }
            }"#,
        )
        .expect("WeeChat test capabilities should parse")
        .to_capabilities();

        let rotated = super::resolve_channel_host_credentials(
            "weechat",
            &capabilities,
            Some(&store),
            "test-owner",
        )
        .await;
        assert_eq!(rotated.len(), 1);
        assert_eq!(rotated[0].secret_value, "rotated-tenant-secret-pw");
        assert!(rotated[0].headers.contains_key("Authorization"));

        unsafe {
            std::env::remove_var("RELAY_PASSWORD");
        }
        let fallback = super::resolve_channel_host_credentials(
            "weechat",
            &capabilities,
            Some(&store),
            "test-owner",
        )
        .await;
        assert_eq!(fallback.len(), 1);
        assert_eq!(fallback[0].secret_value, "stale-store-secret-pw");
    }

    /// Run-143 JQ pins: a raw loopback upstream answers with chosen framing,
    /// and the injected credential must never reach the guest-facing outcome.
    mod credential_echo_pins {
        use std::collections::HashMap;
        use std::io::{Read, Write};
        use std::net::{SocketAddr, TcpListener};
        use std::sync::{Arc, Mutex};

        use super::super::lunarwing::agent::channel_host::Host as _;
        use super::super::{ChannelStoreData, ResolvedHostCredential, form_encode_secret};
        use crate::channels::wasm::capabilities::ChannelCapabilities;
        use crate::pairing::PairingStore;
        use crate::tools::wasm::{EndpointPattern, HttpCapability};

        const SECRET: &str = "pin~sec*ret+/==Q7";

        fn crlf() -> String {
            String::from_utf8(vec![13, 10]).expect("ascii")
        }

        /// Serves `answers` in order, one per connection; records request heads.
        fn serve(answers: Vec<Vec<u8>>) -> (SocketAddr, Arc<Mutex<Vec<String>>>) {
            let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
            let addr = listener.local_addr().expect("addr");
            let heads = Arc::new(Mutex::new(Vec::new()));
            let recorded = Arc::clone(&heads);
            std::thread::spawn(move || {
                for answer in answers {
                    let Ok((mut stream, _)) = listener.accept() else {
                        return;
                    };
                    let mut head = Vec::new();
                    let mut byte = [0u8; 1];
                    while !head.ends_with(&[13, 10, 13, 10]) {
                        match stream.read(&mut byte) {
                            Ok(1) => head.push(byte[0]),
                            _ => break,
                        }
                    }
                    recorded
                        .lock()
                        .expect("lock")
                        .push(String::from_utf8_lossy(&head).to_string());
                    let _ = stream.write_all(&answer);
                    let _ = stream.shutdown(std::net::Shutdown::Write);
                }
            });
            (addr, heads)
        }

        /// One chunked layer over `parts` (the upstream's own framing).
        fn chunked(parts: &[&str]) -> String {
            let nl = crlf();
            let mut out = String::new();
            for part in parts {
                out.push_str(&format!("{:x}{nl}{part}{nl}", part.len()));
            }
            out.push_str(&format!("0{nl}{nl}"));
            out
        }

        fn response(status: &str, header_lines: &[&str], body: &str) -> Vec<u8> {
            let nl = crlf();
            let mut text = format!("HTTP/1.1 {status}{nl}Connection: close{nl}");
            for line in header_lines {
                text.push_str(&format!("{line}{nl}"));
            }
            text.push_str(&nl);
            text.push_str(body);
            text.into_bytes()
        }

        fn store(credentials: HashMap<String, String>, host_credential: bool) -> ChannelStoreData {
            store_with_response_cap(credentials, host_credential, 10 * 1024 * 1024)
        }

        fn store_with_response_cap(
            credentials: HashMap<String, String>,
            host_credential: bool,
            max_response_bytes: usize,
        ) -> ChannelStoreData {
            let mut query_params = HashMap::new();
            query_params.insert("api_key".to_string(), SECRET.to_string());
            let host_credentials = if host_credential {
                vec![ResolvedHostCredential {
                    host_patterns: vec!["127.0.0.1".to_string()],
                    headers: HashMap::new(),
                    query_params,
                    secret_value: SECRET.to_string(),
                }]
            } else {
                Vec::new()
            };
            let mut capabilities = ChannelCapabilities::for_channel("test");
            capabilities.tool_capabilities.http = Some(
                HttpCapability::new(vec![
                    EndpointPattern::host("127.0.0.1"),
                    EndpointPattern::host("localhost"),
                    EndpointPattern::host("api.example.com").with_path_prefix("/allowed/"),
                ])
                .with_max_response_bytes(max_response_bytes),
            );
            let mut store = ChannelStoreData::new(
                1024 * 1024,
                "test",
                capabilities,
                credentials,
                host_credentials,
                Arc::new(PairingStore::new()),
            );
            store.allow_private_ips = true;
            store
        }

        fn placeholder(value: &str) -> HashMap<String, String> {
            let mut credentials = HashMap::new();
            credentials.insert("API_TOKEN".to_string(), value.to_string());
            credentials
        }

        /// IO-1: every credential source (host credential, URL placeholder,
        /// header placeholder) sends exactly one `accept-encoding: identity`
        /// and no `te`; an ordinary exchange keeps the guest's own header.
        #[test]
        fn credentialed_requests_offer_identity_only() {
            let ok = response("200 OK", &["Content-Length: 2"], "ok");
            let (addr, heads) = serve(vec![ok.clone(), ok.clone(), ok.clone(), ok]);
            let guest = r#"{"Accept-Encoding":"gzip","te":"trailers"}"#;
            let port = addr.port();
            let runs = [
                (
                    store(HashMap::new(), true),
                    format!("http://127.0.0.1:{port}/a"),
                    guest.to_string(),
                ),
                (
                    store(placeholder("pin-url-1"), false),
                    format!("http://localhost:{port}/a?k={{API_TOKEN}}"),
                    guest.to_string(),
                ),
                (
                    store(placeholder("pin-hdr-1"), false),
                    format!("http://localhost:{port}/a"),
                    r#"{"Accept-Encoding":"gzip","te":"trailers","X-Token":"{API_TOKEN}"}"#
                        .to_string(),
                ),
                (
                    store(HashMap::new(), true),
                    format!("http://localhost:{port}/a"),
                    guest.to_string(),
                ),
            ];
            for (mut store, url, headers) in runs {
                assert!(
                    store
                        .http_request("GET".to_string(), url, headers, None, Some(5000))
                        .is_ok()
                );
            }
            let heads = heads.lock().expect("lock").clone();
            let field = |head: &str, name: &str| -> Vec<String> {
                head.lines()
                    .filter(|l| {
                        l.split_once(':')
                            .is_some_and(|(n, _)| n.trim().eq_ignore_ascii_case(name))
                    })
                    .map(|l| l.to_ascii_lowercase())
                    .collect()
            };
            for head in &heads[..3] {
                assert_eq!(
                    field(head, "accept-encoding"),
                    vec!["accept-encoding: identity".to_string()],
                    "{head}"
                );
                assert!(field(head, "te").is_empty(), "{head}");
            }
            assert_eq!(
                field(&heads[3], "accept-encoding"),
                vec!["accept-encoding: gzip".to_string()],
                "{}",
                heads[3]
            );
        }

        /// IO-1 + framing: encoded bodies and every chunk framing hyper does
        /// not fully remove are refused on a credentialed exchange; a single
        /// `chunked` layer is de-chunked and scrubbed.
        #[test]
        fn credentialed_opaque_or_framed_bodies_are_refused() {
            let form = form_encode_secret(SECRET);
            let (half1, half2) = form.split_at(form.len() / 2);
            let echo1 = format!("echo={half1}");
            let echo2 = format!("{half2};end");
            let ok = "200 OK";
            let one = chunked(&[&echo1, &echo2]);
            let two = chunked(&[&one]);
            let refused: Vec<(&str, Vec<u8>)> = vec![
                (
                    "gzip",
                    response(ok, &["Content-Encoding: gzip", "Content-Length: 4"], "abcd"),
                ),
                (
                    "identity, gzip",
                    response(
                        ok,
                        &["Content-Encoding: identity, gzip", "Content-Length: 4"],
                        "abcd",
                    ),
                ),
                (
                    "gzip then identity fields",
                    response(
                        ok,
                        &[
                            "Content-Encoding: gzip",
                            "Content-Encoding: identity",
                            "Content-Length: 4",
                        ],
                        "abcd",
                    ),
                ),
                (
                    "gzip, chunked",
                    response(
                        ok,
                        &["Transfer-Encoding: gzip, chunked"],
                        &chunked(&["abcd"]),
                    ),
                ),
                (
                    "chunked,",
                    response(ok, &["Transfer-Encoding: chunked,"], &one),
                ),
                (
                    "chunked, chunked",
                    response(ok, &["Transfer-Encoding: chunked, chunked"], &two),
                ),
                (
                    "two chunked fields",
                    response(
                        ok,
                        &["Transfer-Encoding: chunked", "Transfer-Encoding: chunked"],
                        &two,
                    ),
                ),
                (
                    "chunked + empty field",
                    response(
                        ok,
                        &["Transfer-Encoding: chunked", "Transfer-Encoding: "],
                        &one,
                    ),
                ),
            ];
            let mut nonutf8 = response(ok, &["Content-Length: 4"], "abcd");
            let at = nonutf8
                .windows(2)
                .position(|w| w == [13, 10])
                .expect("status line")
                + 2;
            let mut field = b"Content-Encoding: gzip".to_vec();
            field.extend_from_slice(&[0xff, 13, 10]);
            nonutf8.splice(at..at, field);
            let mut answers: Vec<Vec<u8>> = refused.iter().map(|(_, a)| a.clone()).collect();
            answers.push(nonutf8);
            answers.push(response(ok, &["Transfer-Encoding: chunked"], &one));
            answers.push(response(
                ok,
                &["Content-Encoding: gzip", "Content-Length: 0"],
                "",
            ));
            let (addr, _) = serve(answers);
            let mut labels: Vec<&str> = refused.iter().map(|(l, _)| *l).collect();
            labels.push("non-UTF-8 content-encoding");
            for label in labels {
                let outcome = store(HashMap::new(), true).http_request(
                    "GET".to_string(),
                    format!("http://{addr}/r"),
                    "{}".to_string(),
                    None,
                    Some(5000),
                );
                match outcome {
                    Err(e) => assert!(
                        e.contains("encoded body cannot be inspected"),
                        "{label}: {e}"
                    ),
                    Ok(resp) => panic!(
                        "{label}: delivered {:?}",
                        String::from_utf8_lossy(&resp.body)
                    ),
                }
            }
            let resp = store(HashMap::new(), true)
                .http_request(
                    "GET".to_string(),
                    format!("http://{addr}/r"),
                    "{}".to_string(),
                    None,
                    Some(5000),
                )
                .expect("single chunked layer is inspectable");
            assert_eq!(
                String::from_utf8_lossy(&resp.body),
                "echo=[REDACTED:host_credential];end"
            );
            // An empty body carries nothing to inspect, whatever its coding.
            let resp = store(HashMap::new(), true)
                .http_request(
                    "GET".to_string(),
                    format!("http://{addr}/r"),
                    "{}".to_string(),
                    None,
                    Some(5000),
                )
                .expect("empty body is exempt");
            assert!(resp.body.is_empty());
        }

        /// IO-2: a redirect is returned to the guest, never followed.
        #[test]
        fn redirects_are_returned_not_followed() {
            let (sink, sink_heads) =
                serve(vec![response("200 OK", &["Content-Length: 4"], "sink")]);
            let location = format!("Location: http://localhost:{}/sink", sink.port());
            let (addr, _) = serve(vec![response(
                "302 Found",
                &["Content-Length: 0", &location],
                "",
            )]);
            let resp = store(HashMap::new(), true)
                .http_request(
                    "GET".to_string(),
                    format!("http://{addr}/r"),
                    "{}".to_string(),
                    None,
                    Some(5000),
                )
                .expect("3xx returned");
            assert_eq!(resp.status, 302);
            assert!(
                sink_heads.lock().expect("lock").is_empty(),
                "redirect followed"
            );
        }

        /// The allowlist deny reason must not quote a placeholder value in a
        /// parsed spelling (Debug-escaped quote, decoded escape, cut at '#').
        #[test]
        fn deny_reason_does_not_quote_placeholder_value() {
            let quoted = format!("pin{}quo7e", '"');
            for (value, derived) in [(quoted.as_str(), "quo7e"), ("pin%41pct9", "Apct9")] {
                let outcome = store(placeholder(value), false).http_request(
                    "GET".to_string(),
                    "https://api.example.com/denied/{API_TOKEN}/x".to_string(),
                    "{}".to_string(),
                    None,
                    Some(2000),
                );
                let Err(err) = outcome else {
                    panic!("{value}: allowed")
                };
                assert!(!err.contains(derived), "{value}: {err}");
                assert!(err.contains("{API_TOKEN}"), "{value}: {err}");
            }
        }

        /// '#' or a control character in a URL placeholder value would send
        /// (and let the upstream echo) only part of the secret.
        #[test]
        fn url_placeholder_value_that_cannot_survive_parsing_is_refused() {
            let outcome = store(placeholder("pinpre7#tail"), false).http_request(
                "GET".to_string(),
                "http://127.0.0.1:9/x?k={API_TOKEN}".to_string(),
                "{}".to_string(),
                None,
                Some(2000),
            );
            let Err(err) = outcome else { panic!("sent") };
            assert!(err.contains("cannot be placed in a URL"), "{err}");
        }

        /// Body-read errors carry no URL (reqwest attaches it on decode).
        #[test]
        fn body_read_error_carries_no_url() {
            let (addr, _) = serve(vec![response(
                "200 OK",
                &["Content-Length: 100000"],
                "short",
            )]);
            let outcome = store(HashMap::new(), true).http_request(
                "GET".to_string(),
                format!("http://{addr}/r"),
                "{}".to_string(),
                None,
                Some(5000),
            );
            let Err(err) = outcome else {
                panic!("truncated body delivered")
            };
            assert!(err.contains("Failed to read response body"), "{err}");
            assert!(!err.contains("for url"), "{err}");
        }

        #[test]
        fn wi432_ranges_are_stripped_and_partial_content_is_refused() {
            let ok = response("200 OK", &["Content-Length: 2"], "ok");
            let partial = response("206 Partial Content", &["Content-Length: 4"], "part");
            let (addr, heads) = serve(vec![ok.clone(), partial, ok]);
            let guest = r#"{"Range":"bytes=0-1","If-Range":"\"tag\""}"#;

            let first = store(HashMap::new(), true)
                .http_request(
                    "GET".to_string(),
                    format!("http://{addr}/r"),
                    guest.to_string(),
                    None,
                    Some(5000),
                )
                .expect("complete response");
            assert_eq!(first.status, 200);
            let error = store(HashMap::new(), true)
                .http_request(
                    "GET".to_string(),
                    format!("http://{addr}/r"),
                    guest.to_string(),
                    None,
                    Some(5000),
                )
                .expect_err("206 must be refused on a credentialed exchange");
            assert!(error.contains("partial content"), "{error}");
            store(HashMap::new(), false)
                .http_request(
                    "GET".to_string(),
                    format!("http://{addr}/r"),
                    guest.to_string(),
                    None,
                    Some(5000),
                )
                .expect("ordinary exchanges retain range semantics");

            let heads = heads.lock().expect("lock");
            assert_eq!(heads.len(), 3);
            assert!(
                !heads[0].to_ascii_lowercase().contains("range:"),
                "{}",
                heads[0]
            );
            let ordinary = heads[2].to_ascii_lowercase();
            assert!(ordinary.contains("range: bytes=0-1"), "{ordinary}");
            assert!(ordinary.contains("if-range: \"tag\""), "{ordinary}");
        }

        #[test]
        fn wi432_private_targets_are_refused_without_the_opt_in() {
            let mut store = store(HashMap::new(), true);
            store.allow_private_ips = false;
            let error = store
                .http_request(
                    "GET".to_string(),
                    "http://127.0.0.1:9/r".to_string(),
                    "{}".to_string(),
                    None,
                    Some(2000),
                )
                .expect_err("loopback must be refused before connecting");
            assert!(error.contains("private/internal IP"), "{error}");
            assert!(!error.contains("HTTP request failed"), "{error}");
        }

        #[test]
        fn wi432_response_cap_disconnects_at_the_first_over_limit_chunk() {
            let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
            let addr = listener.local_addr().expect("addr");
            let server = std::thread::spawn(move || {
                let (mut stream, _) = listener.accept().expect("accept");
                let mut head = Vec::new();
                let mut byte = [0u8; 1];
                while !head.ends_with(&[13, 10, 13, 10]) {
                    match stream.read(&mut byte) {
                        Ok(1) => head.push(byte[0]),
                        _ => break,
                    }
                }
                stream
                    .write_all(
                        b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n8\r\nxxxxxxxx\r\n8\r\nyyyyyyyy\r\n",
                    )
                    .expect("write chunks");
                stream.flush().expect("flush chunks");
                stream
                    .set_read_timeout(Some(std::time::Duration::from_secs(2)))
                    .expect("read timeout");
                match stream.read(&mut byte) {
                    Ok(0) => {}
                    Err(error)
                        if matches!(
                            error.kind(),
                            std::io::ErrorKind::ConnectionReset
                                | std::io::ErrorKind::ConnectionAborted
                        ) => {}
                    other => panic!("client did not close the over-limit response: {other:?}"),
                }
            });

            let error = store_with_response_cap(HashMap::new(), true, 8)
                .http_request(
                    "GET".to_string(),
                    format!("http://{addr}/r"),
                    "{}".to_string(),
                    None,
                    Some(5000),
                )
                .expect_err("the second chunk crosses the response cap");
            assert!(
                error.contains("16 bytes exceeds limit of 8 bytes"),
                "{error}"
            );
            server.join().expect("upstream thread");
        }

        /// Parsed-query spellings: an upstream reads '+' as a space and
        /// decodes escapes in a raw-substituted query placeholder.
        #[test]
        fn encoded_spellings_cover_parsed_query_forms() {
            let spellings = super::super::encoded_spellings("pin+b64/x%41==");
            assert!(
                spellings.contains(&"pin b64/xA==".to_string()),
                "{spellings:?}"
            );
            let url_parser = super::super::encoded_spellings("P@ss word!");
            assert!(
                url_parser.contains(&"P@ss%20word!".to_string()),
                "{url_parser:?}"
            );
        }
    }

    mod bridge_origin_pins {
        use std::collections::HashMap;
        use std::io::{Read, Write};
        use std::net::TcpListener;
        use std::sync::Arc;

        use super::super::lunarwing::agent::channel_host::Host as _;
        use super::super::{WasmChannel, configured_bridge_origins, matches_bridge_origin};
        use crate::channels::wasm::runtime::{
            PreparedChannelModule, WasmChannelRuntime, WasmChannelRuntimeConfig,
        };
        use crate::channels::wasm::schema::ChannelCapabilitiesFile;
        use crate::pairing::PairingStore;
        use crate::tools::wasm::ResourceLimits;

        fn serve_ok() -> (u16, std::thread::JoinHandle<()>) {
            let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
            let port = listener.local_addr().expect("address").port();
            let server = std::thread::spawn(move || {
                let (mut stream, _) = listener.accept().expect("accept");
                let mut request = [0; 1024];
                let _ = stream.read(&mut request).expect("read request");
                stream
                    .write_all(
                        b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok",
                    )
                    .expect("write response");
            });
            (port, server)
        }

        fn channel_for(
            runtime: &Arc<WasmChannelRuntime>,
            manifest: &ChannelCapabilitiesFile,
        ) -> WasmChannel {
            let prepared = Arc::new(PreparedChannelModule {
                name: manifest.name.clone(),
                description: "bridge-origin test".to_string(),
                component: None,
                limits: ResourceLimits::default(),
            });
            WasmChannel::new(
                Arc::clone(runtime),
                prepared,
                manifest.to_capabilities(),
                "default",
                manifest.config_json(),
                Arc::new(PairingStore::new()),
                None,
            )
        }

        #[test]
        fn wi432_shipped_channel_defaults_reach_configured_loopback_bridges() {
            let manifests: &[(&str, &[(&str, &str)])] = &[
                (
                    include_str!("../../../channels-src/xmpp/xmpp.capabilities.json"),
                    &[("bridge_url", "/v1/messages")],
                ),
                (
                    include_str!("../../../channels-src/darkirc/darkirc.capabilities.json"),
                    &[("adapter_url", "/health")],
                ),
                (
                    include_str!("../../../channels-src/weechat/weechat.capabilities.json"),
                    &[
                        ("relay_url", "/api/version"),
                        ("ws_adapter_url", "/api/version"),
                    ],
                ),
                (
                    include_str!("../../../channels-src/multica/multica.capabilities.json"),
                    &[("multica_url", "/api/daemon/register")],
                ),
            ];
            let runtime = Arc::new(
                WasmChannelRuntime::new(WasmChannelRuntimeConfig::for_testing())
                    .expect("test runtime"),
            );

            for (manifest_json, endpoints) in manifests {
                let mut manifest = ChannelCapabilitiesFile::from_json(manifest_json)
                    .expect("shipped manifest parses");
                for (key, path) in *endpoints {
                    let configured = manifest
                        .config
                        .get(*key)
                        .and_then(serde_json::Value::as_str)
                        // Multica documents localhost:8080 but leaves its required
                        // setup value null in the manifest.
                        .unwrap_or("http://localhost:8080");
                    let parsed = url::Url::parse(configured).expect("default bridge URL");
                    let (port, server) = serve_ok();
                    let origin = format!(
                        "{}://{}:{}",
                        parsed.scheme(),
                        parsed.host_str().expect("default bridge host"),
                        port
                    );
                    manifest
                        .config
                        .insert((*key).to_string(), serde_json::Value::String(origin));
                    let channel = channel_for(&runtime, &manifest);
                    let mut store = WasmChannel::create_store(
                        &channel.runtime,
                        &channel.prepared,
                        &channel.capabilities,
                        HashMap::new(),
                        Vec::new(),
                        channel.pairing_store.clone(),
                        channel.allowed_bridge_origins.clone(),
                    )
                    .expect("store");
                    store.data_mut().allow_private_ips = false;
                    let bridge_url = manifest
                        .config
                        .get(*key)
                        .and_then(serde_json::Value::as_str)
                        .expect("inserted bridge URL");

                    let response = store
                        .data_mut()
                        .http_request(
                            "GET".to_string(),
                            format!("{bridge_url}{path}"),
                            "{}".to_string(),
                            None,
                            Some(5000),
                        )
                        .unwrap_or_else(|error| {
                            panic!(
                                "{} {key} must reach its configured bridge: {error}",
                                manifest.name
                            )
                        });
                    assert_eq!(response.status, 200);
                    server.join().expect("bridge server");
                }
            }
        }

        #[test]
        fn wi432_bridge_exemption_is_exact_and_loopback_only() {
            let origins = configured_bridge_origins(
                r#"{
                    "bridge_url":"http://127.0.0.1:8787/base",
                    "adapter_url":"http://10.0.0.5:6680",
                    "relay_url":"https://localhost:443"
                }"#,
            );
            assert_eq!(
                origins,
                vec![
                    "http://127.0.0.1:8787".to_string(),
                    "https://localhost".to_string(),
                ]
            );
            assert!(matches_bridge_origin(
                "http://127.0.0.1:8787/v1/messages?cursor=1",
                &origins
            ));
            assert!(matches_bridge_origin("https://localhost/v1", &origins));
            for denied in [
                "http://127.0.0.1:8788/v1/messages",
                "https://127.0.0.1:8787/v1/messages",
                "http://127.0.0.2:8787/v1/messages",
                "http://user@127.0.0.1:8787/v1/messages",
                "http://10.0.0.5:6680/health",
            ] {
                assert!(!matches_bridge_origin(denied, &origins), "{denied}");
            }
        }
    }
}
