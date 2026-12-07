//! WASM tool wrapper implementing the Tool trait.
//!
//! Uses wasmtime::component::bindgen! to generate typed bindings from the WIT
//! interface, ensuring all host functions are properly registered under the
//! correct `lunarwing:agent/host` namespace.
//!
//! Each execution creates a fresh instance (NEAR pattern) to ensure
//! isolation and deterministic behavior.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use async_trait::async_trait;
use secrecy::{ExposeSecret, SecretString};
use wasmtime::Store;
use wasmtime::component::{Linker, ResourceTable};
use wasmtime_wasi::{WasiCtx, WasiCtxBuilder, WasiCtxView, WasiView};

use crate::context::JobContext;
use crate::llm::recording::{HttpExchangeRequest, HttpExchangeResponse, HttpInterceptor};
use crate::safety::LeakDetector;
use crate::secrets::{DecryptedSecret, SecretsStore};
use crate::tools::tool::{Tool, ToolError, ToolOutput};
use crate::tools::wasm::capabilities::{Capabilities, EndpointPattern};
use crate::tools::wasm::credential_injector::{
    InjectedCredentials, host_matches_pattern, inject_credential,
};
use crate::tools::wasm::error::WasmError;
use crate::tools::wasm::host::{HostState, LogLevel};
#[cfg(test)]
use crate::tools::wasm::http_security::is_private_ip;
use crate::tools::wasm::http_security::{
    RedactionNeedle, collect_capped_response_body, enforce_response_size,
    private_http_targets_allowed, push_credential_needles, redact_cross_field_echoes,
    redact_text_with_needles, replace_all_bytes, sort_redaction_needles, vet_http_target,
};
use crate::tools::wasm::limits::{ResourceLimits, WasmResourceLimiter};
use crate::tools::wasm::runtime::{EPOCH_TICK_INTERVAL, PreparedModule, WasmToolRuntime};

// Generate component model bindings from the WIT file.
//
// This creates:
// - `lunarwing::agent::host::Host` trait + `add_to_linker()` for the import interface
// - `SandboxedTool` struct with `instantiate()` for the world
// - `exports::lunarwing::agent::tool::*` types for the export interface
wasmtime::component::bindgen!({
    path: "wit/tool.wit",
    world: "sandboxed-tool",
    with: {},
});

// Alias the export interface types for convenience.
use crate::cli::oauth_defaults;
use exports::lunarwing::agent::tool as wit_tool;

/// Configuration needed to refresh an expired OAuth access token.
///
/// Extracted at tool load time from the capabilities file's `auth.oauth` section.
/// Passed into `resolve_host_credentials()` so it can transparently refresh
/// tokens before WASM execution.
#[derive(Debug, Clone)]
pub struct OAuthRefreshConfig {
    /// OAuth token exchange URL (e.g., "https://oauth2.googleapis.com/token").
    pub token_url: String,
    /// OAuth client_id.
    pub client_id: String,
    /// OAuth client_secret (optional, some providers use PKCE without a secret).
    pub client_secret: Option<String>,
    /// Hosted OAuth proxy base URL (e.g., "http://host.docker.internal:8080").
    pub exchange_proxy_url: Option<String>,
    /// Gateway auth token for authenticating with the hosted OAuth proxy.
    pub gateway_token: Option<String>,
    /// Secret name of the access token (e.g., "google_oauth_token").
    /// The refresh token lives at `{secret_name}_refresh_token`.
    pub secret_name: String,
    /// Provider hint stored alongside the refreshed secret.
    pub provider: Option<String>,
}

/// Pre-resolved credential for host-based injection.
///
/// Built before each WASM execution by decrypting secrets from the store.
/// Applied per-request by matching the URL host against `host_patterns`.
/// WASM tools never see the raw secret values.
struct ResolvedHostCredential {
    /// Host patterns this credential applies to (e.g., "www.googleapis.com").
    host_patterns: Vec<String>,
    /// Headers to add to matching requests (e.g., "Authorization: Bearer ...").
    headers: HashMap<String, String>,
    /// Query parameters to add to matching requests.
    query_params: HashMap<String, String>,
    /// Raw secret value for redaction in error messages.
    secret_value: String,
    /// Optional exact URL prefix. Used for host-managed local credentials that
    /// must not be sent to another service on the same host.
    url_prefix: Option<String>,
}

#[derive(Clone)]
struct ScopedServiceTarget {
    host: String,
    endpoint_prefix: String,
}

fn is_local_service_url(url: &url::Url) -> bool {
    match url.host() {
        Some(url::Host::Domain(domain)) => {
            domain.eq_ignore_ascii_case("localhost")
                || domain.eq_ignore_ascii_case("host.containers.internal")
        }
        Some(url::Host::Ipv4(address)) => address.is_loopback(),
        Some(url::Host::Ipv6(address)) => address.is_loopback(),
        None => false,
    }
}

fn scoped_service_target(service_url: &str) -> Option<ScopedServiceTarget> {
    let url = url::Url::parse(service_url).ok()?;
    if !url.username().is_empty()
        || url.password().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
        || url.path() != "/"
    {
        return None;
    }
    if url.scheme() != "https" && !(url.scheme() == "http" && is_local_service_url(&url)) {
        return None;
    }

    Some(ScopedServiceTarget {
        host: extract_host_from_url(service_url)?,
        endpoint_prefix: format!("{}/v1/", url.origin().ascii_serialization()),
    })
}

fn scope_vision_http_capability(
    capabilities: &mut Capabilities,
    service_url: &str,
) -> Option<ScopedServiceTarget> {
    let target = match scoped_service_target(service_url) {
        Some(target) => target,
        None => {
            if let Some(http) = capabilities.http.as_mut() {
                http.allowlist.clear();
            }
            tracing::warn!("invalid VISION_SERVICE_URL; denying vision tool HTTP egress");
            return None;
        }
    };
    let http = capabilities.http.as_mut()?;
    http.allowlist = vec![
        EndpointPattern::host(target.host.clone())
            .with_path_prefix("/v1/")
            .with_methods(vec!["POST".to_string()]),
    ];
    Some(target)
}

/// Host-owned Bearer credential scoped to one configured service origin.
#[derive(Clone)]
struct ScopedBearerCredential {
    target: ScopedServiceTarget,
    token: SecretString,
}

impl ScopedBearerCredential {
    fn new(service_url: &str, token: SecretString) -> Option<Self> {
        if token.expose_secret().is_empty() {
            return None;
        }
        Some(Self {
            target: scoped_service_target(service_url)?,
            token,
        })
    }

    fn resolve(&self) -> ResolvedHostCredential {
        let token = self.token.expose_secret();
        ResolvedHostCredential {
            host_patterns: vec![self.target.host.clone()],
            headers: HashMap::from([("Authorization".to_string(), format!("Bearer {token}"))]),
            query_params: HashMap::new(),
            secret_value: token.to_string(),
            url_prefix: Some(self.target.endpoint_prefix.clone()),
        }
    }
}

fn url_matches_scoped_prefix(request_url: &str, allowed_prefix: &str) -> bool {
    let (Ok(request), Ok(allowed)) = (
        url::Url::parse(request_url),
        url::Url::parse(allowed_prefix),
    ) else {
        return false;
    };
    request.origin() == allowed.origin() && request.path().starts_with(allowed.path())
}

fn enforce_scoped_http_target(
    request_url: &str,
    allowed_prefix: Option<&str>,
) -> Result<(), String> {
    if allowed_prefix.is_none_or(|prefix| url_matches_scoped_prefix(request_url, prefix)) {
        Ok(())
    } else {
        Err("HTTP request does not match the host-configured service origin".to_string())
    }
}

const GITLAB_CONFIG_PATH: &str = "config/gitlab.json";

/// Workspace config the host may also provision on disk under
/// `<base_dir>/workspace/`.
///
/// mt-admin's `write_tenant_gotify_config` writes `config/gotify.json` there
/// and `configure_gotify_capabilities` rewrites the tool's HTTP allowlist and
/// credential host pattern from the same file. The workspace store only
/// receives `.md` templates at startup, so without this fallback the guest's
/// `workspace_read("config/gotify.json")` never sees the operator's URL: the
/// tool falls back to its compiled-in host while the capability allowlist
/// names the custom host, and notifications fail (WI#817).
const GOTIFY_CONFIG_PATH: &str = "config/gotify.json";

/// Upper bound for host-provisioned config files merged into a preload.
/// The real files are a few hundred bytes; the cap keeps a tenant-writable
/// tree from feeding the guest unbounded input.
const MAX_HOST_PROVISIONED_CONFIG_BYTES: u64 = 64 * 1024;

/// Relative path, if any, that `tool_name` should have merged from
/// `<base_dir>/workspace/` into its preloaded workspace reader.
fn host_provisioned_workspace_config(tool_name: &str, prefixes: &[String]) -> Option<&'static str> {
    let path = match tool_name {
        "gotify" | "gotify-tool" => GOTIFY_CONFIG_PATH,
        _ => return None,
    };
    // An empty prefix list grants the whole workspace, mirroring
    // `HostState::workspace_read`.
    let allowed = prefixes.is_empty()
        || prefixes
            .iter()
            .any(|prefix| path.starts_with(prefix.as_str()));
    allowed.then_some(path)
}

/// Read a host-provisioned workspace config from `<base_dir>/workspace/<path>`.
///
/// Refuses symlinks (the tree is tenant-writable) and files over
/// [`MAX_HOST_PROVISIONED_CONFIG_BYTES`]. A failed read yields `None` so the
/// caller keeps whatever it already loaded.
fn read_host_provisioned_workspace_config(
    base_dir: &std::path::Path,
    path: &str,
) -> Option<String> {
    let file_path = base_dir.join("workspace").join(path);
    let metadata = std::fs::symlink_metadata(&file_path).ok()?;
    if !metadata.is_file() || metadata.len() > MAX_HOST_PROVISIONED_CONFIG_BYTES {
        return None;
    }
    std::fs::read_to_string(&file_path).ok()
}

/// Workspace reader backed by pre-loaded data.
///
/// Loaded asynchronously before WASM execution so the sync host function
/// can read without blocking on async I/O.
struct PreloadedWorkspaceReader {
    data: HashMap<String, String>,
}

impl crate::tools::wasm::WorkspaceReader for PreloadedWorkspaceReader {
    fn read(&self, path: &str) -> Option<String> {
        self.data.get(path).cloned()
    }
}

fn uses_direct_gitlab_config_preload(tool_name: &str, prefixes: &[String]) -> bool {
    matches!(tool_name, "gitlab" | "gitlab-tool")
        && matches!(prefixes, [path] if path == GITLAB_CONFIG_PATH)
}

/// Pre-load workspace documents matching the given prefixes into a sync reader.
///
/// `base_dir` is the daemon's [`crate::bootstrap::lunarwing_base_dir`], passed
/// in so tests can point the host-provisioned merge at a fixture tree.
async fn preload_workspace_reader(
    workspace: &crate::workspace::Workspace,
    tool_name: &str,
    prefixes: &[String],
    base_dir: &std::path::Path,
) -> PreloadedWorkspaceReader {
    let mut data = HashMap::new();

    // GitLab reads one exact config file. Other grants retain prefix semantics.
    let matching = if uses_direct_gitlab_config_preload(tool_name, prefixes) {
        vec![GITLAB_CONFIG_PATH.to_string()]
    } else {
        let paths = match workspace.list_all().await {
            Ok(paths) => paths,
            Err(e) => {
                tracing::debug!("Failed to list workspace for WASM pre-load: {e}");
                return PreloadedWorkspaceReader { data };
            }
        };

        if prefixes.is_empty() {
            paths
        } else {
            paths
                .into_iter()
                .filter(|path| prefixes.iter().any(|prefix| path.starts_with(prefix)))
                .collect()
        }
    };

    for path in matching {
        match workspace.read(&path).await {
            Ok(doc) => {
                data.insert(path, doc.content);
            }
            Err(e) => {
                tracing::debug!(path = %path, "Failed to pre-load workspace doc for WASM: {e}");
            }
        }
    }

    // Operator-provisioned config wins over the store copy (WI#817): mt-admin
    // derives the capability allowlist from this exact file, so the effective
    // URL and the allowlist can never name different hosts.
    if let Some(path) = host_provisioned_workspace_config(tool_name, prefixes)
        && let Some(content) = read_host_provisioned_workspace_config(base_dir, path)
    {
        data.insert(path.to_string(), content);
    }

    if !data.is_empty() {
        tracing::debug!(
            count = data.len(),
            "Pre-loaded workspace documents for WASM tool"
        );
    }

    PreloadedWorkspaceReader { data }
}

/// Store data for WASM tool execution.
///
/// Contains the resource limiter, host state, WASI context, and injected
/// credentials. Fresh instance created per execution (NEAR pattern).
struct StoreData {
    limiter: WasmResourceLimiter,
    host_state: HostState,
    wasi: WasiCtx,
    table: ResourceTable,
    /// Injected credentials for URL/header placeholder substitution.
    /// Keys are placeholder names like "XMPP_PASSWORD".
    credentials: HashMap<String, String>,
    /// Pre-resolved credentials for automatic host-based injection.
    /// Applied by matching URL host against each credential's host_patterns.
    host_credentials: Vec<ResolvedHostCredential>,
    /// Exact host-configured origin/path scope for built-in service clients.
    scoped_http_prefix: Option<String>,
    /// Explicit WASM HTTP opt-in, independent of the daemon's network setting.
    allow_private_ips: bool,
    /// Dedicated tokio runtime for HTTP requests, lazily initialized.
    /// Reused across multiple `http_request` calls within one execution.
    http_runtime: Option<tokio::runtime::Runtime>,
    /// Optional HTTP interceptor for testing — returns canned responses
    /// instead of making real requests when set.
    http_interceptor: Option<Arc<dyn HttpInterceptor>>,
    /// Shared SSH bridge slot for the `ssh_exec` host function (Option 3).
    /// Empty until the daemon populates it at startup (after the bridge is built),
    /// so tools created before the bridge still see it at run time.
    ssh_bridge: Arc<std::sync::OnceLock<Arc<tokio::sync::RwLock<crate::bridge::ssh::SSHBridge>>>>,
    /// Whether the most recent `http_request_inner` exchange had a credential
    /// injected (placeholder substitution or host-credential match). Read by
    /// [`StoreData::redact_http_outcome_for_guest`] to scope the
    /// compressed-response refusal to credential-injected exchanges (WI#395
    /// run-114 HJ-1); ordinary guests may still ask for and receive an
    /// encoding they decode themselves.
    last_http_exchange_had_credentials: bool,
}

impl StoreData {
    fn new(
        memory_limit: u64,
        capabilities: Capabilities,
        credentials: HashMap<String, String>,
        host_credentials: Vec<ResolvedHostCredential>,
    ) -> Self {
        // Minimal WASI context: no filesystem, no env vars (security)
        let wasi = WasiCtxBuilder::new().build();

        Self {
            limiter: WasmResourceLimiter::new(memory_limit),
            host_state: HostState::new(capabilities),
            wasi,
            table: ResourceTable::new(),
            credentials,
            host_credentials,
            scoped_http_prefix: None,
            allow_private_ips: private_http_targets_allowed(),
            http_runtime: None,
            http_interceptor: None,
            ssh_bridge: Arc::new(std::sync::OnceLock::new()),
            last_http_exchange_had_credentials: false,
        }
    }

    /// Inject credentials into a string by replacing placeholders.
    ///
    /// Replaces patterns like `{GOOGLE_ACCESS_TOKEN}` with actual values.
    /// WASM tools reference credentials by placeholder, never seeing real values.
    fn inject_credentials(&self, input: &str, context: &str) -> String {
        let mut result = input.to_string();

        for (name, value) in &self.credentials {
            let placeholder = format!("{{{}}}", name);
            if result.contains(&placeholder) {
                tracing::debug!(
                    placeholder = %placeholder,
                    context = %context,
                    "Replacing credential placeholder in tool request"
                );
                result = result.replace(&placeholder, value);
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

    /// Inject pre-resolved host credentials into the request.
    ///
    /// Matches the URL host against each resolved credential's host_patterns.
    /// Matching credentials have their headers merged and query params
    /// appended. Returns whether any credential was applied (WI#395
    /// run-114 HJ-1: credential-injected exchanges force identity
    /// encoding).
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
            if cred
                .url_prefix
                .as_ref()
                .is_some_and(|prefix| !url_matches_scoped_prefix(url, prefix))
            {
                continue;
            }

            // Merge injected headers (host credentials take precedence)
            for (key, value) in &cred.headers {
                headers.insert(key.clone(), value.clone());
            }
            applied = true;

            // Append query parameters to URL (insert before fragment if present)
            if !cred.query_params.is_empty() {
                let (base, fragment) = match url.find('#') {
                    Some(i) => (url[..i].to_string(), Some(url[i..].to_string())),
                    None => (url.clone(), None),
                };
                *url = base;

                let separator = if url.contains('?') { '&' } else { '?' };
                for (i, (name, value)) in cred.query_params.iter().enumerate() {
                    if i == 0 {
                        url.push(separator);
                    } else {
                        url.push('&');
                    }
                    url.push_str(&urlencoding::encode(name));
                    url.push('=');
                    url.push_str(&urlencoding::encode(value));
                }

                if let Some(frag) = fragment {
                    url.push_str(&frag);
                }
            }
        }
        applied
    }

    /// Apply the guest-facing redaction to one HTTP exchange outcome (WI#395).
    ///
    /// Called once at the trait boundary so early validator errors — which run
    /// on the injected URL and can quote injected values in deny reasons
    /// (GN-6), response headers — which can echo the urlencoded query-param
    /// credential through a redirect `Location` (GN-7) — and response
    /// bodies — which echo the redirect target URL on common 3xx edges
    /// (run-111 HA-3) — are covered alongside send errors. Headers are
    /// redacted per field before serialization so JSON-escaping cannot hide
    /// a secret containing `"` or `\` (run-111 HA-8).
    ///
    /// A credential-injected exchange additionally refuses a
    /// content- or transfer-encoded response body (run-114 HJ-1, run-120 HQ-2).
    /// The reqwest build has no decompression features, so it reaches the
    /// byte-level scrub as opaque bytes the scrub cannot inspect — and the
    /// guest, which chose `Accept-Encoding`, could decode an echo itself.
    /// The wrapper forces `accept-encoding: identity` and removes `TE` on
    /// those requests. Non-identity content codings are refused, and a
    /// transfer coding is refused unless it is exactly the single `chunked`
    /// layer hyper removes (WI#430) — trailing empty elements/fields and
    /// repeated `chunked` can leave framing that hides a split echo from the
    /// byte scrub. The refusal lives here so the interceptor test path pins
    /// it end to end.
    fn redact_http_outcome_for_guest(
        &self,
        outcome: Result<lunarwing::agent::host::HttpResponse, String>,
    ) -> Result<lunarwing::agent::host::HttpResponse, String> {
        match outcome {
            Ok(mut resp) => {
                if self.last_http_exchange_had_credentials
                    && !resp.body.is_empty()
                    && guest_body_encoding_is_opaque(&resp.headers_json)
                {
                    tracing::warn!(
                        "WASM http_request: refused encoded response body that cannot be scrubbed for echoed credentials"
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

    /// Unredacted HTTP exchange implementation; the trait method applies
    /// [`StoreData::redact_http_outcome_for_guest`] over the outcome.
    fn http_request_inner(
        &mut self,
        method: String,
        url: String,
        headers_json: String,
        body: Option<Vec<u8>>,
        timeout_ms: Option<u32>,
    ) -> Result<lunarwing::agent::host::HttpResponse, String> {
        // Inject credentials into URL (e.g., replace {XMPP_PASSWORD})
        let injected_url = self.inject_credentials(&url, "url");
        let url_placeholder_injected = injected_url != *url;
        self.last_http_exchange_had_credentials = url_placeholder_injected;
        enforce_scoped_http_target(&injected_url, self.scoped_http_prefix.as_deref())?;

        // Check HTTP allowlist
        self.host_state
            .check_http_allowed(&injected_url, &method)
            .map_err(|e| format!("HTTP not allowed: {}", e))?;

        // Record for rate limiting
        self.host_state
            .record_http_request()
            .map_err(|e| format!("Rate limit exceeded: {}", e))?;

        // Parse headers and inject credentials into header values
        let raw_headers: HashMap<String, String> =
            serde_json::from_str(&headers_json).unwrap_or_default();

        // Leak scan runs on WASM-provided values BEFORE host credential injection.
        // This prevents false positives where the host-injected Bearer token
        // (e.g., xoxb- API token) triggers the leak detector — WASM never saw
        // the real value, so scanning the pre-injection state is correct.
        // Inline the scan to avoid allocating a Vec of cloned headers.
        let leak_detector = LeakDetector::new();
        leak_detector
            .scan_and_clean(&injected_url)
            .map_err(|e| format!("Potential secret leak in URL blocked: {}", e))?;
        for (name, value) in &raw_headers {
            leak_detector.scan_and_clean(value).map_err(|e| {
                format!("Potential secret leak in header '{}' blocked: {}", name, e)
            })?;
        }
        if let Some(body_bytes) = body.as_deref() {
            let body_str = String::from_utf8_lossy(body_bytes);
            leak_detector
                .scan_and_clean(&body_str)
                .map_err(|e| format!("Potential secret leak in body blocked: {}", e))?;
        }

        let mut header_placeholder_injected = false;
        let mut headers: HashMap<String, String> = raw_headers
            .into_iter()
            .map(|(k, v)| {
                let injected = self.inject_credentials(&v, &format!("header:{}", k));
                header_placeholder_injected |= injected != v;
                (k, injected)
            })
            .collect();
        self.last_http_exchange_had_credentials |= header_placeholder_injected;

        let mut url = injected_url;

        // Inject pre-resolved host credentials (Bearer tokens, API keys, etc.)
        // based on the request's target host.
        if let Some(host) = extract_host_from_url(&url) {
            self.last_http_exchange_had_credentials |=
                self.inject_host_credentials(&host, &mut headers, &mut url);
        }

        // WI#395 (run-114 HJ-1): a compressed response body reaches the
        // byte-level scrub as opaque bytes this build cannot decompress,
        // and the guest — which chose `Accept-Encoding` — could decode an
        // echo itself. Credential-injected exchanges therefore ask for
        // identity only, replacing every guest spelling of the header
        // (a naive insert would leave both spellings and reqwest sends
        // both). Also remove TE offers of transfer compression (HQ-2).
        // Ordinary requests keep the guest's values. Non-empty opaque
        // answers are refused in `redact_http_outcome_for_guest`.
        if self.last_http_exchange_had_credentials {
            headers.retain(|k, _| {
                !k.eq_ignore_ascii_case("accept-encoding") && !k.eq_ignore_ascii_case("te")
            });
            headers.insert("accept-encoding".to_string(), "identity".to_string());
        }
        let bypass_proxy = url::Url::parse(&url).is_ok_and(|parsed| {
            is_local_service_url(&parsed)
                && self.host_credentials.iter().any(|credential| {
                    credential
                        .url_prefix
                        .as_ref()
                        .is_some_and(|prefix| url_matches_scoped_prefix(&url, prefix))
                })
        });

        // Get the max response size from capabilities (default 10MB).
        let max_response_bytes = self
            .host_state
            .capabilities()
            .http
            .as_ref()
            .map(|h| h.max_response_bytes)
            .unwrap_or(10 * 1024 * 1024);

        // Only local host-scoped sidecars are exempt, tied to their exact
        // configured origin and /v1/ path above. Other private targets require
        // the WASM-specific opt-in, never the daemon's general network setting.
        let host_scoped_service = self.scoped_http_prefix.as_deref().is_some_and(|prefix| {
            url_matches_scoped_prefix(&url, prefix)
                && url::Url::parse(prefix).is_ok_and(|parsed| is_local_service_url(&parsed))
        });
        let vetted_target = if !host_scoped_service && !self.allow_private_ips {
            Some(vet_http_target(&url)?)
        } else {
            None
        };

        // Make HTTP request using a dedicated single-threaded runtime.
        // We're inside spawn_blocking, so we can't rely on the main runtime's
        // I/O driver (it may be busy with WASM compilation or other startup work).
        // A dedicated runtime gives us our own I/O driver and avoids contention.
        // The runtime is lazily created and reused across calls within one execution.
        if self.http_runtime.is_none() {
            self.http_runtime = Some(
                tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .map_err(|e| format!("Failed to create HTTP runtime: {e}"))?,
            );
        }
        let rt = self.http_runtime.as_ref().expect("just initialized"); // safety: is_none branch above guarantees Some

        // If an HTTP interceptor is set (testing), short-circuit with a canned response.
        if let Some(interceptor) = &self.http_interceptor {
            let interceptor = Arc::clone(interceptor);
            let intercept_url = url.clone();
            let intercept_method = method.clone();
            let mut intercept_headers: Vec<(String, String)> = headers
                .iter()
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect();
            intercept_headers.sort_by(|a, b| a.0.cmp(&b.0));
            let intercept_body = body
                .as_ref()
                .map(|b| String::from_utf8_lossy(b).to_string());
            let intercepted = rt.block_on(async {
                let req = HttpExchangeRequest {
                    method: intercept_method,
                    url: intercept_url,
                    headers: intercept_headers,
                    body: intercept_body,
                };
                interceptor.before_request(&req).await
            });
            if let Some(resp) = intercepted {
                let resp_body = resp.body.into_bytes();
                enforce_response_size(resp_body.len() as u64, max_response_bytes)?;
                let mut resp_headers = HashMap::new();
                for (name, value) in &resp.headers {
                    append_guest_response_header(&mut resp_headers, name, value);
                }
                let resp_headers_json =
                    serde_json::to_string(&resp_headers).unwrap_or_else(|_| "{}".to_string());
                return Ok(lunarwing::agent::host::HttpResponse {
                    status: resp.status,
                    headers_json: resp_headers_json,
                    body: resp_body,
                });
            }
        }

        // Capture request metadata before headers/body are consumed by the reqwest
        // builder. Used for after_response callback when a recording interceptor is set.
        let interceptor_req = self.http_interceptor.as_ref().map(|_| HttpExchangeRequest {
            method: method.clone(),
            url: url.clone(),
            headers: headers
                .iter()
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect(),
            body: body
                .as_ref()
                .map(|b| String::from_utf8_lossy(b).to_string()),
        });

        let result = rt.block_on(async {
            let client_builder = crate::net::tls_kex::observed_client_builder()
                .connect_timeout(Duration::from_secs(10))
                .redirect(reqwest::redirect::Policy::none());
            let client_builder = match &vetted_target {
                Some(target) => target.pin_client(client_builder),
                None => client_builder,
            };
            let client_builder = if bypass_proxy {
                client_builder.no_proxy()
            } else {
                client_builder
            };
            let client = client_builder
                .build()
                .map_err(|e| format!("Failed to build HTTP client: {e}"))?;

            let mut request = match method.to_uppercase().as_str() {
                "GET" => client.get(&url),
                "POST" => client.post(&url),
                "PUT" => client.put(&url),
                "DELETE" => client.delete(&url),
                "PATCH" => client.patch(&url),
                "HEAD" => client.head(&url),
                _ => return Err(format!("Unsupported HTTP method: {}", method)),
            };

            for (key, value) in headers {
                request = request.header(&key, &value);
            }

            if let Some(body_bytes) = body {
                request = request.body(body_bytes);
            }

            // Caller-specified timeout (default 30s, max 5min)
            let timeout_ms = timeout_ms.unwrap_or(30_000).min(300_000) as u64;
            let timeout = Duration::from_millis(timeout_ms);
            let response = crate::net::tls_kex::send_observed(request.timeout(timeout))
                .await
                .map_err(format_send_error)?;

            collect_guest_http_response(response, max_response_bytes, &leak_detector).await
        });

        // Notify the interceptor about the completed response (recording mode).
        // RecordingHttpInterceptor returns None from before_request and captures
        // exchanges via after_response, so this path is exercised during trace recording.
        if let (Some(interceptor), Some(req), Ok(resp)) =
            (&self.http_interceptor, &interceptor_req, &result)
        {
            let interceptor = Arc::clone(interceptor);

            // Redact credentials from request before passing to the interceptor
            // to prevent credential leakage into recorded traces.
            let mut redacted_req = req.clone();
            redacted_req.url = self.redact_credentials(&redacted_req.url);
            redacted_req.headers = redacted_req
                .headers
                .into_iter()
                .map(|(k, v)| (k, self.redact_credentials(&v)))
                .collect();
            redacted_req.body = redacted_req.body.map(|b| self.redact_credentials(&b));

            let resp_headers: Vec<(String, String)> =
                serde_json::from_str::<HashMap<String, String>>(&resp.headers_json)
                    .unwrap_or_default()
                    .into_iter()
                    .collect();
            let resp_body = String::from_utf8_lossy(&resp.body).to_string();

            // Redact credentials from response as well
            let redacted_headers: Vec<(String, String)> = resp_headers
                .into_iter()
                .map(|(k, v)| (k, self.redact_credentials(&v)))
                .collect();
            let redacted_body = self.redact_credentials(&resp_body);

            let exchange_resp = HttpExchangeResponse {
                status: resp.status,
                headers: redacted_headers,
                body: redacted_body,
            };
            rt.block_on(async {
                interceptor
                    .after_response(&redacted_req, &exchange_resp)
                    .await;
            });
        }

        // Redact credentials from error messages before returning to WASM
        // Redaction happens once, at the trait boundary
        // (redact_http_outcome_for_guest), so early validator errors and
        // the response headers are covered too.
        result
    }
}

// Provide WASI context for the WASM component.
// Required because tools are compiled with wasm32-wasip2 target.
impl WasiView for StoreData {
    fn ctx(&mut self) -> WasiCtxView<'_> {
        WasiCtxView {
            ctx: &mut self.wasi,
            table: &mut self.table,
        }
    }
}

/// Shared live-response handling, also exercised by the loopback HTTP tests.
async fn collect_guest_http_response(
    response: reqwest::Response,
    max_response_bytes: usize,
    leak_detector: &LeakDetector,
) -> Result<lunarwing::agent::host::HttpResponse, String> {
    let status = response.status().as_u16();
    let response_headers = guest_response_headers(response.headers());
    let headers_json = serde_json::to_string(&response_headers).unwrap_or_default();

    // Stream body so absent or inaccurate Content-Length cannot bypass the cap.
    let content_length = response.content_length();
    let body =
        collect_capped_response_body(response.bytes_stream(), content_length, max_response_bytes)
            .await?;

    // Leak detection on response body
    if let Ok(body_str) = std::str::from_utf8(&body) {
        leak_detector
            .scan_and_clean(body_str)
            .map_err(|e| format!("Potential secret leak in response: {}", e))?;
    }

    Ok(lunarwing::agent::host::HttpResponse {
        status,
        headers_json,
        body,
    })
}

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

/// Preserve every list-valued response field in the guest's string-map ABI.
/// Set-Cookie cannot be comma-joined; keep its existing last-value behavior.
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

/// HQ-1/HQ-2: duplicate coding fields must survive collection, and unreadable
/// coding values must remain opaque instead of disappearing before the check.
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

/// True when response headers are unreadable or declare an opaque body coding.
/// Content-Encoding allows only identity; Transfer-Encoding passes only when
/// hyper actually removes the chunk framing (see
/// [`transfer_coding_keeps_framing`]). Both field names and coding names are
/// case-insensitive, and every comma-separated token is checked. The guest
/// string-map ABI comma-joins duplicate fields in header order, which keeps
/// the last-token information hyper's rule depends on.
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
/// element of the last `Transfer-Encoding` field is `chunked`
/// (`hyper::headers::transfer_encoding_is_chunked`). Anything else leaves
/// chunk framing — or a coding — in the body, which can split an echoed
/// credential past the byte-level scrub (WI#430; proxy IV-1 parity).
///
/// `guest_response_headers` joins duplicate fields with `", "` in header
/// order, so this rule over the joined value matches hyper: `chunked,`
/// (trailing empty element) and a `chunked` field followed by an empty field
/// both leave the last element empty, while `,chunked` and an empty field
/// followed by `chunked` still end in the single `chunked` token hyper
/// de-chunks. Repeated `chunked` tokens count as more than one layer.
fn transfer_coding_keeps_framing(value: &str) -> bool {
    let tokens: Vec<&str> = value.split(',').map(str::trim).collect();
    let non_empty = tokens.iter().filter(|token| !token.is_empty()).count();
    let last_is_chunked = tokens
        .last()
        .is_some_and(|token| token.eq_ignore_ascii_case("chunked"));
    !(non_empty == 1 && last_is_chunked)
}

/// Format a reqwest send error without exposing the request URL.
///
/// reqwest's Display appends the full URL (`... for url (...)`); for a
/// query-param credential injection that URL carries the encoded secret, so
/// it is stripped before walking the error chain (WI#395).
/// [`StoreData::redact_credentials`] remains a second layer over whatever
/// text is produced.
fn format_send_error(e: reqwest::Error) -> String {
    let e = e.without_url();
    let mut chain = format!("HTTP request failed: {e}");
    let mut source = std::error::Error::source(&e);
    while let Some(cause) = source {
        chain.push_str(&format!(" -> {cause}"));
        source = cause.source();
    }
    chain
}

// Implement the generated Host trait from bindgen.
//
// This registers all 6 host functions under the `lunarwing:agent/host` namespace:
// log, now-millis, workspace-read, http-request, secret-exists, tool-invoke
impl lunarwing::agent::host::Host for StoreData {
    fn log(&mut self, level: lunarwing::agent::host::LogLevel, message: String) {
        let log_level = match level {
            lunarwing::agent::host::LogLevel::Trace => LogLevel::Trace,
            lunarwing::agent::host::LogLevel::Debug => LogLevel::Debug,
            lunarwing::agent::host::LogLevel::Info => LogLevel::Info,
            lunarwing::agent::host::LogLevel::Warn => LogLevel::Warn,
            lunarwing::agent::host::LogLevel::Error => LogLevel::Error,
        };
        let _ = self.host_state.log(log_level, message);
    }

    fn now_millis(&mut self) -> u64 {
        self.host_state.now_millis()
    }

    fn workspace_read(&mut self, path: String) -> Option<String> {
        self.host_state.workspace_read(&path).ok().flatten()
    }

    fn http_request(
        &mut self,
        method: String,
        url: String,
        headers_json: String,
        body: Option<Vec<u8>>,
        timeout_ms: Option<u32>,
    ) -> Result<lunarwing::agent::host::HttpResponse, String> {
        // WI#395: single redaction point for everything the guest sees. Early
        // validator errors run on the injected URL and can echo injected
        // values in deny reasons (GN-6); response headers can echo the
        // urlencoded query-param credential via a redirect `Location` (GN-7).
        let outcome = self.http_request_inner(method, url, headers_json, body, timeout_ms);
        self.redact_http_outcome_for_guest(outcome)
    }

    fn tool_invoke(&mut self, alias: String, _params_json: String) -> Result<String, String> {
        // Validate capability and resolve alias
        let _real_name = self.host_state.check_tool_invoke_allowed(&alias)?;
        self.host_state.record_tool_invoke()?;

        // Tool invocation requires async context and access to the tool registry,
        // which aren't available inside a synchronous WASM callback.
        Err("Tool invocation from WASM tools is not yet supported".to_string())
    }

    fn secret_exists(&mut self, name: String) -> bool {
        self.host_state.secret_exists(&name)
    }

    /// Run a command on a preconfigured SSH host (Option 3). The heavy lifting
    /// (russh client, key decode, host-key verification) is done host-side by
    /// reusing the built-in SSH client; the guest never sees key material.
    fn ssh_exec(
        &mut self,
        host: String,
        command: String,
    ) -> Result<lunarwing::agent::host::SshResponse, String> {
        // Capability gate: the tool must have been granted the ssh capability
        // with this host in its allowlist (defense-in-depth on top of the
        // [[ssh.hosts]] map, which is itself the hard egress allowlist).
        self.host_state.check_ssh_allowed(&host)?;

        // The bridge slot is populated by the daemon at startup. Empty => SSH
        // is not configured / the bridge was never built.
        let bridge = self
            .ssh_bridge
            .get()
            .cloned()
            .ok_or_else(|| "SSH is not available (no SSH bridge configured)".to_string())?;

        // We're inside spawn_blocking; build a dedicated current-thread runtime
        // to drive the async russh client (identical pattern to http_request).
        if self.http_runtime.is_none() {
            self.http_runtime = Some(
                tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .map_err(|e| format!("Failed to create SSH runtime: {e}"))?,
            );
        }
        let rt = self.http_runtime.as_ref().expect("just initialized");

        let cmd_result = rt.block_on(async {
            // Resolve host cfg + creds + verifier under a brief read guard, then
            // drop it before the session (mirrors the built-in ssh tool).
            let (host_cfg, creds, verifier) = {
                let guard = bridge.read().await;
                let host_cfg = guard
                    .get_host_config(&host)
                    .await
                    .map_err(|e| format!("unknown SSH host '{host}': {e}"))?;
                let creds = guard
                    .load_key(&host)
                    .await
                    .map_err(|e| e.to_string())?
                    .ok_or_else(|| format!("no SSH key stored for host '{host}'"))?;
                let verifier = guard.host_key_verifier();
                (host_cfg, creds, verifier)
            };

            // The current RSA path would use legacy ssh-rsa (SHA-1), rejected
            // by modern servers. Fail fast (mirrors the built-in ssh tool).
            if host_cfg.key_type == crate::bridge::ssh::SSHKeyType::Rsa {
                return Err("RSA keys are not supported (use Ed25519 or ECDSA)".to_string());
            }

            crate::bridge::ssh_client::connect_and_exec(&host_cfg, &creds, verifier, &command)
                .await
                .map_err(|e| e.to_string())
        });

        // Redact any injected credentials from an error before it reaches WASM.
        let cmd_result = cmd_result.map_err(|e| self.redact_credentials(&e))?;

        // Leak-scan untrusted remote output before it crosses back into WASM.
        let leak_detector = LeakDetector::new();
        if let Ok(s) = std::str::from_utf8(&cmd_result.stdout) {
            leak_detector
                .scan_and_clean(s)
                .map_err(|e| format!("Potential secret leak in ssh stdout blocked: {e}"))?;
        }
        if let Ok(s) = std::str::from_utf8(&cmd_result.stderr) {
            leak_detector
                .scan_and_clean(s)
                .map_err(|e| format!("Potential secret leak in ssh stderr blocked: {e}"))?;
        }

        Ok(lunarwing::agent::host::SshResponse {
            exit_code: cmd_result.exit_code,
            stdout: cmd_result.stdout,
            stderr: cmd_result.stderr,
            truncated: cmd_result.truncated,
        })
    }
}

/// A Tool implementation backed by a WASM component.
///
/// Each call to `execute` creates a fresh instance for isolation.
pub struct WasmToolWrapper {
    /// Runtime for engine access.
    runtime: Arc<WasmToolRuntime>,
    /// Prepared module with compiled component.
    prepared: Arc<PreparedModule>,
    /// Capabilities to grant to this tool.
    capabilities: Capabilities,
    /// Cached description (from PreparedModule or override).
    /// Stored without any tool_info hints — hints are composed at display time.
    description: String,
    /// Compact and discovery schemas for this tool.
    schemas: WasmToolSchemas,
    /// Injected credentials for HTTP requests (e.g., OAuth tokens).
    /// Keys are placeholder names like "GOOGLE_ACCESS_TOKEN".
    credentials: HashMap<String, String>,
    /// Host-owned credential for canonical local sidecars. Never serialized
    /// into WASM context; converted to request headers inside host boundary.
    scoped_bearer_credential: Option<ScopedBearerCredential>,
    /// Exact origin and versioned path selected by host configuration.
    scoped_http_prefix: Option<String>,
    /// Secrets store for resolving host-based credential injection.
    /// Used in execute() to pre-decrypt secrets before WASM runs.
    secrets_store: Option<Arc<dyn SecretsStore + Send + Sync>>,
    /// OAuth refresh configuration for auto-refreshing expired tokens.
    oauth_refresh: Option<OAuthRefreshConfig>,
    /// Optional HTTP interceptor for testing — returns canned responses
    /// instead of making real requests when set.
    http_interceptor: Option<Arc<dyn HttpInterceptor>>,
    /// Workspace for pre-loading workspace data before WASM execution.
    workspace: Option<Arc<crate::workspace::Workspace>>,
    /// Shared SSH bridge slot for the `ssh_exec` host function (Option 3).
    /// Shared with the daemon, which populates it at startup once the bridge
    /// exists; cloned into the blocking task so `ssh_exec` sees it at run time.
    ssh_bridge: Arc<std::sync::OnceLock<Arc<tokio::sync::RwLock<crate::bridge::ssh::SSHBridge>>>>,
}

#[derive(Debug, Clone)]
struct WasmToolSchemas {
    /// Compact schema advertised in the main tools array.
    ///
    /// This stays permissive by default to avoid serializing full exported
    /// WASM schemas on every LLM call. Sidecars can override it explicitly.
    advertised: serde_json::Value,
    /// Full schema available for discovery and runtime parameter preparation.
    ///
    /// Seeded from the WASM `schema()` export at registration time, unless a
    /// sidecar explicitly overrides it.
    discovery: serde_json::Value,
}

impl WasmToolSchemas {
    fn permissive_schema() -> serde_json::Value {
        serde_json::json!({
            "type": "object",
            "properties": {},
            "additionalProperties": true
        })
    }

    fn is_permissive_schema(schema: &serde_json::Value) -> bool {
        if schema
            .get("properties")
            .and_then(|p| p.as_object())
            .is_some_and(|p| !p.is_empty())
        {
            return false;
        }

        // Schemas with combinator variants containing properties are not permissive
        for key in ["oneOf", "anyOf", "allOf"] {
            if let Some(variants) = schema.get(key).and_then(|v| v.as_array())
                && variants.iter().any(|v| {
                    v.get("properties")
                        .and_then(|p| p.as_object())
                        .is_some_and(|p| !p.is_empty())
                })
            {
                return false;
            }
        }

        true
    }

    fn typed_property_count(schema: &serde_json::Value) -> usize {
        let mut all_props = serde_json::Map::new();

        if let Some(props) = schema.get("properties").and_then(|p| p.as_object()) {
            all_props.extend(props.iter().map(|(k, v)| (k.clone(), v.clone())));
        }

        for key in ["allOf", "oneOf", "anyOf"] {
            if let Some(variants) = schema.get(key).and_then(|v| v.as_array()) {
                for variant in variants {
                    if let Some(props) = variant.get("properties").and_then(|p| p.as_object()) {
                        all_props.extend(props.iter().map(|(k, v)| (k.clone(), v.clone())));
                    }
                }
            }
        }

        all_props
            .values()
            .filter(|prop| schema_is_typed_property(prop))
            .count()
    }

    fn new(discovery: serde_json::Value) -> Self {
        let advertised = Self::compact_schema(&discovery);
        Self {
            advertised,
            discovery,
        }
    }

    /// Derive a compact advertised schema from the full discovery schema.
    ///
    /// Collects properties from top-level `properties` and from
    /// `oneOf`/`anyOf`/`allOf` variants. Keeps properties that are in the
    /// top-level `required` array, carry an `enum`/`const` constraint, or are
    /// required by at least one combinator variant. For properties defined
    /// via `const` across multiple variants (e.g. `"action": {"const":
    /// "get_repo"}` in each `oneOf` branch), the `const` values are merged
    /// into a single `enum` array.
    ///
    /// Variant-required fields are kept (flattened, not marked top-level
    /// `required`, since different variants require different fields): a
    /// discriminated-union tool whose advertised schema collapses to just the
    /// `action` discriminator trains models to emit action-only calls the
    /// guest then rejects ("missing field `project`" — work items #73.4 and
    /// #150). Optional variant fields stay discoverable via
    /// `tool_info(detail: "schema")`.
    ///
    /// At most `MAX_COMPACT_PROPERTIES` properties are collected to bound
    /// allocations from adversarial schemas.
    fn compact_schema(discovery: &serde_json::Value) -> serde_json::Value {
        const MAX_COMPACT_PROPERTIES: usize = 100;

        let top_level_required: std::collections::HashSet<String> = discovery
            .get("required")
            .and_then(|r| r.as_array())
            .map(|arr| {
                arr.iter()
                    .filter_map(|v| v.as_str().map(String::from))
                    .collect()
            })
            .unwrap_or_default();
        // Union of top-level and variant-required property names. Kept
        // properties are filtered by this set, but only `top_level_required`
        // is emitted as top-level `required` — different variants require
        // different fields, so marking the union required would misdescribe
        // every other variant.
        let mut required = top_level_required.clone();

        // Collect properties from top-level and oneOf/anyOf/allOf variants.
        // For properties with `const` across variants, merge into an `enum`.
        let mut all_properties = serde_json::Map::new();
        // Track const values per property to merge into enum.
        let mut const_values: std::collections::HashMap<String, Vec<serde_json::Value>> =
            std::collections::HashMap::new();

        if let Some(props) = discovery.get("properties").and_then(|p| p.as_object()) {
            for (k, v) in props {
                if all_properties.len() >= MAX_COMPACT_PROPERTIES {
                    break;
                }
                all_properties.insert(k.clone(), v.clone());
            }
        }
        for key in ["oneOf", "anyOf", "allOf"] {
            if let Some(variants) = discovery.get(key).and_then(|v| v.as_array()) {
                for variant in variants {
                    // Any field a variant demands must stay visible to the
                    // LLM, or discriminated-union calls arrive without it and
                    // the guest rejects them with "missing field" errors.
                    if let Some(variant_required) =
                        variant.get("required").and_then(|r| r.as_array())
                    {
                        for name in variant_required.iter().filter_map(|v| v.as_str()) {
                            required.insert(name.to_string());
                        }
                    }
                    if let Some(props) = variant.get("properties").and_then(|p| p.as_object()) {
                        for (k, v) in props {
                            if all_properties.len() >= MAX_COMPACT_PROPERTIES
                                && !all_properties.contains_key(k)
                            {
                                continue;
                            }
                            // Track const values for merging into enum.
                            if let Some(c) = v.get("const") {
                                const_values.entry(k.clone()).or_default().push(c.clone());
                            }
                            all_properties.entry(k.clone()).or_insert_with(|| v.clone());
                        }
                    }
                }
            }
        }

        // Merge collected const values into enum arrays.
        for (name, values) in &const_values {
            if values.len() > 1
                && let Some(prop) = all_properties.get_mut(name)
            {
                let mut merged = prop.clone();
                if let Some(obj) = merged.as_object_mut() {
                    obj.remove("const");
                    obj.insert("enum".to_string(), serde_json::Value::Array(values.clone()));
                }
                *prop = merged;
            }
        }

        if all_properties.is_empty() {
            return Self::permissive_schema();
        }

        let kept: serde_json::Map<String, serde_json::Value> = all_properties
            .into_iter()
            .filter(|(name, prop)| {
                required.contains(name) || prop.get("enum").is_some() || prop.get("const").is_some()
            })
            .collect();

        if kept.is_empty() {
            return Self::permissive_schema();
        }

        let kept_required: Vec<serde_json::Value> = top_level_required
            .iter()
            .filter(|name| kept.contains_key(name.as_str()))
            .map(|name| serde_json::Value::String(name.clone()))
            .collect();

        let mut result = serde_json::json!({
            "type": "object",
            "properties": kept,
            "additionalProperties": true,
        });
        if !kept_required.is_empty() {
            result["required"] = serde_json::Value::Array(kept_required);
        }

        result
    }

    fn with_override(&self, schema: serde_json::Value) -> Self {
        Self {
            advertised: schema.clone(),
            discovery: schema,
        }
    }

    fn is_advertised_permissive(&self) -> bool {
        Self::is_permissive_schema(&self.advertised)
    }

    /// Whether the compact advertised schema omits fields that discovery
    /// combinator variants require.
    ///
    /// `compact_schema` keeps variant-required fields, so this normally
    /// returns false for discriminated-union tools. It stays as a fallback
    /// for schemas where compaction could not preserve every variant-required
    /// field (e.g. the property-count cap, or an explicit schema override):
    /// because such a compact schema still has typed properties it is not
    /// "permissive", so without this check no tool_info hint is shown and the
    /// LLM emits discriminator-only calls the guest then rejects ("missing
    /// field `project`" — work items #73 and #150).
    fn advertised_omits_variant_required(&self) -> bool {
        let advertised_props = self
            .advertised
            .get("properties")
            .and_then(|p| p.as_object());
        for key in ["oneOf", "anyOf", "allOf"] {
            let Some(variants) = self.discovery.get(key).and_then(|v| v.as_array()) else {
                continue;
            };
            for variant in variants {
                let Some(required) = variant.get("required").and_then(|r| r.as_array()) else {
                    continue;
                };
                for name in required.iter().filter_map(|n| n.as_str()) {
                    if advertised_props.is_none_or(|props| !props.contains_key(name)) {
                        return true;
                    }
                }
            }
        }
        false
    }

    fn advertised(&self) -> serde_json::Value {
        self.advertised.clone()
    }

    fn discovery(&self) -> serde_json::Value {
        self.discovery.clone()
    }
}

impl WasmToolWrapper {
    /// Create a new WASM tool wrapper.
    pub fn new(
        runtime: Arc<WasmToolRuntime>,
        prepared: Arc<PreparedModule>,
        mut capabilities: Capabilities,
    ) -> Self {
        let service = match prepared.name.as_str() {
            "vision-analyze" | "vision-analyze-tool" => Some((
                crate::config::env_or_override("VISION_SERVICE_URL")
                    .unwrap_or_else(|| "http://127.0.0.1:8088".to_string()),
                "VISION_AUTH_TOKEN",
            )),
            "voice-transcribe" | "voice-transcribe-tool" => Some((
                crate::config::env_or_override("VOICE_SERVICE_URL")
                    .unwrap_or_else(|| "http://127.0.0.1:8090".to_string()),
                "VOICE_AUTH_TOKEN",
            )),
            _ => None,
        };
        let scoped_http_prefix = if matches!(
            prepared.name.as_str(),
            "vision-analyze" | "vision-analyze-tool"
        ) {
            service
                .as_ref()
                .and_then(|(service_url, _)| {
                    scope_vision_http_capability(&mut capabilities, service_url)
                })
                .map(|target| target.endpoint_prefix)
        } else {
            service
                .as_ref()
                .and_then(|(service_url, _)| scoped_service_target(service_url))
                .map(|target| target.endpoint_prefix)
        };
        let scoped_bearer_credential = service.and_then(|(service_url, token_var)| {
            crate::config::env_or_override(token_var).and_then(|token| {
                ScopedBearerCredential::new(&service_url, SecretString::from(token))
            })
        });

        Self {
            description: prepared.description.clone(),
            schemas: WasmToolSchemas::new(prepared.schema.clone()),
            runtime,
            prepared,
            capabilities,
            credentials: HashMap::new(),
            scoped_bearer_credential,
            scoped_http_prefix,
            secrets_store: None,
            oauth_refresh: None,
            http_interceptor: None,
            workspace: None,
            ssh_bridge: Arc::new(std::sync::OnceLock::new()),
        }
    }

    /// Set an HTTP interceptor for testing.
    ///
    /// When set, WASM tool HTTP requests are routed through the interceptor
    /// instead of making real network calls. This allows tests to verify the
    /// exact HTTP requests a WASM tool constructs.
    pub fn with_http_interceptor(mut self, interceptor: Arc<dyn HttpInterceptor>) -> Self {
        self.http_interceptor = Some(interceptor);
        self
    }

    /// Set the shared SSH bridge slot (Option 3 `ssh_exec` host function).
    ///
    /// The slot is shared with the daemon, which populates it at startup after
    /// the SSH bridge is built. Passing an empty slot is fine — `ssh_exec` reads
    /// it lazily at call time, by which point startup has populated it.
    pub fn with_ssh_bridge(
        mut self,
        slot: Arc<std::sync::OnceLock<Arc<tokio::sync::RwLock<crate::bridge::ssh::SSHBridge>>>>,
    ) -> Self {
        self.ssh_bridge = slot;
        self
    }

    /// Override the tool description.
    pub fn with_description(mut self, description: impl Into<String>) -> Self {
        self.description = description.into();
        self
    }

    /// Override the parameter schema.
    pub fn with_schema(mut self, schema: serde_json::Value) -> Self {
        let override_typed = WasmToolSchemas::typed_property_count(&schema);
        let prepared_typed = WasmToolSchemas::typed_property_count(&self.prepared.schema);

        if override_typed == 0 && prepared_typed > 0 {
            tracing::warn!(
                tool = %self.prepared.name,
                "Ignoring untyped schema override for discovery/runtime preparation and preserving extracted WASM schema"
            );
            self.schemas = WasmToolSchemas {
                advertised: schema,
                discovery: self.prepared.schema.clone(),
            };
        } else {
            self.schemas = self.schemas.with_override(schema);
        }
        self
    }

    /// Set credentials for HTTP request placeholder injection.
    pub fn with_credentials(mut self, credentials: HashMap<String, String>) -> Self {
        self.credentials = credentials;
        self
    }

    /// Set the secrets store for host-based credential injection.
    ///
    /// When set, credentials declared in the tool's capabilities are
    /// automatically decrypted and injected into HTTP requests based
    /// on the target host (e.g., Bearer token for www.googleapis.com).
    pub fn with_secrets_store(mut self, store: Arc<dyn SecretsStore + Send + Sync>) -> Self {
        self.secrets_store = Some(store);
        self
    }

    /// Set OAuth refresh configuration for auto-refreshing expired tokens.
    ///
    /// When set, `execute()` checks the access token's `expires_at` before
    /// each call and silently refreshes it using the stored refresh token.
    pub fn with_oauth_refresh(mut self, config: OAuthRefreshConfig) -> Self {
        self.oauth_refresh = Some(config);
        self
    }

    /// Set the workspace for pre-loading workspace data before WASM execution.
    ///
    /// When set, tools with `workspace_read` capability can read from the
    /// database-backed workspace. Data is pre-loaded asynchronously before
    /// entering the sync WASM execution.
    pub fn with_workspace(mut self, workspace: Arc<crate::workspace::Workspace>) -> Self {
        self.workspace = Some(workspace);
        self
    }

    /// Get the resource limits for this tool.
    pub fn limits(&self) -> &ResourceLimits {
        &self.prepared.limits
    }

    /// Add all host functions to the linker using generated bindings.
    ///
    /// Uses the bindgen-generated `add_to_linker` function to properly register
    /// all host functions with correct component model signatures under the
    /// `lunarwing:agent/host` namespace.
    fn add_host_functions(linker: &mut Linker<StoreData>) -> Result<(), WasmError> {
        // Add WASI support (required by components built with wasm32-wasip2)
        wasmtime_wasi::p2::add_to_linker_sync(linker)
            .map_err(|e| WasmError::ConfigError(format!("Failed to add WASI functions: {}", e)))?;

        // Add our custom host interface using the generated add_to_linker
        lunarwing::agent::host::add_to_linker::<_, wasmtime::component::HasSelf<StoreData>>(
            linker,
            |state| state,
        )
        .map_err(|e| WasmError::ConfigError(format!("Failed to add host functions: {}", e)))?;

        Ok(())
    }

    /// Execute the WASM tool synchronously (called from spawn_blocking).
    fn execute_sync(
        &self,
        params: serde_json::Value,
        context_json: Option<String>,
        host_credentials: Vec<ResolvedHostCredential>,
    ) -> Result<(String, Vec<crate::tools::wasm::host::LogEntry>), WasmError> {
        let engine = self.runtime.engine();
        let limits = &self.prepared.limits;

        // Create store with fresh state (NEAR pattern: fresh instance per call)
        let mut store_data = StoreData::new(
            limits.memory_bytes,
            self.capabilities.clone(),
            self.credentials.clone(),
            host_credentials,
        );
        store_data.scoped_http_prefix = self.scoped_http_prefix.clone();
        store_data.http_interceptor = self.http_interceptor.clone();
        store_data.ssh_bridge = Arc::clone(&self.ssh_bridge);
        let mut store = Store::new(engine, store_data);

        // Configure fuel if enabled
        if self.runtime.config().fuel_config.enabled {
            store
                .set_fuel(limits.fuel)
                .map_err(|e| WasmError::ConfigError(format!("Failed to set fuel: {}", e)))?;
        }

        // Configure epoch deadline as a hard timeout backup.
        // The epoch ticker thread increments the engine epoch every EPOCH_TICK_INTERVAL.
        // Setting deadline to N means "trap after N ticks", so we compute the number
        // of ticks that fit in the tool's timeout. Minimum 1 to always have a backstop.
        store.epoch_deadline_trap();
        let ticks = (limits.timeout.as_millis() / EPOCH_TICK_INTERVAL.as_millis()).max(1) as u64;
        store.set_epoch_deadline(ticks);

        // Set up resource limiter
        store.limiter(|data| &mut data.limiter);

        // Use the pre-compiled component (no recompilation needed)
        let component = self.prepared.component().clone();

        // Create linker with all host functions properly namespaced
        let mut linker = Linker::new(engine);
        Self::add_host_functions(&mut linker)?;

        // Instantiate using the generated bindings
        let instance =
            SandboxedTool::instantiate(&mut store, &component, &linker).map_err(|e| {
                let msg = e.to_string();
                if msg.contains("lunarwing:agent") || msg.contains("import") {
                    WasmError::InstantiationFailed(format!(
                        "{msg}. This usually means the extension was compiled against \
                         a different WIT version than the host supports. \
                         Rebuild the extension against the current WIT (host: {}).",
                        crate::tools::wasm::WIT_TOOL_VERSION
                    ))
                } else {
                    WasmError::InstantiationFailed(msg)
                }
            })?;

        // Get typed interface — used for execute.
        let tool_iface = instance.lunarwing_agent_tool();

        // Prepare the request
        let params_json = serde_json::to_string(&params)
            .map_err(|e| WasmError::InvalidResponseJson(e.to_string()))?;

        let request = wit_tool::Request {
            params: params_json,
            context: context_json,
        };

        // Call execute using the generated typed interface. Trap reasons come
        // from the root cause, not `Display` (which shows only Wasmtime's
        // backtrace context), and a refused `memory.grow` is reported as the
        // memory limit it hit (WI#891).
        let response = tool_iface.call_execute(&mut store, &request).map_err(|e| {
            if crate::tools::wasm::trap::is_fuel_exhausted(&e) {
                WasmError::FuelExhausted { limit: limits.fuel }
            } else {
                let denied = store.data().limiter.memory_growth_denied();
                WasmError::Trapped(crate::tools::wasm::trap::describe_trap(
                    &e,
                    limits.memory_bytes,
                    denied,
                ))
            }
        })?;

        // Get logs from host state
        let logs = store.data_mut().host_state.take_logs();

        // Check for tool-level error — point the LLM to tool_info for the
        // full schema instead of dumping ~3.5KB inline.
        if let Some(err) = response.error {
            let hint = build_tool_usage_hint(&self.prepared.name, &self.schemas.discovery());
            return Err(WasmError::ToolReturnedError { message: err, hint });
        }

        // Return result (or empty string if none)
        Ok((response.output.unwrap_or_default(), logs))
    }
}

/// Extract metadata (description + schema) from a WASM tool by briefly
/// instantiating it and calling its `description()` and `schema()` exports.
/// Analogous to MCP's `list_tools()` — discovers tool capabilities at load time.
///
/// Falls back to generic description and permissive schema on failure.
pub(super) fn extract_wasm_metadata(
    engine: &wasmtime::Engine,
    component: &wasmtime::component::Component,
    limits: &ResourceLimits,
) -> Result<(String, serde_json::Value), WasmError> {
    let store_data = StoreData::new(
        limits.memory_bytes,
        Capabilities::default(),
        HashMap::new(),
        vec![],
    );
    let mut store = Store::new(engine, store_data);

    // Configure fuel + epoch deadline so extraction can't hang
    if let Err(e) = store.set_fuel(limits.fuel) {
        tracing::debug!("Fuel not enabled for metadata extraction: {e}");
    }
    store.epoch_deadline_trap();
    let ticks = (limits.timeout.as_millis() / EPOCH_TICK_INTERVAL.as_millis()).max(1) as u64;
    store.set_epoch_deadline(ticks);
    store.limiter(|data| &mut data.limiter);

    // Instantiate with minimal linker
    let mut linker = Linker::new(engine);
    WasmToolWrapper::add_host_functions(&mut linker)?;
    let instance = SandboxedTool::instantiate(&mut store, component, &linker)
        .map_err(|e| WasmError::InstantiationFailed(e.to_string()))?;
    let tool_iface = instance.lunarwing_agent_tool();

    // Extract description (fall back to generic)
    let description = tool_iface
        .call_description(&mut store)
        .unwrap_or_else(|_| "WASM sandboxed tool".to_string());

    // Extract and parse schema (fall back to permissive)
    let schema = tool_iface
        .call_schema(&mut store)
        .ok()
        .and_then(|s| serde_json::from_str::<serde_json::Value>(&s).ok())
        .unwrap_or_else(|| {
            serde_json::json!({"type": "object", "properties": {}, "additionalProperties": true})
        });

    Ok((description, schema))
}

/// Build a real `WasmToolWrapper` whose metadata is populated but whose
/// component is never instantiated.
///
/// The gate census and the wrapper's own gate tests need the actual `Tool`
/// impl without compiling a tool component; `metadata_only` supplies the
/// minimal valid component.
#[cfg(test)]
pub(crate) fn test_wrapper_with_capabilities(
    name: &str,
    capabilities: Capabilities,
) -> Result<WasmToolWrapper, WasmError> {
    let runtime = Arc::new(WasmToolRuntime::new(
        crate::tools::wasm::WasmRuntimeConfig::for_testing(),
    )?);
    let prepared = Arc::new(PreparedModule::metadata_only(&runtime, name)?);
    Ok(WasmToolWrapper::new(runtime, prepared, capabilities))
}

fn approval_requirement_for(
    capabilities: &Capabilities,
) -> crate::tools::tool::ApprovalRequirement {
    if capabilities.ssh.is_some() {
        return crate::tools::tool::ApprovalRequirement::Always;
    }
    match capabilities.approval {
        crate::tools::wasm::WasmApprovalPolicy::Never => {
            crate::tools::tool::ApprovalRequirement::Never
        }
        crate::tools::wasm::WasmApprovalPolicy::UnlessAutoApproved => {
            crate::tools::tool::ApprovalRequirement::UnlessAutoApproved
        }
        crate::tools::wasm::WasmApprovalPolicy::Always => {
            crate::tools::tool::ApprovalRequirement::Always
        }
    }
}

#[async_trait]
impl Tool for WasmToolWrapper {
    fn name(&self) -> &str {
        &self.prepared.name
    }

    fn description(&self) -> &str {
        &self.description
    }

    fn parameters_schema(&self) -> serde_json::Value {
        self.schemas.advertised()
    }

    fn is_wasm_tool(&self) -> bool {
        true
    }

    fn discovery_schema(&self) -> serde_json::Value {
        self.schemas.discovery()
    }

    /// Compose the tool schema for LLM function calling.
    ///
    /// When the advertised schema is permissive (no typed properties), or when
    /// it omits fields that discovery combinator variants require (possible
    /// for oversized schemas or explicit overrides, since `compact_schema`
    /// keeps variant-required fields), appends a hint to the description
    /// directing the LLM to call `tool_info` for the full parameter schema.
    /// This keeps the raw description clean while still guiding the LLM.
    fn schema(&self) -> crate::tools::tool::ToolSchema {
        let needs_schema_hint = self.schemas.is_advertised_permissive()
            || self.schemas.advertised_omits_variant_required();
        let description = if needs_schema_hint {
            format!(
                "{} (call tool_info(name: \"{}\", include_schema: true) for parameter schema)",
                self.description, self.prepared.name
            )
        } else {
            self.description.clone()
        };
        crate::tools::tool::ToolSchema {
            name: self.prepared.name.clone(),
            description,
            parameters: self.schemas.advertised(),
        }
    }

    async fn execute(
        &self,
        params: serde_json::Value,
        ctx: &JobContext,
    ) -> Result<ToolOutput, ToolError> {
        let start = Instant::now();
        let timeout = self.prepared.limits.timeout;

        // Pre-resolve host credentials from secrets store (async, before blocking task).
        // This decrypts the secrets once so the sync http_request() host function
        // can inject them without needing async access.
        let credential_user_id = ctx.user_id.clone();
        let resolution = resolve_host_credentials(
            &self.capabilities,
            self.secrets_store.as_deref(),
            &credential_user_id,
            self.oauth_refresh.as_ref(),
        )
        .await;
        if !resolution.missing_required.is_empty() {
            return Err(ToolError::ExecutionFailed(format!(
                "WASM tool '{}' requires credentials that are not configured for user '{}': {}. Configure the missing credentials before re-running the tool.",
                self.name(),
                credential_user_id,
                resolution.missing_required.join(", ")
            )));
        }
        let mut host_credentials = resolution.resolved;
        if let Some(credential) = &self.scoped_bearer_credential {
            host_credentials.push(credential.resolve());
        }

        // Serialize context for WASM. LunarVoice is an optional per-tenant
        // sidecar; inject its host-owned URL without widening every JobContext
        // constructor or allowing the model-provided parameter to win.
        let context_json = if matches!(
            self.prepared.name.as_str(),
            "voice-transcribe" | "voice-transcribe-tool"
        ) {
            serde_json::to_value(ctx).ok().and_then(|mut value| {
                if let Some(url) = crate::config::env_or_override("VOICE_SERVICE_URL")
                    && let Some(context) = value.as_object_mut()
                {
                    context.insert("voice_service_url".into(), serde_json::Value::String(url));
                }
                serde_json::to_string(&value).ok()
            })
        } else {
            serde_json::to_string(ctx).ok()
        };

        // Pre-load workspace data (async, before blocking task).
        // WASM tools run in a sync context (spawn_blocking), so we load
        // all matching workspace documents now and inject a HashMap-backed
        // reader that the sync host function can use.
        let mut capabilities = self.capabilities.clone();
        if let (Some(ws), Some(ws_cap)) = (&self.workspace, &capabilities.workspace_read) {
            let prefixes = ws_cap.allowed_prefixes.clone();
            let reader = preload_workspace_reader(
                ws,
                self.name(),
                &prefixes,
                &crate::bootstrap::lunarwing_base_dir(),
            )
            .await;
            if let Some(ref mut cap) = capabilities.workspace_read {
                cap.reader = Some(Arc::new(reader));
            }
        }

        // Clone what we need for the blocking task
        let runtime = Arc::clone(&self.runtime);
        let prepared = Arc::clone(&self.prepared);
        let description = self.description.clone();
        let schemas = self.schemas.clone();
        let credentials = self.credentials.clone();
        let scoped_http_prefix = self.scoped_http_prefix.clone();
        // Arc<OnceLock> — clone into the blocking task (do NOT null it like
        // secrets_store); by run time the daemon has populated the slot.
        let ssh_bridge = Arc::clone(&self.ssh_bridge);

        // Execute in blocking task with timeout
        let result = tokio::time::timeout(timeout, async move {
            let wrapper = WasmToolWrapper {
                runtime,
                prepared,
                capabilities,
                description,
                schemas,
                credentials,
                scoped_bearer_credential: None,
                scoped_http_prefix,
                secrets_store: None, // Not needed in blocking task
                oauth_refresh: None, // Already used above for pre-refresh
                http_interceptor: self.http_interceptor.clone(),
                workspace: None, // Not needed in blocking task
                ssh_bridge,
            };

            tokio::task::spawn_blocking(move || {
                wrapper.execute_sync(params, context_json, host_credentials)
            })
            .await
            .map_err(|e| WasmError::ExecutionPanicked(e.to_string()))?
        })
        .await;

        let duration = start.elapsed();

        match result {
            Ok(Ok((result_json, logs))) => {
                // Emit collected logs
                for log in logs {
                    match log.level {
                        LogLevel::Trace => tracing::trace!(target: "wasm_tool", "{}", log.message),
                        LogLevel::Debug => tracing::debug!(target: "wasm_tool", "{}", log.message),
                        LogLevel::Info => tracing::info!(target: "wasm_tool", "{}", log.message),
                        LogLevel::Warn => tracing::warn!(target: "wasm_tool", "{}", log.message),
                        LogLevel::Error => tracing::error!(target: "wasm_tool", "{}", log.message),
                    }
                }

                // Parse result JSON
                let result: serde_json::Value = serde_json::from_str(&result_json)
                    .unwrap_or(serde_json::Value::String(result_json));

                Ok(ToolOutput::success(result, duration))
            }
            Ok(Err(wasm_err)) => Err(wasm_err.into()),
            Err(_) => Err(WasmError::Timeout(timeout).into()),
        }
    }

    fn requires_approval(
        &self,
        _params: &serde_json::Value,
    ) -> crate::tools::tool::ApprovalRequirement {
        // A WASM tool granted the SSH capability can run remote commands — always
        // require explicit approval, matching the built-in ssh tool. Other WASM
        // tools keep the default (Never).
        approval_requirement_for(&self.capabilities)
    }

    fn allows_autonomous_execution(&self) -> bool {
        // A WASM tool granted the SSH capability can run remote commands —
        // exclude it from autonomous jobs/routines, matching ssh/ssh_git.
        self.capabilities.ssh.is_none()
    }

    fn allows_shared_conversation(&self) -> bool {
        // WI#1024: fail closed. A WASM tool runs in a group chat or room only
        // when its capabilities file opts in with `shared_conversation: true`,
        // and never when it can run remote commands (the `ssh` capability),
        // matching the ssh/ssh_git room gate.
        self.capabilities.shared_conversation && self.capabilities.ssh.is_none()
    }

    fn requires_sanitization(&self) -> bool {
        // WASM tools always require sanitization, they're untrusted by definition
        true
    }

    fn webhook_capability(&self) -> Option<crate::tools::wasm::WebhookCapability> {
        self.capabilities.webhook.clone()
    }
}

impl std::fmt::Debug for WasmToolWrapper {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WasmToolWrapper")
            .field("name", &self.prepared.name)
            .field("description", &self.description)
            .field("limits", &self.prepared.limits)
            .finish()
    }
}

/// Refresh an expired OAuth access token using the stored refresh token.
///
/// Posts to the provider's token endpoint with `grant_type=refresh_token`,
/// then stores the new access token (with expiry) and rotated refresh token
/// (if the provider returns one).
///
/// SSRF defense: `token_url` originates from a tool's capabilities JSON, so
/// a malicious tool could point it at an internal service to exfiltrate the
/// refresh token. We require HTTPS, reject private/loopback IPs (including
/// DNS-resolved), and disable redirects.
///
/// Returns `true` if the refresh succeeded, `false` otherwise.
async fn refresh_oauth_token(
    store: &(dyn SecretsStore + Send + Sync),
    user_id: &str,
    config: &OAuthRefreshConfig,
) -> bool {
    let refresh_name = format!("{}_refresh_token", config.secret_name);

    if let Some(proxy_url) = config.exchange_proxy_url.as_deref() {
        let Some(gateway_token) = config.gateway_token.as_deref() else {
            tracing::warn!(
                "OAuth refresh proxy is configured, but no gateway auth token is available"
            );
            return false;
        };

        // In hosted mode, the configured exchange proxy owns the outbound token
        // refresh and validation policy for the provider token_url. Direct-mode
        // HTTPS/private-IP checks remain in place for self-hosted refreshes below.
        let refresh_secret = match load_oauth_refresh_secret(store, user_id, &refresh_name).await {
            Some(secret) => secret,
            None => return false,
        };
        let token_response = match oauth_defaults::refresh_token_via_proxy(
            oauth_defaults::ProxyRefreshTokenRequest {
                proxy_url,
                gateway_token,
                token_url: &config.token_url,
                client_id: &config.client_id,
                client_secret: config.client_secret.as_deref(),
                refresh_token: refresh_secret.expose(),
                provider: config.provider.as_deref(),
            },
        )
        .await
        {
            Ok(response) => response,
            Err(error) => {
                tracing::warn!(error = %error, "OAuth token refresh via proxy failed");
                return false;
            }
        };

        return persist_refreshed_oauth_tokens(
            store,
            user_id,
            config,
            &refresh_name,
            token_response,
        )
        .await;
    }

    // SSRF defense: token_url comes from the tool's capabilities file.
    if !config.token_url.starts_with("https://") {
        tracing::warn!(
            token_url = %config.token_url,
            "OAuth token_url must use HTTPS, refusing token refresh"
        );
        return false;
    }
    let vetted_target = match vet_http_target(&config.token_url) {
        Ok(target) => target,
        Err(reason) => {
            tracing::warn!(
                token_url = %config.token_url,
                reason = %reason,
                "OAuth token_url points to a private/internal IP, refusing token refresh"
            );
            return false;
        }
    };

    let client = match vetted_target
        .pin_client(
            crate::net::tls_kex::observed_client_builder()
                .timeout(Duration::from_secs(15))
                .redirect(reqwest::redirect::Policy::none()),
        )
        .build()
    {
        Ok(c) => c,
        Err(e) => {
            tracing::warn!(error = %e, "Failed to build HTTP client for token refresh");
            return false;
        }
    };

    let refresh_secret = match load_oauth_refresh_secret(store, user_id, &refresh_name).await {
        Some(secret) => secret,
        None => return false,
    };
    let mut params = vec![
        ("grant_type", "refresh_token".to_string()),
        ("refresh_token", refresh_secret.expose().to_string()),
        ("client_id", config.client_id.clone()),
    ];
    if let Some(ref secret) = config.client_secret {
        params.push(("client_secret", secret.clone()));
    }

    let response = match crate::net::tls_kex::send_observed(
        client.post(&config.token_url).form(&params),
    )
    .await
    {
        Ok(r) => r,
        Err(e) => {
            tracing::warn!(error = %e, "OAuth token refresh request failed");
            return false;
        }
    };

    if !response.status().is_success() {
        let status = response.status();
        let body = response.text().await.unwrap_or_default();
        tracing::warn!(
            status = %status,
            body = %body,
            "OAuth token refresh returned non-success status"
        );
        return false;
    }

    let token_data: serde_json::Value = match response.json().await {
        Ok(v) => v,
        Err(e) => {
            tracing::warn!(error = %e, "Failed to parse token refresh response");
            return false;
        }
    };
    let token_response = match token_data.get("access_token").and_then(|v| v.as_str()) {
        Some(access_token) => oauth_defaults::OAuthTokenResponse {
            access_token: access_token.to_string(),
            refresh_token: token_data
                .get("refresh_token")
                .and_then(|v| v.as_str())
                .map(str::to_string),
            expires_in: token_data.get("expires_in").and_then(|v| v.as_u64()),
        },
        None => {
            tracing::warn!("Token refresh response missing access_token field");
            return false;
        }
    };

    persist_refreshed_oauth_tokens(store, user_id, config, &refresh_name, token_response).await
}

async fn load_oauth_refresh_secret(
    store: &(dyn SecretsStore + Send + Sync),
    user_id: &str,
    refresh_name: &str,
) -> Option<DecryptedSecret> {
    match store.get_decrypted(user_id, refresh_name).await {
        Ok(secret) => Some(secret),
        Err(error) => {
            tracing::debug!(
                secret_name = %refresh_name,
                error = %error,
                "No refresh token available, skipping token refresh"
            );
            None
        }
    }
}

async fn persist_refreshed_oauth_tokens(
    store: &(dyn SecretsStore + Send + Sync),
    user_id: &str,
    config: &OAuthRefreshConfig,
    refresh_name: &str,
    token_response: oauth_defaults::OAuthTokenResponse,
) -> bool {
    let mut access_params =
        crate::secrets::CreateSecretParams::new(&config.secret_name, &token_response.access_token);
    if let Some(ref provider) = config.provider {
        access_params = access_params.with_provider(provider);
    }
    if let Some(expires_in) = token_response.expires_in {
        let expires_at = chrono::Utc::now() + chrono::Duration::seconds(expires_in as i64);
        access_params = access_params.with_expiry(expires_at);
    }

    if let Err(e) = store.create(user_id, access_params).await {
        tracing::warn!(error = %e, "Failed to store refreshed access token");
        return false;
    }

    if let Some(new_refresh) = token_response.refresh_token.as_deref() {
        let mut refresh_params = crate::secrets::CreateSecretParams::new(refresh_name, new_refresh);
        if let Some(ref provider) = config.provider {
            refresh_params = refresh_params.with_provider(provider);
        }
        if let Err(e) = store.create(user_id, refresh_params).await {
            tracing::warn!(error = %e, "Failed to store rotated refresh token");
        }
    }

    tracing::info!(
        secret_name = %config.secret_name,
        "OAuth access token refreshed successfully"
    );
    true
}

/// Pre-resolve credentials for all HTTP capability mappings.
///
/// Called once per tool execution (in async context, before spawn_blocking)
/// so that the synchronous WASM host function can inject credentials
/// without needing async access to the secrets store.
///
/// If an `OAuthRefreshConfig` is provided and the access token is expired
/// (or within 5 minutes of expiry), attempts a transparent refresh first.
///
/// Missing credentials are reported back to the caller so the tool can fail
/// closed before issuing unauthenticated requests.
struct HostCredentialsResolution {
    resolved: Vec<ResolvedHostCredential>,
    missing_required: Vec<String>,
}

async fn resolve_host_credentials(
    capabilities: &Capabilities,
    store: Option<&(dyn SecretsStore + Send + Sync)>,
    user_id: &str,
    oauth_refresh: Option<&OAuthRefreshConfig>,
) -> HostCredentialsResolution {
    let store = match store {
        Some(s) => s,
        None => {
            let missing_required = capabilities
                .http
                .as_ref()
                .map(|http_cap| {
                    http_cap
                        .credentials
                        .values()
                        .filter(|mapping| {
                            !matches!(
                                mapping.location,
                                crate::secrets::CredentialLocation::UrlPath { .. }
                            )
                        })
                        .map(|mapping| mapping.secret_name.clone())
                        .collect::<Vec<_>>()
                })
                .unwrap_or_default();
            return HostCredentialsResolution {
                resolved: Vec::new(),
                missing_required,
            };
        }
    };

    // Check if the access token needs refreshing before resolving credentials.
    // This runs once per tool execution, keeping the hot path (credential injection
    // inside WASM) synchronous and allocation-free.
    if let Some(config) = oauth_refresh {
        let needs_refresh = match store.get(user_id, &config.secret_name).await {
            Ok(secret) => match secret.expires_at {
                Some(expires_at) => {
                    let buffer = chrono::Duration::minutes(5);
                    expires_at - buffer < chrono::Utc::now()
                }
                // No expires_at means legacy token, don't try to refresh
                None => false,
            },
            // Expired error from store means we definitely need to refresh
            Err(crate::secrets::SecretError::Expired) => true,
            // Not found or other errors: skip refresh, let the normal flow handle it
            Err(_) => false,
        };

        if needs_refresh {
            tracing::debug!(
                secret_name = %config.secret_name,
                "Access token expired or near expiry, attempting refresh"
            );
            refresh_oauth_token(store, user_id, config).await;
        }
    }

    let http_cap = match &capabilities.http {
        Some(cap) => cap,
        None => {
            return HostCredentialsResolution {
                resolved: Vec::new(),
                missing_required: Vec::new(),
            };
        }
    };

    if http_cap.credentials.is_empty() {
        return HostCredentialsResolution {
            resolved: Vec::new(),
            missing_required: Vec::new(),
        };
    }

    let mut resolved = Vec::new();
    let mut missing_required = Vec::new();

    for mapping in http_cap.credentials.values() {
        // Skip UrlPath credentials, they're handled by placeholder substitution
        if matches!(
            mapping.location,
            crate::secrets::CredentialLocation::UrlPath { .. }
        ) {
            continue;
        }

        // Try to get credential under the provided user_id first.
        // If not found and user_id != "default", fallback to "default" (global credentials).
        // This handles OAuth tokens stored globally under "default" but accessed from routine contexts.
        let secret = match store.get_decrypted(user_id, &mapping.secret_name).await {
            Ok(s) => Some(s),
            Err(e) => {
                tracing::trace!(
                    user_id = %user_id,
                    secret_name = %mapping.secret_name,
                    error = %e,
                    "No matching host credential resolved for WASM tool in the requested scope"
                );
                None
            }
        };

        let secret = match secret {
            Some(s) => s,
            None => {
                tracing::warn!(
                    secret_name = %mapping.secret_name,
                    user_id = %user_id,
                    "Could not resolve credential for WASM tool"
                );
                if !missing_required.contains(&mapping.secret_name) {
                    missing_required.push(mapping.secret_name.clone());
                }
                continue;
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
            url_prefix: None,
        });
    }

    if !resolved.is_empty() {
        tracing::debug!(
            count = resolved.len(),
            "Pre-resolved host credentials for WASM tool execution"
        );
    }

    HostCredentialsResolution {
        resolved,
        missing_required,
    }
}

/// Extract the hostname from a URL string.
///
/// Handles `https://host:port/path`, stripping scheme, port, and path.
/// Also handles IPv6 bracket notation like `http://[::1]:8080/path`.
/// Returns None for malformed URLs.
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

fn schema_contains_container_properties(schema: &serde_json::Value) -> bool {
    let has_container = |props: &serde_json::Map<String, serde_json::Value>| {
        props
            .values()
            .any(|prop| schema_declares_type(prop, "array") || schema_declares_type(prop, "object"))
    };

    if schema
        .get("properties")
        .and_then(|p| p.as_object())
        .is_some_and(has_container)
    {
        return true;
    }

    for key in ["allOf", "oneOf", "anyOf"] {
        if let Some(variants) = schema.get(key).and_then(|v| v.as_array())
            && variants.iter().any(|v| {
                v.get("properties")
                    .and_then(|p| p.as_object())
                    .is_some_and(has_container)
            })
        {
            return true;
        }
    }

    false
}

fn schema_declares_type(schema: &serde_json::Value, expected: &str) -> bool {
    match schema.get("type") {
        Some(serde_json::Value::String(t)) => t == expected,
        Some(serde_json::Value::Array(types)) => types.iter().any(|t| t.as_str() == Some(expected)),
        _ => match expected {
            "object" => {
                schema
                    .get("properties")
                    .and_then(|p| p.as_object())
                    .is_some()
                    || schema
                        .get("additionalProperties")
                        .is_some_and(serde_json::Value::is_object)
            }
            "array" => schema.get("items").is_some(),
            _ => false,
        },
    }
}

fn schema_is_typed_property(schema: &serde_json::Value) -> bool {
    matches!(
        schema.get("type"),
        Some(serde_json::Value::String(_)) | Some(serde_json::Value::Array(_))
    ) || schema.get("$ref").is_some()
        || schema.get("anyOf").is_some()
        || schema.get("oneOf").is_some()
        || schema.get("allOf").is_some()
        || schema.get("items").is_some()
        || schema
            .get("properties")
            .and_then(|p| p.as_object())
            .is_some()
        || schema
            .get("additionalProperties")
            .is_some_and(serde_json::Value::is_object)
}

fn build_tool_usage_hint(tool_name: &str, schema: &serde_json::Value) -> String {
    let mut hint = format!(
        "Tip: call tool_info(name: \"{}\", include_schema: true) for the full parameter schema.",
        tool_name
    );

    if schema_contains_container_properties(schema) {
        hint.push_str(
            " For array/object fields, pass native JSON arrays/objects, not quoted JSON strings.",
        );
    }

    hint
}

#[cfg(test)]
mod tests {
    use std::collections::{HashMap, VecDeque};
    use std::net::SocketAddr;
    use std::sync::{Arc, Mutex};

    use async_trait::async_trait;
    use axum::extract::{Form, State};
    use axum::http::HeaderMap;
    use axum::routing::post;
    use axum::{Json, Router};
    use serde_json::json;
    use tokio::net::TcpListener;
    use tokio::sync::{Mutex as AsyncMutex, oneshot};
    use uuid::Uuid;

    use crate::context::JobContext;
    use crate::llm::recording::{HttpExchangeRequest, HttpExchangeResponse, HttpInterceptor};
    use crate::secrets::{
        CreateSecretParams, DecryptedSecret, InMemorySecretsStore, Secret, SecretError, SecretRef,
        SecretsStore,
    };

    use crate::testing::credentials::{
        TEST_BEARER_TOKEN_123, TEST_GOOGLE_OAUTH_FRESH, TEST_GOOGLE_OAUTH_LEGACY,
        TEST_GOOGLE_OAUTH_TOKEN, TEST_OAUTH_CLIENT_ID, TEST_OAUTH_CLIENT_SECRET,
        test_secrets_store,
    };
    use crate::tools::tool::ApprovalRequirement;
    use crate::tools::tool::Tool;
    use crate::tools::wasm::capabilities::{Capabilities, WasmApprovalPolicy};
    use crate::tools::wasm::runtime::{WasmRuntimeConfig, WasmToolRuntime};
    use crate::tools::wasm::wrapper::StoreData;

    fn response_chunks(
        sizes: &[usize],
    ) -> impl futures::Stream<Item = Result<bytes::Bytes, std::io::Error>> + use<> {
        futures::stream::iter(
            sizes
                .iter()
                .map(|size| Ok(bytes::Bytes::from(vec![b'x'; *size])))
                .collect::<Vec<_>>(),
        )
    }

    #[tokio::test]
    async fn response_without_content_length_cannot_exceed_cap() {
        let error = super::collect_capped_response_body(response_chunks(&[4, 5]), None, 8)
            .await
            .unwrap_err();

        assert_eq!(
            error,
            "Response body too large: 9 bytes exceeds limit of 8 bytes"
        );
    }

    #[tokio::test]
    async fn response_with_underreported_content_length_cannot_exceed_cap() {
        let error = super::collect_capped_response_body(response_chunks(&[4, 5]), Some(1), 8)
            .await
            .unwrap_err();

        assert_eq!(
            error,
            "Response body too large: 9 bytes exceeds limit of 8 bytes"
        );
    }

    #[tokio::test]
    async fn response_at_cap_boundary_succeeds() {
        let body = super::collect_capped_response_body(response_chunks(&[3, 5]), None, 8)
            .await
            .unwrap();

        assert_eq!(body, b"xxxxxxxx");
    }

    #[test]
    fn declarative_approval_policy_and_ssh_override_are_enforced() {
        let mut capabilities = Capabilities {
            approval: WasmApprovalPolicy::UnlessAutoApproved,
            ..Capabilities::default()
        };
        assert_eq!(
            super::approval_requirement_for(&capabilities),
            ApprovalRequirement::UnlessAutoApproved
        );

        capabilities.ssh = Some(crate::tools::wasm::SshCapability::default());
        assert_eq!(
            super::approval_requirement_for(&capabilities),
            ApprovalRequirement::Always
        );
    }

    /// WI#1024: a WASM tool inherits the private-only room default unless its
    /// capabilities opt in, and the SSH capability is refused in rooms even
    /// when the declaration opts in.
    #[test]
    fn wasm_tool_shared_conversation_requires_explicit_opt_in() {
        let private =
            super::test_wrapper_with_capabilities("census_wasm_private", Capabilities::default())
                .unwrap();
        assert!(
            !private.allows_shared_conversation(),
            "a capability file without the room knob must be refused in a room"
        );

        let opted_in = super::test_wrapper_with_capabilities(
            "census_wasm_shared",
            Capabilities::default().with_shared_conversation(true),
        )
        .unwrap();
        assert!(opted_in.allows_shared_conversation());

        let mut ssh_caps = Capabilities::default().with_shared_conversation(true);
        ssh_caps.ssh = Some(crate::tools::wasm::SshCapability::default());
        let ssh_tool = super::test_wrapper_with_capabilities("census_wasm_ssh", ssh_caps).unwrap();
        assert!(
            !ssh_tool.allows_shared_conversation(),
            "the ssh capability must stay private-only whatever the opt-in says"
        );
    }

    /// Instantiation smoke test for the Option-3 `ssh` WASM guest.
    ///
    /// Loads the built `ssh_tool.wasm` and prepares it, which compiles the
    /// component AND briefly instantiates it to extract its `description()` /
    /// `schema()` exports. Instantiation requires the host linker to satisfy
    /// every import the component declares — including the new `ssh-exec` — so a
    /// real (non-fallback) description proves the host<->guest ABI matches.
    ///
    /// Ignored by default: it needs the guest artifact, built with
    /// `cargo component build --release --target wasm32-wasip2
    ///  --manifest-path tools-src/ssh/Cargo.toml`. Run with `--ignored`.
    #[tokio::test]
    #[ignore = "requires the ssh guest wasm; build it with cargo component (see doc comment)"]
    async fn test_ssh_guest_component_instantiates() {
        let path = "tools-src/ssh/target/wasm32-wasip2/release/ssh_tool.wasm";
        let wasm = match std::fs::read(path) {
            Ok(bytes) => bytes,
            Err(e) => {
                eprintln!("skipping: {path} not built ({e})");
                return;
            }
        };

        let runtime =
            WasmToolRuntime::new(WasmRuntimeConfig::for_testing()).expect("build wasm runtime");
        // Use the production default limits (config/wasm.rs: 10 MB / 500M fuel /
        // 60s), not the tiny for_testing budget (1 MB / 100k fuel) which is too
        // small to initialize a std + serde_json wasip2 component on its first
        // export call. This proves the tool works under the real runtime budget.
        let limits = crate::tools::wasm::ResourceLimits::default()
            .with_memory(10 * 1024 * 1024)
            .with_fuel(500_000_000)
            .with_timeout(std::time::Duration::from_secs(60));
        let prepared = runtime
            .prepare("ssh", &wasm, Some(limits))
            .await
            .expect("compile + instantiate ssh_tool.wasm");

        // Real description (not the "WASM sandboxed tool" fallback) => the
        // component instantiated and its description() export ran, which in turn
        // means the host linker satisfied every import including ssh-exec.
        assert!(
            prepared.description.contains("SSH host"),
            "expected the guest's real description, got: {}",
            prepared.description
        );
        // schema() export ran and returned the guest's parameter schema.
        let props = &prepared.schema["properties"];
        assert!(
            props.get("host").is_some(),
            "schema missing host: {}",
            prepared.schema
        );
        assert!(
            props.get("command").is_some(),
            "schema missing command: {}",
            prepared.schema
        );
    }

    struct RecordingSecretsStore {
        inner: InMemorySecretsStore,
        get_decrypted_lookups: Mutex<Vec<(String, String)>>,
    }

    impl RecordingSecretsStore {
        fn new() -> Self {
            Self {
                inner: test_secrets_store(),
                get_decrypted_lookups: Mutex::new(Vec::new()),
            }
        }

        fn decrypted_lookups(&self) -> Vec<(String, String)> {
            self.get_decrypted_lookups.lock().unwrap().clone()
        }
    }

    #[async_trait]
    impl SecretsStore for RecordingSecretsStore {
        async fn create(
            &self,
            user_id: &str,
            params: CreateSecretParams,
        ) -> Result<Secret, SecretError> {
            self.inner.create(user_id, params).await
        }

        async fn get(&self, user_id: &str, name: &str) -> Result<Secret, SecretError> {
            self.inner.get(user_id, name).await
        }

        async fn get_decrypted(
            &self,
            user_id: &str,
            name: &str,
        ) -> Result<DecryptedSecret, SecretError> {
            self.get_decrypted_lookups
                .lock()
                .unwrap()
                .push((user_id.to_string(), name.to_string()));
            self.inner.get_decrypted(user_id, name).await
        }

        async fn exists(&self, user_id: &str, name: &str) -> Result<bool, SecretError> {
            self.inner.exists(user_id, name).await
        }

        async fn list(&self, user_id: &str) -> Result<Vec<SecretRef>, SecretError> {
            self.inner.list(user_id).await
        }

        async fn delete(&self, user_id: &str, name: &str) -> Result<bool, SecretError> {
            self.inner.delete(user_id, name).await
        }

        async fn record_usage(&self, secret_id: Uuid) -> Result<(), SecretError> {
            self.inner.record_usage(secret_id).await
        }

        async fn is_accessible(
            &self,
            user_id: &str,
            secret_name: &str,
            allowed_secrets: &[String],
        ) -> Result<bool, SecretError> {
            self.inner
                .is_accessible(user_id, secret_name, allowed_secrets)
                .await
        }
    }

    #[derive(Clone, Debug, PartialEq, Eq)]
    struct RecordedProxyRequest {
        authorization: Option<String>,
        form: HashMap<String, String>,
    }

    struct MockProxyServer {
        addr: SocketAddr,
        requests: Arc<AsyncMutex<Vec<RecordedProxyRequest>>>,
        shutdown_tx: Option<oneshot::Sender<()>>,
        server_task: Option<tokio::task::JoinHandle<()>>,
    }

    impl MockProxyServer {
        async fn start() -> Self {
            async fn refresh_handler(
                State(requests): State<Arc<AsyncMutex<Vec<RecordedProxyRequest>>>>,
                headers: HeaderMap,
                Form(form): Form<HashMap<String, String>>,
            ) -> Json<serde_json::Value> {
                requests.lock().await.push(RecordedProxyRequest {
                    authorization: headers
                        .get(axum::http::header::AUTHORIZATION)
                        .and_then(|value| value.to_str().ok())
                        .map(str::to_string),
                    form,
                });
                Json(json!({
                    "access_token": "mock-refreshed-access-token",
                    "refresh_token": "mock-rotated-refresh-token",
                    "expires_in": 3600
                }))
            }

            let requests = Arc::new(AsyncMutex::new(Vec::new()));
            let app = Router::new()
                .route("/oauth/refresh", post(refresh_handler))
                .with_state(Arc::clone(&requests));

            let listener = TcpListener::bind("127.0.0.1:0")
                .await
                .expect("bind mock proxy");
            let addr = listener.local_addr().expect("read mock proxy addr");
            let (shutdown_tx, shutdown_rx) = oneshot::channel::<()>();
            let server_task = tokio::spawn(async move {
                let _ = axum::serve(listener, app)
                    .with_graceful_shutdown(async {
                        let _ = shutdown_rx.await;
                    })
                    .await;
            });

            Self {
                addr,
                requests,
                shutdown_tx: Some(shutdown_tx),
                server_task: Some(server_task),
            }
        }

        fn base_url(&self) -> String {
            format!("http://{}", self.addr)
        }

        async fn requests(&self) -> Vec<RecordedProxyRequest> {
            self.requests.lock().await.clone()
        }

        async fn shutdown(mut self) {
            if let Some(tx) = self.shutdown_tx.take() {
                let _ = tx.send(());
            }
            if let Some(task) = self.server_task.take() {
                let _ = task.await;
            }
        }
    }

    impl Drop for MockProxyServer {
        fn drop(&mut self) {
            if let Some(tx) = self.shutdown_tx.take() {
                let _ = tx.send(());
            }
            if let Some(task) = self.server_task.take() {
                task.abort();
            }
        }
    }

    #[test]
    fn test_wrapper_creation() {
        // This test verifies the runtime can be created
        // Actual execution tests require a valid WASM component
        let config = WasmRuntimeConfig::for_testing();
        let runtime = Arc::new(WasmToolRuntime::new(config).unwrap());

        // Runtime was created successfully
        assert!(runtime.config().fuel_config.enabled);
    }

    #[tokio::test]
    async fn test_advertised_schema_auto_compacted_from_discovery() {
        let discovery_schema = serde_json::json!({
            "type": "object",
            "properties": {
                "query": { "type": "string" },
                "limit": { "type": "integer" }
            },
            "required": ["query"]
        });

        let runtime = Arc::new(WasmToolRuntime::new(WasmRuntimeConfig::for_testing()).unwrap());
        let prepared = runtime
            .prepare("search", b"\0asm\x0d\0\x01\0", None)
            .await
            .unwrap();
        let mut wrapper =
            super::WasmToolWrapper::new(Arc::clone(&runtime), prepared, Capabilities::default());
        wrapper.schemas = super::WasmToolSchemas::new(discovery_schema.clone());
        wrapper.description = "Search documents".to_string();

        // Advertised schema is auto-compacted: keeps required props, drops optional
        assert_eq!(
            wrapper.parameters_schema(),
            serde_json::json!({
                "type": "object",
                "properties": {
                    "query": { "type": "string" }
                },
                "required": ["query"],
                "additionalProperties": true
            })
        );
        // Discovery retains the full schema
        assert_eq!(wrapper.discovery_schema(), discovery_schema);

        // Compacted schema has typed properties, so no tool_info hint needed
        let schema = wrapper.schema();
        assert!(
            !schema.description.contains("tool_info"),
            "schema().description should not contain tool_info hint when auto-compacted: {}",
            schema.description
        );
    }

    #[test]
    fn test_compact_schema_keeps_required_and_enum_properties() {
        let schema = serde_json::json!({
            "type": "object",
            "properties": {
                "action": {
                    "type": "string",
                    "enum": ["list", "get", "create"],
                    "description": "The operation"
                },
                "query": { "type": "string" },
                "limit": { "type": "integer" },
                "format": {
                    "type": "string",
                    "enum": ["json", "csv"]
                }
            },
            "required": ["action"]
        });

        let compacted = super::WasmToolSchemas::compact_schema(&schema);
        let props = compacted["properties"].as_object().unwrap();

        // action: required + enum → kept
        assert!(props.contains_key("action"));
        // format: has enum → kept
        assert!(props.contains_key("format"));
        // query: not required, no enum → dropped
        assert!(!props.contains_key("query"));
        // limit: not required, no enum → dropped
        assert!(!props.contains_key("limit"));
        // additionalProperties lets the LLM still pass dropped props
        assert_eq!(compacted["additionalProperties"], true);
        assert_eq!(compacted["required"], serde_json::json!(["action"]));
    }

    #[test]
    fn test_compact_schema_falls_back_to_permissive_when_empty() {
        // No required, no enum → permissive fallback
        let schema = serde_json::json!({
            "type": "object",
            "properties": {
                "query": { "type": "string" },
                "limit": { "type": "integer" }
            }
        });

        let compacted = super::WasmToolSchemas::compact_schema(&schema);
        assert!(compacted["properties"].as_object().unwrap().is_empty());
    }

    #[test]
    fn test_compact_schema_handles_no_properties() {
        let schema = serde_json::json!({ "type": "object" });
        let compacted = super::WasmToolSchemas::compact_schema(&schema);
        assert!(compacted["properties"].as_object().unwrap().is_empty());
    }

    #[test]
    fn test_compact_schema_handles_oneof_variants() {
        // GitHub-style schema: oneOf with no top-level properties, const per variant
        let schema = serde_json::json!({
            "type": "object",
            "required": ["action"],
            "oneOf": [
                {
                    "properties": {
                        "action": { "const": "get_repo" },
                        "owner": { "type": "string" },
                        "repo": { "type": "string" }
                    },
                    "required": ["action", "owner", "repo"]
                },
                {
                    "properties": {
                        "action": { "const": "list_issues" },
                        "owner": { "type": "string" },
                        "repo": { "type": "string" },
                        "state": { "type": "string", "enum": ["open", "closed", "all"] }
                    },
                    "required": ["action", "owner", "repo"]
                }
            ]
        });

        let compacted = super::WasmToolSchemas::compact_schema(&schema);
        let props = compacted["properties"].as_object().unwrap();

        // action: required + const values merged into enum → kept
        let action = &props["action"];
        assert!(
            action.get("enum").is_some(),
            "action const values should be merged into enum: {action}"
        );
        let action_enum = action["enum"].as_array().unwrap();
        assert!(
            action_enum.contains(&serde_json::json!("get_repo")),
            "enum should contain get_repo"
        );
        assert!(
            action_enum.contains(&serde_json::json!("list_issues")),
            "enum should contain list_issues"
        );
        assert!(
            action.get("const").is_none(),
            "const should be removed after merging into enum"
        );

        // state: has enum → kept
        assert!(
            props.contains_key("state"),
            "state should be kept (has enum)"
        );
        // owner/repo: variant-required → kept (WI#150: dropping them trains
        // action-only calls the guest rejects with "missing field" errors).
        // They stay out of top-level `required` since only some variants need them.
        assert!(
            props.contains_key("owner"),
            "owner should be kept (variant-required)"
        );
        assert!(
            props.contains_key("repo"),
            "repo should be kept (variant-required)"
        );
        assert_eq!(compacted["additionalProperties"], true);
        assert_eq!(compacted["required"], serde_json::json!(["action"]));
    }

    /// Regression for work items #73 (gitlab tool) and #150: a
    /// discriminated-union discovery schema must NOT compact to just the
    /// `action` discriminator. Variant-required fields (`project`, `title`)
    /// stay in the advertised schema so the model emits complete calls
    /// instead of action-only calls the guest rejects ("missing field
    /// `project`").
    #[tokio::test]
    async fn test_discriminated_union_advertises_variant_required_fields() {
        let discovery_schema = serde_json::json!({
            "type": "object",
            "oneOf": [
                {
                    "properties": {
                        "action": { "const": "list_issues" },
                        "project": { "type": "string" }
                    },
                    "required": ["action", "project"]
                },
                {
                    "properties": {
                        "action": { "const": "create_issue" },
                        "project": { "type": "string" },
                        "title": { "type": "string" }
                    },
                    "required": ["action", "project", "title"]
                }
            ]
        });

        let schemas = super::WasmToolSchemas::new(discovery_schema.clone());
        let advertised = schemas.advertised();
        let props = advertised["properties"].as_object().unwrap();
        assert!(props.contains_key("action"));
        assert!(
            props.contains_key("project"),
            "variant-required project must be advertised: {props:?}"
        );
        assert!(
            props.contains_key("title"),
            "variant-required title must be advertised: {props:?}"
        );
        // The variant-required union is NOT top-level required: only some
        // variants demand `title`, so requiring it globally would misdescribe
        // the others.
        assert!(advertised.get("required").is_none());

        // ...and since nothing variant-required is omitted, the omission
        // detector no longer fires.
        assert!(!schemas.is_advertised_permissive());
        assert!(!schemas.advertised_omits_variant_required());

        let runtime = Arc::new(WasmToolRuntime::new(WasmRuntimeConfig::for_testing()).unwrap());
        let prepared = runtime
            .prepare("gitlab", b"\0asm\x0d\0\x01\0", None)
            .await
            .unwrap();
        let mut wrapper =
            super::WasmToolWrapper::new(Arc::clone(&runtime), prepared, Capabilities::default());
        wrapper.schemas = super::WasmToolSchemas::new(discovery_schema);
        wrapper.description = "Manage GitLab".to_string();

        // Advertised schema reaches the LLM verbatim through schema().
        let schema = wrapper.schema();
        assert_eq!(schema.parameters, advertised);
    }

    /// WI#150 shape (real gitlab tool schema): 33 internally-tagged oneOf
    /// variants where every non-trivial variant requires `project` (plus
    /// `query`, `iid`, `title`, ...). The advertised schema must surface
    /// those fields so models emit complete calls; before this fix it
    /// collapsed to `action`-only and agents saw "missing field `project`".
    #[test]
    fn test_compact_schema_keeps_variant_required_union_across_many_variants() {
        let variants: Vec<serde_json::Value> = [
            ("current_user", vec![]),
            ("search_projects", vec!["query"]),
            ("search_issues", vec!["project", "query"]),
            ("get_issue", vec!["project", "iid"]),
            ("create_issue", vec!["project", "title"]),
            ("create_or_update_file", vec!["project", "path", "branch", "content", "commit_message"]),
            ("approve_merge_request", vec!["project", "iid", "sha"]),
        ]
        .into_iter()
        .map(|(action, required)| {
            let mut properties = serde_json::Map::new();
            properties.insert("action".into(), serde_json::json!({ "const": action }));
            for field in &required {
                properties.insert(
                    (*field).to_string(),
                    serde_json::json!({ "type": if *field == "iid" { "integer" } else { "string" } }),
                );
            }
            let mut variant_required: Vec<serde_json::Value> =
                vec![serde_json::json!("action")];
            variant_required.extend(required.iter().map(|f| serde_json::json!(f)));
            serde_json::json!({
                "type": "object",
                "properties": properties,
                "required": variant_required,
            })
        })
        .collect();

        let compacted = super::WasmToolSchemas::compact_schema(&serde_json::json!({
            "oneOf": variants
        }));
        let props = compacted["properties"].as_object().unwrap();
        let action_enum_len = props["action"]["enum"].as_array().unwrap().len();
        assert_eq!(action_enum_len, 7, "action consts merge into one enum");
        for field in [
            "project",
            "query",
            "iid",
            "title",
            "path",
            "branch",
            "content",
            "commit_message",
            "sha",
        ] {
            assert!(
                props.contains_key(field),
                "variant-required `{field}` must be advertised (WI#150): {props:?}"
            );
        }
        // No top-level required: variants disagree on which fields apply.
        assert!(compacted.get("required").is_none());
        assert_eq!(compacted["additionalProperties"], true);
    }

    #[test]
    fn test_advertised_omits_variant_required_false_when_complete() {
        // Variant-required fields that survive compaction → no omission.
        let schemas = super::WasmToolSchemas::new(serde_json::json!({
            "type": "object",
            "required": ["action"],
            "oneOf": [
                {
                    "properties": {
                        "action": { "const": "list" },
                        "state": { "type": "string", "enum": ["open", "closed"] }
                    },
                    "required": ["action", "state"]
                }
            ]
        }));
        assert!(!schemas.advertised_omits_variant_required());

        // No combinators at all → no omission.
        let plain = super::WasmToolSchemas::new(serde_json::json!({
            "type": "object",
            "properties": { "query": { "type": "string" } },
            "required": ["query"]
        }));
        assert!(!plain.advertised_omits_variant_required());
    }

    #[test]
    fn test_capabilities_default() {
        let caps = Capabilities::default();
        assert!(caps.workspace_read.is_none());
        assert!(caps.http.is_none());
        assert!(caps.tool_invoke.is_none());
        assert!(caps.secrets.is_none());
    }

    #[test]
    fn test_extract_host_from_url() {
        use crate::tools::wasm::wrapper::extract_host_from_url;

        assert_eq!(
            extract_host_from_url("https://www.googleapis.com/calendar/v3/events"),
            Some("www.googleapis.com".to_string())
        );
        assert_eq!(
            extract_host_from_url("https://api.example.com:443/v1/foo"),
            Some("api.example.com".to_string())
        );
        assert_eq!(
            extract_host_from_url("http://localhost:8080/test?q=1"),
            Some("localhost".to_string())
        );
        assert_eq!(
            extract_host_from_url("https://user:pass@host.com/path"),
            Some("host.com".to_string())
        );
        assert_eq!(extract_host_from_url("ftp://bad.com"), None);
        assert_eq!(extract_host_from_url("not a url"), None);
        // IPv6
        assert_eq!(
            extract_host_from_url("http://[::1]:8080/test"),
            Some("::1".to_string())
        );
        assert_eq!(
            extract_host_from_url("https://[2001:db8::1]/path"),
            Some("2001:db8::1".to_string())
        );
    }

    #[test]
    fn test_inject_host_credentials_bearer() {
        use crate::tools::wasm::wrapper::{ResolvedHostCredential, StoreData};
        use std::collections::HashMap;

        let host_credentials = vec![ResolvedHostCredential {
            host_patterns: vec!["www.googleapis.com".to_string()],
            headers: {
                let mut h = HashMap::new();
                h.insert(
                    "Authorization".to_string(),
                    format!("Bearer {TEST_BEARER_TOKEN_123}"),
                );
                h
            },
            query_params: HashMap::new(),
            secret_value: TEST_BEARER_TOKEN_123.to_string(),
            url_prefix: None,
        }];

        let store_data = StoreData::new(
            1024 * 1024,
            Capabilities::default(),
            HashMap::new(),
            host_credentials,
        );

        // Should inject for matching host
        let mut headers = HashMap::new();
        let mut url = "https://www.googleapis.com/calendar/v3/events".to_string();
        store_data.inject_host_credentials("www.googleapis.com", &mut headers, &mut url);
        assert_eq!(
            headers.get("Authorization"),
            Some(&format!("Bearer {TEST_BEARER_TOKEN_123}"))
        );

        // Should not inject for non-matching host
        let mut headers2 = HashMap::new();
        let mut url2 = "https://other.com/api".to_string();
        store_data.inject_host_credentials("other.com", &mut headers2, &mut url2);
        assert!(!headers2.contains_key("Authorization"));
    }

    #[test]
    fn test_scoped_vision_credential_matches_only_configured_origin_and_v1_path() {
        use crate::tools::wasm::wrapper::{ScopedBearerCredential, StoreData};
        use secrecy::SecretString;
        use std::collections::HashMap;

        let credential = ScopedBearerCredential::new(
            "http://LOCALHOST:8088",
            SecretString::from(TEST_BEARER_TOKEN_123.to_string()),
        )
        .expect("valid local vision credential")
        .resolve();
        let store_data = StoreData::new(
            1024 * 1024,
            Capabilities::default(),
            HashMap::new(),
            vec![credential],
        );

        let mut headers = HashMap::new();
        let mut url = "http://localhost:8088/v1/vision/analyze".to_string();
        store_data.inject_host_credentials("localhost", &mut headers, &mut url);
        assert_eq!(
            headers.get("Authorization"),
            Some(&format!("Bearer {TEST_BEARER_TOKEN_123}"))
        );

        for denied_url in [
            "http://localhost:8089/v1/vision/analyze",
            "http://localhost:8088/vision/analyze",
            "http://localhost:8088/v1evil/vision/analyze",
        ] {
            let mut denied_headers = HashMap::new();
            let mut denied_url = denied_url.to_string();
            store_data.inject_host_credentials("localhost", &mut denied_headers, &mut denied_url);
            assert!(!denied_headers.contains_key("Authorization"));
        }
    }

    #[test]
    fn test_external_vision_target_scopes_egress_and_bearer() {
        use crate::tools::wasm::capabilities::{EndpointPattern, HttpCapability};
        use crate::tools::wasm::host::HostState;
        use crate::tools::wasm::wrapper::{
            ScopedBearerCredential, StoreData, enforce_scoped_http_target,
            scope_vision_http_capability,
        };
        use secrecy::SecretString;
        use std::collections::HashMap;

        let mut capabilities = Capabilities::default().with_http(HttpCapability::default());
        let target =
            scope_vision_http_capability(&mut capabilities, "https://Vision.Example.com:8443")
                .expect("valid external vision target");
        assert!(
            enforce_scoped_http_target(
                "https://vision.example.com:8443/v1/vision/analyze",
                Some(&target.endpoint_prefix),
            )
            .is_ok()
        );
        for denied_url in [
            "https://vision.example.com/v1/vision/analyze",
            "http://vision.example.com:8443/v1/vision/analyze",
            "https://vision.example.com:8443/vision/analyze",
        ] {
            assert!(
                enforce_scoped_http_target(denied_url, Some(&target.endpoint_prefix)).is_err(),
                "should reject {denied_url}",
            );
        }
        let host_state = HostState::new(capabilities.clone());
        assert!(
            host_state
                .check_http_allowed("https://vision.example.com:8443/v1/vision/analyze", "POST",)
                .is_ok()
        );
        assert!(
            host_state
                .check_http_allowed("http://vision.example.com:8443/v1/vision/analyze", "POST",)
                .is_err()
        );
        assert!(
            host_state
                .check_http_allowed("https://other.example.com/v1/vision/analyze", "POST")
                .is_err()
        );
        assert!(
            host_state
                .check_http_allowed("https://vision.example.com:8443/v1/health", "GET")
                .is_err()
        );

        let credential = ScopedBearerCredential::new(
            "https://Vision.Example.com:8443",
            SecretString::from(TEST_BEARER_TOKEN_123.to_string()),
        )
        .expect("valid external vision credential")
        .resolve();
        let store_data =
            StoreData::new(1024 * 1024, capabilities, HashMap::new(), vec![credential]);
        let mut headers = HashMap::new();
        let mut url = "https://vision.example.com:8443/v1/vision/analyze".to_string();
        store_data.inject_host_credentials("vision.example.com", &mut headers, &mut url);
        assert_eq!(
            headers.get("Authorization"),
            Some(&format!("Bearer {TEST_BEARER_TOKEN_123}"))
        );

        for denied_url in [
            "https://vision.example.com/v1/vision/analyze",
            "http://vision.example.com:8443/v1/vision/analyze",
            "https://vision.example.com:8443/vision/analyze",
        ] {
            let mut denied_headers = HashMap::new();
            let mut denied_url = denied_url.to_string();
            store_data.inject_host_credentials(
                "vision.example.com",
                &mut denied_headers,
                &mut denied_url,
            );
            assert!(!denied_headers.contains_key("Authorization"));
        }
        assert!(
            ScopedBearerCredential::new(
                "http://vision.example.com",
                SecretString::from(TEST_BEARER_TOKEN_123.to_string()),
            )
            .is_none()
        );

        let mut invalid_capabilities =
            Capabilities::default().with_http(HttpCapability::new(vec![
                EndpointPattern::host("localhost").with_methods(vec!["POST".to_string()]),
            ]));
        assert!(
            scope_vision_http_capability(
                &mut invalid_capabilities,
                "https://vision.example.com/path",
            )
            .is_none()
        );
        assert!(
            invalid_capabilities
                .http
                .expect("HTTP capability remains present")
                .allowlist
                .is_empty(),
            "invalid configured origin must fail closed instead of retaining registry egress",
        );
    }

    /// IPv6 loopback scoped credentials must actually inject: the credential
    /// stores the host via the same normalization as `extract_host_from_url`
    /// (bracket-stripped, lowercased). Regression coverage for the two forms
    /// ("[::1]" vs "::1") silently mismatching.
    #[test]
    fn test_scoped_vision_credential_ipv6_loopback_injects() {
        use crate::tools::wasm::wrapper::{
            ScopedBearerCredential, StoreData, extract_host_from_url,
        };
        use secrecy::SecretString;
        use std::collections::HashMap;

        let credential = ScopedBearerCredential::new(
            "http://[::1]:8088",
            SecretString::from(TEST_BEARER_TOKEN_123.to_string()),
        )
        .expect("valid IPv6 loopback vision credential")
        .resolve();
        let store_data = StoreData::new(
            1024 * 1024,
            Capabilities::default(),
            HashMap::new(),
            vec![credential],
        );

        let mut headers = HashMap::new();
        let mut url = "http://[::1]:8088/v1/vision/analyze".to_string();
        let host = extract_host_from_url(&url).expect("request host");
        store_data.inject_host_credentials(&host, &mut headers, &mut url);
        assert_eq!(
            headers.get("Authorization"),
            Some(&format!("Bearer {TEST_BEARER_TOKEN_123}"))
        );

        // A different origin still must not receive the token.
        let mut denied_headers = HashMap::new();
        let mut denied_url = "http://[::1]:8089/v1/vision/analyze".to_string();
        store_data.inject_host_credentials(&host, &mut denied_headers, &mut denied_url);
        assert!(!denied_headers.contains_key("Authorization"));
    }

    #[test]
    fn test_inject_host_credentials_query_params() {
        use crate::tools::wasm::wrapper::{ResolvedHostCredential, StoreData};
        use std::collections::HashMap;

        let host_credentials = vec![ResolvedHostCredential {
            host_patterns: vec!["api.example.com".to_string()],
            headers: HashMap::new(),
            query_params: {
                let mut q = HashMap::new();
                q.insert("api_key".to_string(), "secret123".to_string());
                q
            },
            secret_value: "secret123".to_string(),
            url_prefix: None,
        }];

        let store_data = StoreData::new(
            1024 * 1024,
            Capabilities::default(),
            HashMap::new(),
            host_credentials,
        );

        let mut headers = HashMap::new();
        let mut url = "https://api.example.com/v1/data".to_string();
        store_data.inject_host_credentials("api.example.com", &mut headers, &mut url);
        assert!(url.contains("api_key=secret123"));
        assert!(url.contains('?'));
    }

    #[test]
    fn test_redact_credentials_includes_host_credentials() {
        use crate::tools::wasm::wrapper::{ResolvedHostCredential, StoreData};
        use std::collections::HashMap;

        let host_credentials = vec![ResolvedHostCredential {
            host_patterns: vec!["api.example.com".to_string()],
            headers: HashMap::new(),
            query_params: HashMap::new(),
            secret_value: "super-secret-token".to_string(),
            url_prefix: None,
        }];

        let store_data = StoreData::new(
            1024 * 1024,
            Capabilities::default(),
            HashMap::new(),
            host_credentials,
        );

        let text = "Error: request to https://api.example.com?key=super-secret-token failed";
        let redacted = store_data.redact_credentials(text);
        assert!(!redacted.contains("super-secret-token"));
        assert!(redacted.contains("[REDACTED:host_credential]"));
    }

    /// WI#395: a `+/=`-bearing secret survives a raw-value scrub once it has
    /// been URL-encoded by query-param injection; both forms must be redacted.
    #[test]
    fn test_redact_credentials_scrubs_url_encoded_secrets() {
        use crate::tools::wasm::wrapper::{ResolvedHostCredential, StoreData};
        use std::collections::HashMap;

        let host_credentials = vec![ResolvedHostCredential {
            host_patterns: vec!["api.example.com".to_string()],
            headers: HashMap::new(),
            query_params: HashMap::new(),
            secret_value: "ab+/c=999".to_string(),
            url_prefix: None,
        }];

        let store_data = StoreData::new(
            1024 * 1024,
            Capabilities::default(),
            HashMap::new(),
            host_credentials,
        );

        let encoded = urlencoding::encode("ab+/c=999").to_string();
        assert_ne!(encoded, "ab+/c=999", "precondition: value gets encoded");
        let text = format!("failed for url (https://api.example.com/d?k={encoded})");
        let redacted = store_data.redact_credentials(&text);
        assert!(!redacted.contains("ab+/c=999"), "{redacted}");
        assert!(!redacted.contains(&encoded), "{redacted}");
        assert!(redacted.contains("[REDACTED:host_credential]"));
    }

    /// WI#395 (GN-3): the credentials map (placeholder secrets) gets the same
    /// URL-encoded scrub as host credentials; deleting the map-arm call alone
    /// must fail this test.
    #[test]
    fn test_redact_credentials_map_scrubs_url_encoded_secrets() {
        use crate::tools::wasm::wrapper::StoreData;
        use std::collections::HashMap;

        let mut credentials = HashMap::new();
        credentials.insert("API_TOKEN".to_string(), "tok+/en=42".to_string());
        let store_data = StoreData::new(
            1024 * 1024,
            Capabilities::default(),
            credentials,
            Vec::new(),
        );

        let encoded = urlencoding::encode("tok+/en=42").to_string();
        assert_ne!(encoded, "tok+/en=42", "precondition: value gets encoded");
        let text = format!("failed for url (https://api.example.com/d?k={encoded})");
        let redacted = store_data.redact_credentials(&text);
        assert!(!redacted.contains("tok+/en=42"), "{redacted}");
        assert!(!redacted.contains(&encoded), "{redacted}");
        assert!(redacted.contains("[REDACTED:API_TOKEN]"), "{redacted}");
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
    fn wi432_short_secret_does_not_mangle_tool_response() {
        let mut credentials = HashMap::new();
        credentials.insert("SHORT".to_string(), "utf".to_string());
        credentials.insert("LONG".to_string(), "longsecret".to_string());
        let store_data = StoreData::new(
            1024 * 1024,
            Capabilities::default(),
            credentials,
            Vec::new(),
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
        let store_data = StoreData::new(
            1024 * 1024,
            Capabilities::default(),
            credentials,
            Vec::new(),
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
        let store_data = StoreData::new(
            1024 * 1024,
            Capabilities::default(),
            credentials,
            Vec::new(),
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

    #[test]
    fn wi432_private_guard_allows_only_the_configured_sidecar_scope() {
        use super::lunarwing::agent::host::Host as _;
        use crate::tools::wasm::capabilities::{EndpointPattern, HttpCapability};

        let capabilities = Capabilities::default().with_http(HttpCapability::new(vec![
            EndpointPattern::host("127.0.0.1").with_path_prefix("/v1/"),
        ]));
        let mut store = StoreData::new(1024 * 1024, capabilities, HashMap::new(), Vec::new());
        store.allow_private_ips = false;

        let error = store
            .http_request(
                "POST".to_string(),
                "http://127.0.0.1:8088/v1/ocr".to_string(),
                "{}".to_string(),
                None,
                None,
            )
            .unwrap_err();
        assert!(error.contains("private/internal IP"), "{error}");

        store.scoped_http_prefix = Some("http://127.0.0.1:8088/v1/".to_string());
        let error = store
            .http_request(
                "POST".to_string(),
                "http://127.0.0.1:8088/other".to_string(),
                "{}".to_string(),
                None,
                None,
            )
            .unwrap_err();
        assert!(error.contains("host-configured service origin"), "{error}");

        store.http_interceptor = Some(Arc::new(EncodingStub {
            seen: Mutex::new(Vec::new()),
            responses: Mutex::new(VecDeque::from([HttpExchangeResponse {
                status: 200,
                headers: Vec::new(),
                body: "ok".to_string(),
            }])),
        }));
        let response = store
            .http_request(
                "POST".to_string(),
                "http://127.0.0.1:8088/v1/ocr".to_string(),
                "{}".to_string(),
                None,
                None,
            )
            .unwrap();
        assert_eq!(response.status, 200);
    }

    #[test]
    fn wi432_remote_sidecar_scope_does_not_bypass_private_guard() {
        use super::lunarwing::agent::host::Host as _;
        use crate::tools::wasm::capabilities::{EndpointPattern, HttpCapability};

        let capabilities = Capabilities::default().with_http(HttpCapability::new(vec![
            EndpointPattern::host("192.168.1.20").with_path_prefix("/v1/"),
        ]));
        let mut store = StoreData::new(1024 * 1024, capabilities, HashMap::new(), Vec::new());
        store.allow_private_ips = false;
        store.scoped_http_prefix = Some("https://192.168.1.20/v1/".to_string());

        let error = store
            .http_request(
                "POST".to_string(),
                "https://192.168.1.20/v1/ocr".to_string(),
                "{}".to_string(),
                None,
                None,
            )
            .unwrap_err();
        assert!(error.contains("private/internal IP"), "{error}");
    }

    /// WI#395 (GN-6/GN-7): the trait boundary applies one redaction over the
    /// whole guest-visible outcome — validator errors that quote injected
    /// values (e.g. an allowlist deny reason carrying the injected URL) and
    /// response headers that echo the urlencoded query-param credential (a
    /// redirect `Location`) are both scrubbed.
    #[test]
    fn guest_outcome_redaction_covers_validator_errors_and_response_headers() {
        use crate::tools::wasm::wrapper::{ResolvedHostCredential, StoreData};
        use std::collections::HashMap;

        let host_credentials = vec![ResolvedHostCredential {
            host_patterns: vec!["api.example.com".to_string()],
            headers: HashMap::new(),
            query_params: HashMap::new(),
            secret_value: "stem-9z8y7x+/==".to_string(),
            url_prefix: None,
        }];
        let store_data = StoreData::new(
            1024 * 1024,
            Capabilities::default(),
            HashMap::new(),
            host_credentials,
        );

        // GN-6: a deny reason quoting the injected URL.
        let encoded = urlencoding::encode("stem-9z8y7x+/==").to_string();
        let deny = format!(
            "HTTP not allowed: HTTP request not allowed: InvalidUrl(https://api.example.com/d?api_key={encoded})"
        );
        let redacted_err = store_data.redact_http_outcome_for_guest(Err(deny));
        let err_text = redacted_err.unwrap_err();
        assert!(!err_text.contains("stem-9z8y7x"), "{err_text}");
        assert!(!err_text.contains(&encoded), "{err_text}");
        assert!(
            err_text.contains("[REDACTED:host_credential]"),
            "{err_text}"
        );

        // GN-7: an upstream Location echo of the urlencoded secret.
        let headers_json = format!("{{\"location\":\"https://example.test/d?api_key={encoded}\"}}");
        let resp = super::lunarwing::agent::host::HttpResponse {
            status: 301,
            headers_json,
            body: Vec::new(),
        };
        let redacted = store_data.redact_http_outcome_for_guest(Ok(resp)).unwrap();
        assert!(
            !redacted.headers_json.contains("stem-9z8y7x"),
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
    }

    /// WI#395 (run-111 HA-4): the trait-boundary redaction call itself is
    /// pinned — the GN-6/GN-7 tests call the helper directly, so removing
    /// the `redact_http_outcome_for_guest` call from `Host::http_request`
    /// would pass them. A placeholder injected into the URL *path* is quoted
    /// verbatim in the allowlist deny reason (`PathNotAllowed` carries the
    /// normalized path), so a real denied request must come back redacted.
    #[test]
    fn guest_http_request_redacts_validator_error_at_trait_boundary() {
        use super::lunarwing::agent::host::Host as _;
        use crate::tools::wasm::capabilities::{Capabilities, EndpointPattern, HttpCapability};
        use crate::tools::wasm::wrapper::StoreData;
        use std::collections::HashMap;

        const SECRET: &str = "pathsecret4k3l2m";
        let mut credentials = HashMap::new();
        credentials.insert("API_TOKEN".to_string(), SECRET.to_string());
        let capabilities = Capabilities::default().with_http(HttpCapability::new(vec![
            EndpointPattern::host("api.example.com").with_path_prefix("/allowed/"),
        ]));
        let mut store_data = StoreData::new(1024 * 1024, capabilities, credentials, Vec::new());

        // The placeholder lands in the path; the deny reason quotes it.
        let url = "https://api.example.com/{API_TOKEN}/d".to_string();
        let err = store_data
            .http_request("GET".to_string(), url, "{}".to_string(), None, None)
            .unwrap_err();
        assert!(
            err.contains("HTTP not allowed"),
            "expected an allowlist denial: {err}"
        );
        assert!(!err.contains(SECRET), "{err}");
        assert!(err.contains("[REDACTED:API_TOKEN]"), "{err}");
    }

    /// WI#395 (run-111 HA-3/HA-8): the response BODY reaches the guest and
    /// can echo the injected credential — a 3xx body echoes the redirect
    /// target URL on common edges (Go, Apache, Express). An
    /// interceptor-driven 302 with the echo in both `Location` and the body
    /// must come back with both scrubbed, byte-level for the body. The
    /// secret also contains a double quote: serialized into `headers_json`
    /// it is JSON-escaped, so only per-field header redaction catches the
    /// raw echo (HA-8). The URL targets a public IP literal so the
    /// private-IP guard passes without DNS.
    #[test]
    fn guest_http_request_redacts_echoed_credential_in_headers_and_body() {
        use super::lunarwing::agent::host::Host as _;
        use crate::llm::recording::{HttpExchangeRequest, HttpExchangeResponse, HttpInterceptor};
        use crate::tools::wasm::capabilities::{Capabilities, EndpointPattern, HttpCapability};
        use crate::tools::wasm::wrapper::{ResolvedHostCredential, StoreData};
        use std::collections::HashMap;
        use std::sync::Arc;

        const SECRET: &str = "guestbody\"7c8d9e+/==";
        const SECRET_STEM: &str = "guestbody";

        #[derive(Debug)]
        struct RedirectEcho;
        #[async_trait::async_trait]
        impl HttpInterceptor for RedirectEcho {
            async fn before_request(
                &self,
                _request: &HttpExchangeRequest,
            ) -> Option<HttpExchangeResponse> {
                let encoded = urlencoding::encode(SECRET).to_string();
                let location = format!("https://example.test/mapped?api_key={encoded}");
                Some(HttpExchangeResponse {
                    status: 302,
                    headers: vec![
                        ("location".to_string(), location.clone()),
                        ("x-auth-echo".to_string(), format!("Bearer {SECRET}")),
                        ("content-type".to_string(), "text/html".to_string()),
                    ],
                    body: format!("<a href=\"{location}\">Found</a>.\n"),
                })
            }

            async fn after_response(
                &self,
                _request: &HttpExchangeRequest,
                _response: &HttpExchangeResponse,
            ) {
            }
        }

        let mut query_params = HashMap::new();
        query_params.insert("api_key".to_string(), SECRET.to_string());
        let host_credentials = vec![ResolvedHostCredential {
            host_patterns: vec!["93.184.216.34".to_string()],
            headers: HashMap::new(),
            query_params,
            secret_value: SECRET.to_string(),
            url_prefix: None,
        }];
        let capabilities =
            Capabilities::default().with_http(HttpCapability::new(vec![EndpointPattern::host(
                "93.184.216.34",
            )]));
        let mut store_data =
            StoreData::new(1024 * 1024, capabilities, HashMap::new(), host_credentials);
        store_data.http_interceptor = Some(Arc::new(RedirectEcho));

        let resp = store_data
            .http_request(
                "GET".to_string(),
                "https://93.184.216.34/mapped".to_string(),
                "{}".to_string(),
                None,
                None,
            )
            .unwrap();
        assert_eq!(resp.status, 302);

        let encoded = urlencoding::encode(SECRET).to_string();
        let body = String::from_utf8_lossy(&resp.body).to_string();
        assert!(
            !body.contains(SECRET_STEM) && !body.contains(&encoded),
            "echoed credential leaked into the guest body: {body}"
        );
        assert!(
            body.contains("[REDACTED:host_credential]"),
            "scrub marker missing from the guest body: {body}"
        );
        assert!(
            !resp.headers_json.contains(SECRET_STEM) && !resp.headers_json.contains(&encoded),
            "echoed credential leaked into the guest headers: {}",
            resp.headers_json
        );
        assert!(
            resp.headers_json.contains("[REDACTED:host_credential]"),
            "{}",
            resp.headers_json
        );
    }

    #[derive(Debug)]
    struct EncodingStub {
        seen: Mutex<Vec<Vec<(String, String)>>>,
        responses: Mutex<VecDeque<HttpExchangeResponse>>,
    }

    #[async_trait]
    impl HttpInterceptor for EncodingStub {
        async fn before_request(
            &self,
            request: &HttpExchangeRequest,
        ) -> Option<HttpExchangeResponse> {
            self.seen.lock().unwrap().push(request.headers.clone());
            Some(
                self.responses
                    .lock()
                    .unwrap()
                    .pop_front()
                    .expect("canned response"),
            )
        }

        async fn after_response(
            &self,
            _request: &HttpExchangeRequest,
            _response: &HttpExchangeResponse,
        ) {
        }
    }

    fn encoded_response(headers: &[(&str, &str)], body: &str) -> HttpExchangeResponse {
        HttpExchangeResponse {
            status: 200,
            headers: headers
                .iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect(),
            body: body.to_string(),
        }
    }

    const ENCODING_TEST_SECRET: &str = "gzipguestsecret6j7k8l+/==";

    fn encoding_test_store(
        responses: Vec<HttpExchangeResponse>,
    ) -> (super::StoreData, Arc<EncodingStub>) {
        use super::{ResolvedHostCredential, StoreData};
        use crate::tools::wasm::capabilities::{EndpointPattern, HttpCapability};

        const SECRET: &str = ENCODING_TEST_SECRET;
        let stub = Arc::new(EncodingStub {
            seen: Mutex::new(Vec::new()),
            responses: Mutex::new(responses.into()),
        });
        let capabilities = Capabilities::default().with_http(HttpCapability::new(vec![
            EndpointPattern::host("93.184.216.34"),
            EndpointPattern::host("93.184.216.35"),
        ]));
        let mut query_params = HashMap::new();
        query_params.insert("api_key".to_string(), SECRET.to_string());
        let host_credentials = vec![ResolvedHostCredential {
            host_patterns: vec!["93.184.216.34".to_string()],
            headers: HashMap::new(),
            query_params,
            secret_value: SECRET.to_string(),
            url_prefix: None,
        }];
        let mut store = StoreData::new(1024 * 1024, capabilities, HashMap::new(), host_credentials);
        store.http_interceptor = Some(Arc::clone(&stub) as Arc<dyn HttpInterceptor>);
        (store, stub)
    }

    /// HJ-1/HQ-2/HQ-3: credentialed exchanges force identity and remove TE;
    /// the next uncredentialed exchange in the SAME StoreData resets the flag.
    #[test]
    fn guest_http_request_forces_identity_and_refuses_compressed_body() {
        use super::lunarwing::agent::host::Host as _;

        let gzip = encoded_response(&[("content-encoding", "gzip")], "opaque-gzip-bytes");
        let (mut store, stub) = encoding_test_store(vec![gzip.clone(), gzip.clone()]);
        let request_headers = r#"{"Accept-Encoding":"gzip, deflate","aCcEpT-EnCoDiNg":"br","TE":"gzip","tE":"deflate","X-Custom":"keep"}"#;

        let err = store
            .http_request(
                "GET".to_string(),
                "https://93.184.216.34/mapped".to_string(),
                request_headers.to_string(),
                None,
                None,
            )
            .expect_err("compressed body on a credential-injected exchange must be refused");
        assert!(
            err.contains("encoded body cannot be inspected"),
            "unexpected refusal reason: {err}"
        );

        let seen = stub.seen.lock().unwrap().pop().unwrap();
        let accept_encoding: Vec<&(String, String)> = seen
            .iter()
            .filter(|(k, _)| k.eq_ignore_ascii_case("accept-encoding"))
            .collect();
        assert_eq!(
            accept_encoding.len(),
            1,
            "expected exactly one accept-encoding spelling sent: {seen:?}"
        );
        assert_eq!(accept_encoding[0].1, "identity", "{seen:?}");
        assert!(
            !seen.iter().any(|(k, _)| k.eq_ignore_ascii_case("te")),
            "{seen:?}"
        );
        assert!(
            seen.iter().any(|(k, v)| k == "X-Custom" && v == "keep"),
            "forcing identity must not drop unrelated headers: {seen:?}"
        );

        // A different allowlisted host has no credential, but this store has
        // just handled a credentialed exchange. A sticky |= reset must fail.
        let resp = store
            .http_request(
                "GET".to_string(),
                "https://93.184.216.35/mapped".to_string(),
                request_headers.to_string(),
                None,
                None,
            )
            .expect("an ordinary compressed exchange is the guest's own choice");
        assert_eq!(resp.status, 200);
        assert!(
            resp.headers_json.contains("gzip"),
            "ordinary exchange keeps its content-encoding: {}",
            resp.headers_json
        );
        assert_eq!(resp.body, gzip.body.as_bytes());

        let seen = stub.seen.lock().unwrap().pop().unwrap();
        assert!(
            seen.iter()
                .any(|(k, v)| k.eq_ignore_ascii_case("accept-encoding") && v == "gzip, deflate"),
            "ordinary exchange must forward the guest's accept-encoding: {seen:?}"
        );
        assert!(
            seen.iter().any(|(k, v)| k == "TE" && v == "gzip"),
            "{seen:?}"
        );
        assert!(
            seen.iter().any(|(k, v)| k == "tE" && v == "deflate"),
            "{seen:?}"
        );
        assert!(stub.responses.lock().unwrap().is_empty());
    }

    #[test]
    fn guest_http_request_checks_all_codings_and_allows_empty_bodies() {
        use super::lunarwing::agent::host::Host as _;

        let cases = [
            (encoded_response(&[("content-encoding", "gzip")], ""), false),
            (
                encoded_response(&[("Content-Encoding", " Identity, ")], "plain"),
                false,
            ),
            (
                encoded_response(&[("content-encoding", "identity, gzip")], "opaque"),
                true,
            ),
            (
                encoded_response(
                    &[
                        ("Content-Encoding", "gzip"),
                        ("content-encoding", "identity"),
                    ],
                    "opaque",
                ),
                true,
            ),
            (
                encoded_response(
                    &[
                        ("content-encoding", "gzip"),
                        ("content-encoding", "identity"),
                    ],
                    "opaque",
                ),
                true,
            ),
            (
                encoded_response(&[("Transfer-Encoding", "Chunked, ")], "plain"),
                true,
            ),
            (
                encoded_response(&[("transfer-encoding", "chunked, gzip")], "opaque"),
                true,
            ),
            (
                encoded_response(&[("transfer-encoding", "gzip, chunked")], "opaque"),
                true,
            ),
            (
                encoded_response(
                    &[
                        ("Transfer-Encoding", "gzip"),
                        ("transfer-encoding", "chunked"),
                    ],
                    "opaque",
                ),
                true,
            ),
            (
                encoded_response(
                    &[
                        ("transfer-encoding", "gzip"),
                        ("transfer-encoding", "chunked"),
                    ],
                    "opaque",
                ),
                true,
            ),
            (
                encoded_response(&[("transfer-encoding", "identity")], "plain"),
                true,
            ),
            // WI#430: hyper removes exactly one chunked layer, and only when
            // the last element of the last field is `chunked`.
            (
                encoded_response(&[("transfer-encoding", "chunked")], "plain"),
                false,
            ),
            (
                encoded_response(&[("Transfer-Encoding", "Chunked")], "plain"),
                false,
            ),
            (
                encoded_response(&[("transfer-encoding", ",chunked")], "plain"),
                false,
            ),
            (
                encoded_response(&[("transfer-encoding", ", chunked")], "plain"),
                false,
            ),
            (
                encoded_response(&[("transfer-encoding", "chunked;x=1")], "plain"),
                true,
            ),
            (
                encoded_response(
                    &[
                        ("transfer-encoding", "chunked"),
                        ("transfer-encoding", "chunked"),
                    ],
                    "opaque",
                ),
                true,
            ),
            (
                encoded_response(
                    &[("transfer-encoding", "chunked"), ("transfer-encoding", "")],
                    "opaque",
                ),
                true,
            ),
            (
                encoded_response(
                    &[("transfer-encoding", ""), ("transfer-encoding", "chunked")],
                    "plain",
                ),
                false,
            ),
        ];
        let (mut store, stub) = encoding_test_store(cases.iter().map(|(r, _)| r.clone()).collect());
        for (response, opaque) in cases {
            let outcome = store.http_request(
                "GET".to_string(),
                "https://93.184.216.34/mapped".to_string(),
                "{}".to_string(),
                None,
                None,
            );
            if opaque {
                assert!(
                    outcome
                        .unwrap_err()
                        .contains("encoded body cannot be inspected")
                );
            } else {
                assert_eq!(outcome.unwrap().body, response.body.as_bytes());
            }
        }
        assert!(stub.responses.lock().unwrap().is_empty());
    }

    #[test]
    fn guest_response_headers_preserve_duplicate_and_unreadable_codings() {
        use reqwest::header::{HeaderMap, HeaderValue};

        for (name, allowed) in [
            ("content-encoding", "identity"),
            ("transfer-encoding", "chunked"),
        ] {
            for first in [b"gzip".as_slice(), b"\xff".as_slice()] {
                let mut headers = HeaderMap::new();
                headers.append(name, HeaderValue::from_bytes(first).unwrap());
                headers.append(name, HeaderValue::from_static(allowed));
                let collected = super::guest_response_headers(&headers);
                assert_eq!(collected[name].split(", ").count(), 2);
                assert!(super::guest_body_encoding_is_opaque(
                    &serde_json::to_string(&collected).unwrap()
                ));
            }
        }
    }

    #[test]
    fn guest_response_headers_do_not_comma_join_cookies() {
        use reqwest::header::{HeaderMap, HeaderValue};

        let mut headers = HeaderMap::new();
        headers.append("set-cookie", HeaderValue::from_static("first=1; Path=/"));
        let last_cookie = "last=2; Expires=Wed, 21 Oct 2026 07:28:00 GMT";
        headers.append("set-cookie", HeaderValue::from_static(last_cookie));
        headers.append("vary", HeaderValue::from_static("Accept"));
        headers.append("vary", HeaderValue::from_static("Origin"));
        headers.append("x-opaque", HeaderValue::from_bytes(b"\xff").unwrap());
        let collected = super::guest_response_headers(&headers);
        assert_eq!(collected["set-cookie"], last_cookie);
        assert_eq!(collected["vary"], "Accept, Origin");
        assert!(!collected.contains_key("x-opaque"));
        assert!(!super::guest_body_encoding_is_opaque(
            &serde_json::to_string(&collected).unwrap()
        ));
    }

    #[tokio::test]
    async fn reqwest_response_codings_survive_collection_and_are_refused() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        // Real reqwest/hyper parsing through the production response handler:
        // duplicate fields and obs-text must survive collection. No DNS/TLS.
        for (headers, wire_body) in [
            (
                b"Content-Encoding: gzip\r\nContent-Encoding: identity\r\nContent-Length: 6\r\n"
                    .as_slice(),
                b"opaque".as_slice(),
            ),
            (
                b"Content-Encoding: \xff\r\nContent-Encoding: identity\r\nContent-Length: 6\r\n"
                    .as_slice(),
                b"opaque".as_slice(),
            ),
            (
                b"Transfer-Encoding: gzip, chunked\r\n".as_slice(),
                b"6\r\nopaque\r\n0\r\n\r\n".as_slice(),
            ),
        ] {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let address = listener.local_addr().unwrap();
            let server = tokio::spawn(async move {
                let (mut socket, _) = listener.accept().await.unwrap();
                let mut request = Vec::new();
                while !request.ends_with(b"\r\n\r\n") {
                    request.push(socket.read_u8().await.unwrap());
                }
                socket
                    .write_all(b"HTTP/1.1 200 OK\r\nConnection: close\r\n")
                    .await
                    .unwrap();
                socket.write_all(headers).await.unwrap();
                socket.write_all(b"\r\n").await.unwrap();
                socket.write_all(wire_body).await.unwrap();
            });
            let response = reqwest::Client::builder()
                .no_proxy()
                .build()
                .unwrap()
                .get(format!("http://{address}/"))
                .timeout(std::time::Duration::from_secs(5))
                .send()
                .await
                .unwrap();
            let response =
                super::collect_guest_http_response(response, 6, &super::LeakDetector::new())
                    .await
                    .unwrap();
            server.await.unwrap();
            assert_eq!(response.status, 200);
            assert_eq!(response.body, b"opaque", "hyper only removes chunk framing");
            let (mut store, _) = encoding_test_store(Vec::new());
            store.last_http_exchange_had_credentials = true;
            let err = store
                .redact_http_outcome_for_guest(Ok(response))
                .unwrap_err();
            assert!(err.contains("encoded body cannot be inspected"), "{err}");
        }
    }

    /// WI#430: a credential echo split across chunk boundaries must never
    /// reach the guest. hyper removes exactly one chunked layer, and only when
    /// the last element of the last `Transfer-Encoding` field is `chunked`;
    /// every other framing form leaves the chunk bytes in place, so the
    /// byte-level scrub cannot join the halves. The real reqwest/hyper
    /// response path is driven end to end here, and each refused case keeps
    /// both halves out of the delivered body.
    #[tokio::test]
    async fn split_credential_echo_across_chunk_framing_is_refused() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        async fn exchange(headers: &str, body: Vec<u8>) -> reqwest::Response {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let address = listener.local_addr().unwrap();
            let head = format!("HTTP/1.1 200 OK\r\nConnection: close\r\n{headers}\r\n");
            let server = tokio::spawn(async move {
                let (mut socket, _) = listener.accept().await.unwrap();
                let mut request = Vec::new();
                while !request.ends_with(b"\r\n\r\n") {
                    request.push(socket.read_u8().await.unwrap());
                }
                socket.write_all(head.as_bytes()).await.unwrap();
                socket.write_all(&body).await.unwrap();
            });
            let response = reqwest::Client::builder()
                .no_proxy()
                .build()
                .unwrap()
                .get(format!("http://{address}/"))
                .timeout(std::time::Duration::from_secs(5))
                .send()
                .await
                .unwrap();
            server.await.unwrap();
            response
        }

        fn chunk_layer(parts: &[&str]) -> Vec<u8> {
            let mut out = Vec::new();
            for part in parts {
                out.extend_from_slice(format!("{:x}\r\n{part}\r\n", part.len()).as_bytes());
            }
            out.extend_from_slice(b"0\r\n\r\n");
            out
        }

        // The credential echo is split so neither chunk holds a scrubbable
        // spelling on its own.
        let form = urlencoding::encode(ENCODING_TEST_SECRET).to_string();
        let (half1, half2) = form.split_at(form.len() / 2);
        let echo1 = format!("echo={half1}");
        let echo2 = format!("{half2};end");
        let one_layer = chunk_layer(&[&echo1, &echo2]);
        let two_layers = chunk_layer(&[&String::from_utf8_lossy(&one_layer)]);

        let mut refused: Vec<(&str, String, Vec<u8>)> = vec![
            (
                "chunked,",
                "Transfer-Encoding: chunked,\r\n".to_string(),
                one_layer.clone(),
            ),
            (
                "chunked field then empty field",
                "Transfer-Encoding: chunked\r\nTransfer-Encoding: \r\n".to_string(),
                one_layer.clone(),
            ),
            (
                "chunked, chunked over a double-chunked body",
                "Transfer-Encoding: chunked, chunked\r\n".to_string(),
                two_layers.clone(),
            ),
            (
                "two chunked fields over a double-chunked body",
                "Transfer-Encoding: chunked\r\nTransfer-Encoding: chunked\r\n".to_string(),
                two_layers.clone(),
            ),
        ];
        refused.push((
            "content-coding alongside chunked",
            "Transfer-Encoding: gzip, chunked\r\n".to_string(),
            chunk_layer(&[&echo1, &echo2]),
        ));
        refused.push((
            "identity token alongside chunked",
            "Transfer-Encoding: identity, chunked\r\n".to_string(),
            chunk_layer(&[&echo1, &echo2]),
        ));
        for (label, headers, body) in refused {
            let response = exchange(&headers, body).await;
            let response = super::collect_guest_http_response(
                response,
                1024 * 1024,
                &super::LeakDetector::new(),
            )
            .await
            .unwrap();
            let (mut store, _) = encoding_test_store(Vec::new());
            store.last_http_exchange_had_credentials = true;
            let err = store
                .redact_http_outcome_for_guest(Ok(response))
                .err()
                .unwrap_or_else(|| panic!("{label}: framing left intact was delivered"));
            assert!(
                err.contains("encoded body cannot be inspected"),
                "{label}: {err}"
            );
        }

        // Controls: hyper really de-chunks these, so the contiguous echo is
        // scrubbed in full — the complete body is asserted, not just a marker.
        let inspectable: Vec<(&str, String)> = vec![
            (
                "single chunked",
                "Transfer-Encoding: chunked\r\n".to_string(),
            ),
            (
                "mixed-case Chunked",
                "Transfer-Encoding: Chunked\r\n".to_string(),
            ),
            (",chunked", "Transfer-Encoding: ,chunked\r\n".to_string()),
            (", chunked", "Transfer-Encoding: , chunked\r\n".to_string()),
            (
                "empty field then chunked",
                "Transfer-Encoding: \r\nTransfer-Encoding: chunked\r\n".to_string(),
            ),
            (
                "chunked with whitespace",
                "Transfer-Encoding:   chunked   \r\n".to_string(),
            ),
        ];
        for (label, headers) in inspectable {
            let response = exchange(&headers, one_layer.clone()).await;
            let response = super::collect_guest_http_response(
                response,
                1024 * 1024,
                &super::LeakDetector::new(),
            )
            .await
            .unwrap();
            let (mut store, _) = encoding_test_store(Vec::new());
            store.last_http_exchange_had_credentials = true;
            let delivered = store
                .redact_http_outcome_for_guest(Ok(response))
                .unwrap_or_else(|e| panic!("{label}: {e}"));
            assert_eq!(
                delivered.body, b"echo=[REDACTED:host_credential];end",
                "{label}: the whole scrubbed body must be delivered"
            );
        }
    }

    #[test]
    fn guest_body_encoding_fails_closed_on_invalid_headers_json() {
        for invalid in ["not json", "null", "[]", r#"{"content-encoding":42}"#] {
            assert!(super::guest_body_encoding_is_opaque(invalid), "{invalid}");
        }
        assert!(!super::guest_body_encoding_is_opaque("{}"));
    }

    /// WI#395: a send failure must not echo the request URL (which carries an
    /// injected query-param credential) back to the WASM tool. The raw error
    /// Display would append `for url (...)`; `format_send_error` strips it.
    #[tokio::test]
    async fn send_error_chain_omits_credential_bearing_url() {
        use crate::tools::wasm::wrapper::format_send_error;

        // Ephemeral loopback port kept bound with accept-and-drop: the send
        // fails deterministically (no bind/drop/connect TOCTOU) and the error
        // still carries the request URL.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let closed_guard = tokio::spawn(async move {
            loop {
                let Ok((conn, _)) = listener.accept().await else {
                    return;
                };
                drop(conn);
            }
        });

        let secret = "wasm-secret-4d5e6f+/=";
        // The URL encodes the value, so the raw secret never appears in the
        // error text; the stem does (GN-2). Derived from the fixture rather
        // than spelled out: a second literal trips secret-detection (run-111
        // HA-1).
        let secret_stem = secret.trim_end_matches(['+', '/', '=']);
        let encoded = urlencoding::encode(secret).to_string();
        let url = format!("http://127.0.0.1:{port}/d?api_key={encoded}");
        let error = reqwest::Client::builder()
            .no_proxy()
            .build()
            .unwrap()
            .get(&url)
            .timeout(std::time::Duration::from_secs(5))
            .send()
            .await
            .unwrap_err();

        // Precondition: the unfixed Display output carries the URL.
        assert!(
            error.to_string().contains("for url"),
            "precondition failed: {}",
            error
        );

        let formatted = format_send_error(error);
        assert!(formatted.starts_with("HTTP request failed:"), "{formatted}");
        assert!(!formatted.contains(secret_stem), "{formatted}");
        assert!(!formatted.contains(&encoded), "{formatted}");
        assert!(!formatted.contains("api_key="), "{formatted}");
        closed_guard.abort();
    }

    #[tokio::test]
    async fn test_resolve_host_credentials_no_store() {
        use crate::tools::wasm::wrapper::resolve_host_credentials;

        let caps = Capabilities::default();
        let result = resolve_host_credentials(&caps, None, "user1", None).await;
        assert!(result.resolved.is_empty());
        assert!(result.missing_required.is_empty());
    }

    #[tokio::test]
    async fn test_resolve_host_credentials_no_http_cap() {
        use crate::tools::wasm::wrapper::resolve_host_credentials;

        let store = test_secrets_store();

        let caps = Capabilities::default();
        let result = resolve_host_credentials(&caps, Some(&store), "user1", None).await;
        assert!(result.resolved.is_empty());
        assert!(result.missing_required.is_empty());
    }

    #[tokio::test]
    async fn test_resolve_host_credentials_bearer() {
        use crate::secrets::{
            CreateSecretParams, CredentialLocation, CredentialMapping, SecretsStore,
        };
        use crate::tools::wasm::capabilities::HttpCapability;
        use crate::tools::wasm::wrapper::resolve_host_credentials;

        let store = test_secrets_store();

        store
            .create(
                "user1",
                CreateSecretParams::new("google_oauth_token", TEST_GOOGLE_OAUTH_TOKEN),
            )
            .await
            .unwrap();

        let mut credentials = HashMap::new();
        credentials.insert(
            "google_oauth_token".to_string(),
            CredentialMapping {
                secret_name: "google_oauth_token".to_string(),
                location: CredentialLocation::AuthorizationBearer,
                host_patterns: vec!["www.googleapis.com".to_string()],
                path_patterns: Vec::new(),
                optional: false,
            },
        );

        let caps = Capabilities {
            http: Some(HttpCapability {
                credentials,
                ..Default::default()
            }),
            ..Default::default()
        };

        let result = resolve_host_credentials(&caps, Some(&store), "user1", None).await;
        assert_eq!(result.resolved.len(), 1);
        assert_eq!(result.resolved[0].host_patterns, vec!["www.googleapis.com"]);
        assert_eq!(
            result.resolved[0].headers.get("Authorization"),
            Some(&format!("Bearer {TEST_GOOGLE_OAUTH_TOKEN}"))
        );
    }

    #[tokio::test]
    async fn test_resolve_host_credentials_owner_scope_bearer() {
        use crate::secrets::{
            CreateSecretParams, CredentialLocation, CredentialMapping, SecretsStore,
        };
        use crate::tools::wasm::capabilities::HttpCapability;
        use crate::tools::wasm::wrapper::resolve_host_credentials;

        let store = test_secrets_store();
        let ctx = JobContext::with_user("owner-scope", "owner-scope test", "owner-scope test");

        store
            .create(
                &ctx.user_id,
                CreateSecretParams::new("google_oauth_token", TEST_GOOGLE_OAUTH_TOKEN),
            )
            .await
            .unwrap();

        let mut credentials = HashMap::new();
        credentials.insert(
            "google_oauth_token".to_string(),
            CredentialMapping {
                secret_name: "google_oauth_token".to_string(),
                location: CredentialLocation::AuthorizationBearer,
                host_patterns: vec!["www.googleapis.com".to_string()],
                path_patterns: Vec::new(),
                optional: false,
            },
        );

        let caps = Capabilities {
            http: Some(HttpCapability {
                credentials,
                ..Default::default()
            }),
            ..Default::default()
        };

        let result = resolve_host_credentials(&caps, Some(&store), &ctx.user_id, None).await;
        assert_eq!(result.resolved.len(), 1);
        assert_eq!(
            result.resolved[0].headers.get("Authorization"),
            Some(&format!("Bearer {TEST_GOOGLE_OAUTH_TOKEN}"))
        );
    }

    #[tokio::test]
    async fn test_execute_resolves_host_credentials_from_owner_scope_context() {
        use crate::secrets::{CredentialLocation, CredentialMapping};
        use crate::tools::wasm::capabilities::HttpCapability;

        let runtime = Arc::new(WasmToolRuntime::new(WasmRuntimeConfig::for_testing()).unwrap());
        let prepared = runtime
            .prepare("search", b"\0asm\x0d\0\x01\0", None)
            .await
            .unwrap();
        let store = Arc::new(RecordingSecretsStore::new());
        let ctx = JobContext::with_user("owner-scope", "owner-scope test", "owner-scope test");

        store
            .create(
                &ctx.user_id,
                CreateSecretParams::new("google_oauth_token", TEST_GOOGLE_OAUTH_TOKEN),
            )
            .await
            .unwrap();

        let mut credentials = HashMap::new();
        credentials.insert(
            "google_oauth_token".to_string(),
            CredentialMapping {
                secret_name: "google_oauth_token".to_string(),
                location: CredentialLocation::AuthorizationBearer,
                host_patterns: vec!["www.googleapis.com".to_string()],
                path_patterns: Vec::new(),
                optional: false,
            },
        );

        let caps = Capabilities {
            http: Some(HttpCapability {
                credentials,
                ..Default::default()
            }),
            ..Default::default()
        };

        let wrapper = super::WasmToolWrapper::new(Arc::clone(&runtime), prepared, caps)
            .with_secrets_store(store.clone());
        let result = wrapper.execute(serde_json::json!({}), &ctx).await;
        assert!(result.is_err());

        let lookups = store.decrypted_lookups();
        assert!(lookups.contains(&("owner-scope".to_string(), "google_oauth_token".to_string())));
        assert!(!lookups.contains(&("default".to_string(), "google_oauth_token".to_string())));
    }

    #[tokio::test]
    async fn test_resolve_host_credentials_missing_secret() {
        use crate::secrets::{CredentialLocation, CredentialMapping};
        use crate::tools::wasm::capabilities::HttpCapability;
        use crate::tools::wasm::wrapper::resolve_host_credentials;

        let store = test_secrets_store();

        // No secret stored, should silently skip
        let mut credentials = HashMap::new();
        credentials.insert(
            "missing_token".to_string(),
            CredentialMapping {
                secret_name: "missing_token".to_string(),
                location: CredentialLocation::AuthorizationBearer,
                host_patterns: vec!["api.example.com".to_string()],
                path_patterns: Vec::new(),
                optional: false,
            },
        );

        let caps = Capabilities {
            http: Some(HttpCapability {
                credentials,
                ..Default::default()
            }),
            ..Default::default()
        };

        let result = resolve_host_credentials(&caps, Some(&store), "user1", None).await;
        assert!(result.resolved.is_empty());
        assert_eq!(result.missing_required, vec!["missing_token".to_string()]);
    }

    #[tokio::test]
    async fn test_resolve_host_credentials_skips_refresh_when_not_expired() {
        use crate::secrets::{
            CreateSecretParams, CredentialLocation, CredentialMapping, SecretsStore,
        };
        use crate::tools::wasm::capabilities::HttpCapability;
        use crate::tools::wasm::wrapper::{OAuthRefreshConfig, resolve_host_credentials};

        let store = test_secrets_store();

        // Store a token that expires 2 hours from now (well within buffer)
        let expires_at = chrono::Utc::now() + chrono::Duration::hours(2);
        store
            .create(
                "user1",
                CreateSecretParams::new("google_oauth_token", TEST_GOOGLE_OAUTH_FRESH)
                    .with_expiry(expires_at),
            )
            .await
            .unwrap();

        let mut credentials = HashMap::new();
        credentials.insert(
            "google_oauth_token".to_string(),
            CredentialMapping {
                secret_name: "google_oauth_token".to_string(),
                location: CredentialLocation::AuthorizationBearer,
                host_patterns: vec!["www.googleapis.com".to_string()],
                path_patterns: Vec::new(),
                optional: false,
            },
        );

        let caps = Capabilities {
            http: Some(HttpCapability {
                credentials,
                ..Default::default()
            }),
            ..Default::default()
        };

        let oauth_config = OAuthRefreshConfig {
            token_url: "https://oauth2.googleapis.com/token".to_string(),
            client_id: TEST_OAUTH_CLIENT_ID.to_string(),
            client_secret: Some(TEST_OAUTH_CLIENT_SECRET.to_string()),
            exchange_proxy_url: None,
            gateway_token: None,
            secret_name: "google_oauth_token".to_string(),
            provider: Some("google".to_string()),
        };

        // Should resolve the existing fresh token without attempting refresh
        let result =
            resolve_host_credentials(&caps, Some(&store), "user1", Some(&oauth_config)).await;
        assert_eq!(result.resolved.len(), 1);
        assert_eq!(
            result.resolved[0].headers.get("Authorization"),
            Some(&format!("Bearer {TEST_GOOGLE_OAUTH_FRESH}"))
        );
    }

    #[tokio::test]
    async fn test_resolve_host_credentials_skips_refresh_no_config() {
        use crate::secrets::{
            CreateSecretParams, CredentialLocation, CredentialMapping, SecretsStore,
        };
        use crate::tools::wasm::capabilities::HttpCapability;
        use crate::tools::wasm::wrapper::resolve_host_credentials;

        let store = test_secrets_store();

        // Store an expired token
        let expires_at = chrono::Utc::now() - chrono::Duration::hours(1);
        store
            .create(
                "user1",
                CreateSecretParams::new("my_token", "expired-value").with_expiry(expires_at),
            )
            .await
            .unwrap();

        let mut credentials = HashMap::new();
        credentials.insert(
            "my_token".to_string(),
            CredentialMapping {
                secret_name: "my_token".to_string(),
                location: CredentialLocation::AuthorizationBearer,
                host_patterns: vec!["api.example.com".to_string()],
                path_patterns: Vec::new(),
                optional: false,
            },
        );

        let caps = Capabilities {
            http: Some(HttpCapability {
                credentials,
                ..Default::default()
            }),
            ..Default::default()
        };

        // No OAuth config, expired token can't be resolved (get_decrypted returns Expired)
        let result = resolve_host_credentials(&caps, Some(&store), "user1", None).await;
        assert!(result.resolved.is_empty());
        assert_eq!(result.missing_required, vec!["my_token".to_string()]);
    }

    #[tokio::test]
    async fn test_resolve_host_credentials_skips_refresh_no_expires_at() {
        use crate::secrets::{
            CreateSecretParams, CredentialLocation, CredentialMapping, SecretsStore,
        };
        use crate::tools::wasm::capabilities::HttpCapability;
        use crate::tools::wasm::wrapper::{OAuthRefreshConfig, resolve_host_credentials};

        let store = test_secrets_store();

        // Legacy token: no expires_at set
        store
            .create(
                "user1",
                CreateSecretParams::new("google_oauth_token", TEST_GOOGLE_OAUTH_LEGACY),
            )
            .await
            .unwrap();

        let mut credentials = HashMap::new();
        credentials.insert(
            "google_oauth_token".to_string(),
            CredentialMapping {
                secret_name: "google_oauth_token".to_string(),
                location: CredentialLocation::AuthorizationBearer,
                host_patterns: vec!["www.googleapis.com".to_string()],
                path_patterns: Vec::new(),
                optional: false,
            },
        );

        let caps = Capabilities {
            http: Some(HttpCapability {
                credentials,
                ..Default::default()
            }),
            ..Default::default()
        };

        let oauth_config = OAuthRefreshConfig {
            token_url: "https://oauth2.googleapis.com/token".to_string(),
            client_id: TEST_OAUTH_CLIENT_ID.to_string(),
            client_secret: Some(TEST_OAUTH_CLIENT_SECRET.to_string()),
            exchange_proxy_url: None,
            gateway_token: None,
            secret_name: "google_oauth_token".to_string(),
            provider: Some("google".to_string()),
        };

        // Should use the legacy token directly without attempting refresh
        let result =
            resolve_host_credentials(&caps, Some(&store), "user1", Some(&oauth_config)).await;
        assert_eq!(result.resolved.len(), 1);
        assert_eq!(
            result.resolved[0].headers.get("Authorization"),
            Some(&format!("Bearer {TEST_GOOGLE_OAUTH_LEGACY}"))
        );
    }

    #[tokio::test]
    async fn test_resolve_host_credentials_refreshes_via_proxy_without_direct_token_url_validation()
    {
        use crate::secrets::{
            CreateSecretParams, CredentialLocation, CredentialMapping, SecretsStore,
        };
        use crate::tools::wasm::capabilities::HttpCapability;
        use crate::tools::wasm::wrapper::{OAuthRefreshConfig, resolve_host_credentials};

        let proxy = MockProxyServer::start().await;
        let store = test_secrets_store();

        store
            .create(
                "user1",
                CreateSecretParams::new("google_oauth_token", "expired-access-token")
                    .with_expiry(chrono::Utc::now() - chrono::Duration::hours(1)),
            )
            .await
            .unwrap();
        store
            .create(
                "user1",
                CreateSecretParams::new("google_oauth_token_refresh_token", "stored-refresh-token"),
            )
            .await
            .unwrap();

        let mut credentials = HashMap::new();
        credentials.insert(
            "google_oauth_token".to_string(),
            CredentialMapping {
                secret_name: "google_oauth_token".to_string(),
                location: CredentialLocation::AuthorizationBearer,
                host_patterns: vec!["www.googleapis.com".to_string()],
                path_patterns: Vec::new(),
                optional: false,
            },
        );

        let caps = Capabilities {
            http: Some(HttpCapability {
                credentials,
                ..Default::default()
            }),
            ..Default::default()
        };

        let oauth_config = OAuthRefreshConfig {
            token_url: "http://127.0.0.1:9/provider-token-endpoint".to_string(),
            client_id: "hosted-google-client-id".to_string(),
            client_secret: None,
            exchange_proxy_url: Some(proxy.base_url()),
            gateway_token: Some("gateway-test-token".to_string()),
            secret_name: "google_oauth_token".to_string(),
            provider: Some("google".to_string()),
        };

        let resolved =
            resolve_host_credentials(&caps, Some(&store), "user1", Some(&oauth_config)).await;
        assert_eq!(resolved.resolved.len(), 1);
        assert_eq!(
            resolved.resolved[0].headers.get("Authorization"),
            Some(&"Bearer mock-refreshed-access-token".to_string())
        );

        let access_secret = store.get("user1", "google_oauth_token").await.unwrap();
        assert!(
            access_secret
                .expires_at
                .expect("refreshed access token expiry")
                > chrono::Utc::now()
        );
        let access_value = store
            .get_decrypted("user1", "google_oauth_token")
            .await
            .unwrap();
        assert_eq!(access_value.expose(), "mock-refreshed-access-token");

        let refresh_value = store
            .get_decrypted("user1", "google_oauth_token_refresh_token")
            .await
            .unwrap();
        assert_eq!(refresh_value.expose(), "mock-rotated-refresh-token");

        let requests = proxy.requests().await;
        assert_eq!(requests.len(), 1);
        assert_eq!(
            requests[0].authorization.as_deref(),
            Some("Bearer gateway-test-token")
        );
        assert_eq!(
            requests[0].form.get("client_id").map(String::as_str),
            Some("hosted-google-client-id")
        );
        assert_eq!(
            requests[0].form.get("token_url").map(String::as_str),
            Some("http://127.0.0.1:9/provider-token-endpoint")
        );
        assert_eq!(
            requests[0].form.get("refresh_token").map(String::as_str),
            Some("stored-refresh-token")
        );
        assert_eq!(
            requests[0].form.get("provider").map(String::as_str),
            Some("google")
        );
        assert!(!requests[0].form.contains_key("client_secret"));

        proxy.shutdown().await;
    }

    #[tokio::test]
    async fn test_resolve_host_credentials_skips_refresh_token_lookup_without_gateway_token() {
        use crate::secrets::{
            CreateSecretParams, CredentialLocation, CredentialMapping, SecretsStore,
        };
        use crate::tools::wasm::capabilities::HttpCapability;
        use crate::tools::wasm::wrapper::{OAuthRefreshConfig, resolve_host_credentials};

        let store = RecordingSecretsStore::new();

        store
            .create(
                "user1",
                CreateSecretParams::new("google_oauth_token", "expired-access-token")
                    .with_expiry(chrono::Utc::now() - chrono::Duration::hours(1)),
            )
            .await
            .unwrap();
        store
            .create(
                "user1",
                CreateSecretParams::new("google_oauth_token_refresh_token", "stored-refresh-token"),
            )
            .await
            .unwrap();

        let mut credentials = HashMap::new();
        credentials.insert(
            "google_oauth_token".to_string(),
            CredentialMapping {
                secret_name: "google_oauth_token".to_string(),
                location: CredentialLocation::AuthorizationBearer,
                host_patterns: vec!["www.googleapis.com".to_string()],
                path_patterns: Vec::new(),
                optional: false,
            },
        );

        let caps = Capabilities {
            http: Some(HttpCapability {
                credentials,
                ..Default::default()
            }),
            ..Default::default()
        };

        let oauth_config = OAuthRefreshConfig {
            token_url: "https://oauth2.googleapis.com/token".to_string(),
            client_id: "hosted-google-client-id".to_string(),
            client_secret: None,
            exchange_proxy_url: Some("https://compose-api.example.com".to_string()),
            gateway_token: None,
            secret_name: "google_oauth_token".to_string(),
            provider: Some("google".to_string()),
        };

        let resolved =
            resolve_host_credentials(&caps, Some(&store), "user1", Some(&oauth_config)).await;
        assert!(resolved.resolved.is_empty());
        assert_eq!(
            resolved.missing_required,
            vec!["google_oauth_token".to_string()]
        );

        let lookups = store.decrypted_lookups();
        assert!(lookups.contains(&("user1".to_string(), "google_oauth_token".to_string())));
        assert!(!lookups.contains(&(
            "user1".to_string(),
            "google_oauth_token_refresh_token".to_string(),
        )));
    }

    #[tokio::test]
    async fn test_resolve_host_credentials_skips_refresh_token_lookup_for_invalid_direct_token_url()
    {
        use crate::secrets::{
            CreateSecretParams, CredentialLocation, CredentialMapping, SecretsStore,
        };
        use crate::tools::wasm::capabilities::HttpCapability;
        use crate::tools::wasm::wrapper::{OAuthRefreshConfig, resolve_host_credentials};

        let store = RecordingSecretsStore::new();

        store
            .create(
                "user1",
                CreateSecretParams::new("google_oauth_token", "expired-access-token")
                    .with_expiry(chrono::Utc::now() - chrono::Duration::hours(1)),
            )
            .await
            .unwrap();
        store
            .create(
                "user1",
                CreateSecretParams::new("google_oauth_token_refresh_token", "stored-refresh-token"),
            )
            .await
            .unwrap();

        let mut credentials = HashMap::new();
        credentials.insert(
            "google_oauth_token".to_string(),
            CredentialMapping {
                secret_name: "google_oauth_token".to_string(),
                location: CredentialLocation::AuthorizationBearer,
                host_patterns: vec!["www.googleapis.com".to_string()],
                path_patterns: Vec::new(),
                optional: false,
            },
        );

        let caps = Capabilities {
            http: Some(HttpCapability {
                credentials,
                ..Default::default()
            }),
            ..Default::default()
        };

        let oauth_config = OAuthRefreshConfig {
            token_url: "http://127.0.0.1:9/provider-token-endpoint".to_string(),
            client_id: TEST_OAUTH_CLIENT_ID.to_string(),
            client_secret: Some(TEST_OAUTH_CLIENT_SECRET.to_string()),
            exchange_proxy_url: None,
            gateway_token: None,
            secret_name: "google_oauth_token".to_string(),
            provider: Some("google".to_string()),
        };

        let resolved =
            resolve_host_credentials(&caps, Some(&store), "user1", Some(&oauth_config)).await;
        assert!(resolved.resolved.is_empty());
        assert_eq!(
            resolved.missing_required,
            vec!["google_oauth_token".to_string()]
        );

        let lookups = store.decrypted_lookups();
        assert!(lookups.contains(&("user1".to_string(), "google_oauth_token".to_string())));
        assert!(!lookups.contains(&(
            "user1".to_string(),
            "google_oauth_token_refresh_token".to_string(),
        )));
    }

    #[test]
    fn test_is_private_ip_v4() {
        use std::net::IpAddr;
        // Private ranges
        assert!(super::is_private_ip("127.0.0.1".parse::<IpAddr>().unwrap()));
        assert!(super::is_private_ip("10.0.0.1".parse::<IpAddr>().unwrap()));
        assert!(super::is_private_ip(
            "172.16.0.1".parse::<IpAddr>().unwrap()
        ));
        assert!(super::is_private_ip(
            "192.168.1.1".parse::<IpAddr>().unwrap()
        ));
        assert!(super::is_private_ip(
            "169.254.1.1".parse::<IpAddr>().unwrap()
        ));
        assert!(super::is_private_ip("0.0.0.0".parse::<IpAddr>().unwrap()));
        // CGNAT
        assert!(super::is_private_ip(
            "100.64.0.1".parse::<IpAddr>().unwrap()
        ));

        // Public IPs
        assert!(!super::is_private_ip("8.8.8.8".parse::<IpAddr>().unwrap()));
        assert!(!super::is_private_ip("1.1.1.1".parse::<IpAddr>().unwrap()));
        assert!(!super::is_private_ip(
            "93.184.216.34".parse::<IpAddr>().unwrap()
        ));
    }

    #[test]
    fn test_is_private_ip_v6() {
        use std::net::IpAddr;
        assert!(super::is_private_ip("::1".parse::<IpAddr>().unwrap()));
        assert!(super::is_private_ip("::".parse::<IpAddr>().unwrap()));
        assert!(super::is_private_ip("fc00::1".parse::<IpAddr>().unwrap()));
        assert!(super::is_private_ip("fe80::1".parse::<IpAddr>().unwrap()));

        // Public
        assert!(!super::is_private_ip(
            "2606:4700::1111".parse::<IpAddr>().unwrap()
        ));
    }

    #[test]
    fn test_reject_private_ip_loopback() {
        let result = super::vet_http_target("https://127.0.0.1:8080/api");
        assert!(result.is_err());
        let error = result.err().expect("loopback must be refused");
        assert!(error.contains("private/internal IP"));
    }

    #[test]
    fn test_reject_private_ip_internal() {
        let result = super::vet_http_target("https://192.168.1.1/admin");
        assert!(result.is_err());
    }

    #[test]
    fn test_reject_private_ip_public_ok() {
        // 8.8.8.8 (Google DNS) is public
        let result = super::vet_http_target("https://8.8.8.8/dns-query");
        assert!(result.is_ok());
    }

    #[tokio::test]
    async fn test_untyped_override_preserves_extracted_discovery_schema() {
        let typed_schema = serde_json::json!({
            "type": "object",
            "properties": {
                "values": {
                    "type": ["array", "null"],
                    "items": { "type": "array" }
                }
            }
        });

        let runtime = Arc::new(WasmToolRuntime::new(WasmRuntimeConfig::for_testing()).unwrap()); // safety: test-only setup
        let mut prepared = runtime
            .prepare("sheets", b"\0asm\x0d\0\x01\0", None)
            .await
            .unwrap(); // safety: test-only setup
        Arc::get_mut(&mut prepared).unwrap().schema = typed_schema.clone(); // safety: test-only setup

        let wrapper =
            super::WasmToolWrapper::new(Arc::clone(&runtime), prepared, Capabilities::default())
                .with_schema(serde_json::json!({
                    "type": "object",
                    "properties": {},
                    "additionalProperties": true
                }));

        #[rustfmt::skip]
        assert_eq!( // safety: test-only assertion
            wrapper.parameters_schema(),
            serde_json::json!({
                "type": "object",
                "properties": {},
                "additionalProperties": true
            })
        );
        assert_eq!(wrapper.discovery_schema(), typed_schema); // safety: test-only assertion
    }

    #[test]
    fn test_build_tool_usage_hint_detects_nullable_container_properties() {
        let schema = serde_json::json!({
            "type": "object",
            "properties": {
                "requests": {
                    "type": ["array", "null"],
                    "items": { "type": "object" }
                }
            }
        });

        let hint = super::build_tool_usage_hint("google_docs", &schema);

        assert!(hint.contains("native JSON arrays/objects")); // safety: test-only assertion
    }

    /// Regression test: leak scan must run on raw headers (before credential
    /// injection), not after. If it ran post-injection, the host-injected
    /// API token would trigger a Block and reject the tool's own legitimate
    /// outbound request.
    #[test]
    fn test_leak_scan_runs_before_credential_injection() {
        use crate::safety::LeakDetector;

        // Simulate pre-injection headers: WASM only sees the placeholder, not the real token.
        let raw_headers: Vec<(String, String)> = vec![
            (
                "Authorization".to_string(),
                "Bearer {BOT_TOKEN}".to_string(),
            ),
            ("Content-Type".to_string(), "application/json".to_string()),
        ];

        let detector = LeakDetector::new();

        // Pre-injection scan should pass — placeholders are not secrets.
        let pre_result =
            detector.scan_http_request("https://api.example.com/send", &raw_headers, None);
        assert!(
            pre_result.is_ok(),
            "Leak scan on pre-injection headers should pass, but got: {:?}",
            pre_result
        );

        // Post-injection headers would contain a real API token.
        let post_injection_headers: Vec<(String, String)> = vec![
            (
                "Authorization".to_string(),
                "Bearer xoxb-1234567890-abcdefghij".to_string(),
            ),
            ("Content-Type".to_string(), "application/json".to_string()),
        ];

        // Post-injection scan WOULD block — this is the false positive
        // that the pre-injection ordering prevents.
        let post_result = detector.scan_http_request(
            "https://api.example.com/send",
            &post_injection_headers,
            None,
        );
        assert!(
            post_result.is_err(),
            "Leak scan on post-injection headers should block the API token"
        );
    }

    #[tokio::test]
    async fn test_resolve_host_credentials_fallback_to_default_user() {
        use crate::secrets::{CredentialLocation, CredentialMapping, SecretsStore};
        use crate::tools::wasm::capabilities::HttpCapability;
        use crate::tools::wasm::wrapper::resolve_host_credentials;

        let store = test_secrets_store();

        // Store a token under the "default" global user
        store
            .create(
                "default",
                crate::secrets::CreateSecretParams::new("google_oauth_token", "global_token_value"),
            )
            .await
            .expect("Failed to store global token"); // safety: test code only

        // Create capabilities requiring this credential
        let mut creds = std::collections::HashMap::new();
        creds.insert(
            "google_oauth_token".to_string(),
            CredentialMapping {
                secret_name: "google_oauth_token".to_string(),
                location: CredentialLocation::AuthorizationBearer,
                host_patterns: vec!["sheets.googleapis.com".to_string()],
                path_patterns: Vec::new(),
                optional: false,
            },
        );
        let caps = Capabilities {
            http: Some(HttpCapability {
                allowlist: vec![],
                credentials: creds,
                rate_limit: crate::tools::wasm::capabilities::RateLimitConfig::default(),
                max_request_bytes: 1024 * 1024,
                max_response_bytes: 10 * 1024 * 1024,
                timeout: std::time::Duration::from_secs(30),
            }),
            ..Default::default()
        };

        // Resolve credentials for a different user (routine context).
        // WASM tool credential resolution must not borrow the default scope.
        let result = resolve_host_credentials(&caps, Some(&store), "routine_user_123", None).await;

        assert!(result.resolved.is_empty(), "must not fallback to default"); // safety: test code only
        assert_eq!(
            result.missing_required,
            vec!["google_oauth_token".to_string()]
        );
    }

    fn test_capabilities_with_google_oauth() -> Capabilities {
        use crate::secrets::{CredentialLocation, CredentialMapping};
        use crate::tools::wasm::capabilities::HttpCapability;

        let mut creds = std::collections::HashMap::new();
        creds.insert(
            "google_oauth_token".to_string(),
            CredentialMapping {
                secret_name: "google_oauth_token".to_string(),
                location: CredentialLocation::AuthorizationBearer,
                host_patterns: vec!["sheets.googleapis.com".to_string()],
                path_patterns: Vec::new(),
                optional: false,
            },
        );
        Capabilities {
            http: Some(HttpCapability {
                allowlist: vec![],
                credentials: creds,
                rate_limit: crate::tools::wasm::capabilities::RateLimitConfig::default(),
                max_request_bytes: 1024 * 1024,
                max_response_bytes: 10 * 1024 * 1024,
                timeout: std::time::Duration::from_secs(30),
            }),
            ..Default::default()
        }
    }

    #[tokio::test]
    async fn test_resolve_host_credentials_prefers_user_specific_over_default() {
        use crate::secrets::SecretsStore;
        use crate::tools::wasm::wrapper::resolve_host_credentials;

        let store = test_secrets_store();

        // Store token under "default" (global)
        store
            .create(
                "default",
                crate::secrets::CreateSecretParams::new("google_oauth_token", "global_token"),
            )
            .await
            .expect("Failed to store global token"); // safety: test code only

        // Store token under user_123 (user-specific)
        store
            .create(
                "user_123",
                crate::secrets::CreateSecretParams::new(
                    "google_oauth_token",
                    "user_specific_token",
                ),
            )
            .await
            .expect("Failed to store user token"); // safety: test code only

        // Create capabilities
        let caps = test_capabilities_with_google_oauth();

        // Resolve credentials for user_123
        // Should prefer user_123's token over default
        let result = resolve_host_credentials(&caps, Some(&store), "user_123", None).await;

        assert!(!result.resolved.is_empty(), "has user credentials"); // safety: test code only
        assert_eq!(
            result.resolved[0].secret_value, "user_specific_token",
            "user token"
        ); // safety: test code only
    }

    #[tokio::test]
    async fn test_resolve_host_credentials_no_fallback_when_already_default() {
        use crate::secrets::SecretsStore;
        use crate::tools::wasm::wrapper::resolve_host_credentials;

        let store = test_secrets_store();

        // Only store token under "default" (not a duplicate)
        store
            .create(
                "default",
                crate::secrets::CreateSecretParams::new("google_oauth_token", "default_token"),
            )
            .await
            .expect("Failed to store default token"); // safety: test code only

        // Create capabilities
        let caps = test_capabilities_with_google_oauth();

        // Resolve credentials for "default" user
        // Should NOT attempt fallback (already looking up default)
        let result = resolve_host_credentials(&caps, Some(&store), "default", None).await;

        assert!(!result.resolved.is_empty(), "Should find default token"); // safety: test code only
        assert_eq!(result.resolved[0].secret_value, "default_token"); // safety: test code only
    }

    #[tokio::test]
    async fn test_resolve_host_credentials_missing_secret_warns() {
        use crate::tools::wasm::wrapper::resolve_host_credentials;

        let store = test_secrets_store();

        // Don't store any token

        // Create capabilities expecting a credential
        let caps = test_capabilities_with_google_oauth();

        // Resolve credentials when neither user nor default has the token
        let result = resolve_host_credentials(&caps, Some(&store), "user_456", None).await;

        // Should return empty since credential can't be found anywhere
        assert!(result.resolved.is_empty(), "no credentials found"); // safety: test code only
        assert_eq!(
            result.missing_required,
            vec!["google_oauth_token".to_string()]
        );
    }

    #[test]
    fn test_gitlab_config_uses_direct_workspace_preload() {
        let config_path = [super::GITLAB_CONFIG_PATH.to_string()];
        assert!(super::uses_direct_gitlab_config_preload(
            "gitlab",
            &config_path
        ));
        assert!(super::uses_direct_gitlab_config_preload(
            "gitlab-tool",
            &config_path
        ));
        assert!(!super::uses_direct_gitlab_config_preload(
            "another-tool",
            &config_path
        ));
        assert!(!super::uses_direct_gitlab_config_preload(
            "gitlab",
            &["config/".to_string()]
        ));
        assert!(!super::uses_direct_gitlab_config_preload(
            "gitlab",
            &[super::GITLAB_CONFIG_PATH.to_string(), "notes/".to_string()]
        ));
        assert!(!super::uses_direct_gitlab_config_preload("gitlab", &[]));
    }

    /// WI#817 manual live check: which server does the tool actually ask?
    ///
    /// Run against a base dir provisioned by mt-admin (or a stub that copies
    /// its output):
    ///
    /// ```bash
    /// WI817_LIVE_BASE_DIR=/path/to/state \
    /// WI817_LIVE_TOKEN=<gotify application token> \
    ///   cargo test --lib -- tools::wasm::wrapper::tests::wi817_live_gotify_target \
    ///   -- --ignored --nocapture
    /// ```
    ///
    /// Prints the resolved server and the HTTP outcome and fails when the
    /// server is unreachable or rejects the message.
    #[tokio::test]
    #[ignore = "manual live check; needs a provisioned base dir and a Gotify token"]
    async fn wi817_live_gotify_target() {
        let base_dir = std::env::var("WI817_LIVE_BASE_DIR")
            .expect("set WI817_LIVE_BASE_DIR to a base dir provisioned by mt-admin"); // safety: manual test only
        let token =
            std::env::var("WI817_LIVE_TOKEN").expect("set WI817_LIVE_TOKEN to a Gotify app token"); // safety: manual test only
        let base_dir = std::path::PathBuf::from(base_dir);

        let content =
            super::read_host_provisioned_workspace_config(&base_dir, super::GOTIFY_CONFIG_PATH)
                .expect("config/gotify.json missing under the supplied base dir"); // safety: manual test only
        let config: serde_json::Value =
            serde_json::from_str(&content).expect("config/gotify.json did not parse"); // safety: manual test only
        let base_url = config
            .get("url")
            .and_then(|value| value.as_str())
            .expect("config/gotify.json has no url"); // safety: manual test only
        let title = config
            .get("title")
            .and_then(|value| value.as_str())
            .unwrap_or("LunarWing");
        let url = format!("{}/message", base_url.trim_end_matches('/'));
        let host = url::Url::parse(&url)
            .ok()
            .and_then(|parsed| parsed.host_str().map(str::to_string))
            .unwrap_or_default();
        println!("WI817 live check: asking {host} at {url} (title {title})");

        let payload = serde_json::json!({
            "title": title,
            "message": "reading path check",
            "priority": 1,
        });

        let response = reqwest::Client::new()
            .post(&url)
            .header("Content-Type", "application/json")
            .header("X-Gotify-Key", token)
            .body(payload.to_string())
            .timeout(std::time::Duration::from_secs(10))
            .send()
            .await
            .expect("request to the configured Gotify server failed"); // safety: manual test only
        let status = response.status();
        let body = response.text().await.unwrap_or_default();
        println!("WI817 live check: {host} answered HTTP {status}: {body}");
        assert!(status.is_success(), "Gotify rejected the message: {status}");
    }

    /// WI#831 (AJB-2) live notification check through the tool component.
    ///
    /// Unlike [`wi817_live_gotify_target`], which only POSTs with curl
    /// semantics, this runs the real gotify WASM component through the
    /// wrapper: the on-disk `config/gotify.json` merge, the capability
    /// allowlist, and the `gotify_app_token` credential injection all have to
    /// agree for the notification to be accepted. The merge reads
    /// `LUNARWING_BASE_DIR` exactly as the daemon does, so point the process
    /// at a provisioned test tenant's base dir. The test only reads the
    /// provisioned config there; its workspace database is temporary.
    ///
    /// ```bash
    /// LUNARWING_BASE_DIR=/path/to/state \
    /// WI831_LIVE_TOKEN=<gotify application token> \
    /// WI831_LIVE_WASM=/path/to/gotify-tool.wasm \
    ///   cargo test --lib -- tools::wasm::wrapper::tests::wi831_live_gotify_notification \
    ///   -- --ignored --nocapture
    /// ```
    ///
    /// Set `WASM_HTTP_ALLOW_PRIVATE_IPS=1` when the configured URL is a
    /// private or loopback host. Prints the server asked and the HTTP
    /// outcome; fails when the tool reports an error.
    #[cfg(feature = "libsql")]
    #[tokio::test]
    #[ignore = "manual live check; needs a provisioned base dir, a Gotify token, and the built tool"]
    async fn wi831_live_gotify_notification() {
        use crate::secrets::{
            CreateSecretParams, CredentialLocation, CredentialMapping, SecretsStore,
        };
        use crate::tools::wasm::capabilities::{
            Capabilities, EndpointPattern, HttpCapability, SecretsCapability, WorkspaceCapability,
        };

        let base_dir = crate::bootstrap::lunarwing_base_dir();
        let token =
            std::env::var("WI831_LIVE_TOKEN").expect("set WI831_LIVE_TOKEN to a Gotify app token"); // safety: manual test only
        let wasm_path = std::path::PathBuf::from(
            std::env::var("WI831_LIVE_WASM").expect("set WI831_LIVE_WASM to gotify-tool.wasm"), // safety: manual test only
        );
        println!("WI831 live check: base dir {}", base_dir.display());

        let content =
            super::read_host_provisioned_workspace_config(&base_dir, super::GOTIFY_CONFIG_PATH)
                .expect("config/gotify.json missing under the supplied base dir"); // safety: manual test only
        let config: serde_json::Value =
            serde_json::from_str(&content).expect("config/gotify.json did not parse"); // safety: manual test only
        let base_url = config
            .get("url")
            .and_then(|value| value.as_str())
            .expect("config/gotify.json has no url") // safety: manual test only
            .trim_end_matches('/')
            .to_string();
        let host = url::Url::parse(&base_url)
            .ok()
            .and_then(|parsed| parsed.host_str().map(str::to_string))
            .expect("config/gotify.json url has no host"); // safety: manual test only
        println!("WI831 live check: tool will ask {host} ({base_url}/message)");

        let wasm_bytes = std::fs::read(&wasm_path).expect("failed to read the tool component"); // safety: manual test only
        // The real component needs more than for_testing()'s 1 MB floor.
        let mut runtime_config = WasmRuntimeConfig::for_testing();
        runtime_config.default_limits = runtime_config
            .default_limits
            .with_memory(64 * 1024 * 1024)
            .with_fuel(500_000_000);
        let runtime = Arc::new(
            WasmToolRuntime::new(runtime_config).expect("WASM runtime should initialize"), // safety: manual test only
        );
        let prepared = runtime
            .prepare("gotify-tool", &wasm_bytes, None)
            .await
            .expect("gotify component should prepare"); // safety: manual test only

        let store = test_secrets_store();
        store
            .create(
                "wi831-live",
                CreateSecretParams::new("gotify_app_token", token),
            )
            .await
            .expect("failed to store the token"); // safety: manual test only

        let (db, _db_dir) = crate::testing::test_db().await;
        let workspace = Arc::new(crate::workspace::Workspace::new_with_db("wi831-live", db));

        let mut credentials = HashMap::new();
        credentials.insert(
            "gotify_app_token".to_string(),
            CredentialMapping {
                secret_name: "gotify_app_token".to_string(),
                location: CredentialLocation::Header {
                    name: "X-Gotify-Key".to_string(),
                    prefix: None,
                },
                host_patterns: vec![host.clone()],
                path_patterns: Vec::new(),
                optional: false,
            },
        );
        let caps = Capabilities {
            http: Some(HttpCapability {
                allowlist: vec![EndpointPattern {
                    host: host.clone(),
                    path_prefix: Some("/".to_string()),
                    methods: vec!["POST".to_string()],
                }],
                credentials,
                ..Default::default()
            }),
            secrets: Some(SecretsCapability {
                allowed_names: vec!["gotify_app_token".to_string()],
            }),
            workspace_read: Some(WorkspaceCapability {
                allowed_prefixes: vec!["config/".to_string()],
                reader: None,
            }),
            ..Default::default()
        };

        let tool = super::WasmToolWrapper::new(Arc::clone(&runtime), prepared, caps)
            .with_workspace(workspace)
            .with_secrets_store(Arc::new(store));
        let ctx = JobContext::with_user("wi831-live", "WI831 live check", "WI831 live check");
        let outcome = tool
            .execute(
                serde_json::json!({"message": "WI#831 live notification check", "priority": 1}),
                &ctx,
            )
            .await;
        match outcome {
            Ok(output) => {
                println!("WI831 live check: {host} accepted the notification: {output:?}")
            }
            Err(error) => panic!("WI831 live check: {host} rejected the notification: {error}"),
        }
    }

    /// WI#1024: the shipped sidecars must declare their room use explicitly.
    /// Egress sinks stay private-only; the tools that touch no owner state
    /// opt in. This pins the declarations against an accidental flip.
    #[test]
    fn shipped_capability_files_declare_room_use_explicitly() {
        use crate::tools::wasm::CapabilitiesFile;

        for (path, json, expected) in [
            (
                "tools-src/gotify",
                include_str!("../../../tools-src/gotify/gotify.capabilities.json"),
                false,
            ),
            (
                "tools-src/multica-bridge",
                include_str!("../../../tools-src/multica-bridge/multica-bridge.capabilities.json"),
                false,
            ),
            (
                "tools-src/vision-analyze",
                include_str!(
                    "../../../tools-src/vision-analyze/vision-analyze-tool.capabilities.json"
                ),
                false,
            ),
            (
                "tools-src/web-search",
                include_str!("../../../tools-src/web-search/web-search-tool.capabilities.json"),
                true,
            ),
            (
                "tools-src/llm-context",
                include_str!("../../../tools-src/llm-context/llm-context-tool.capabilities.json"),
                true,
            ),
            (
                "tools-src/voice-transcribe",
                include_str!(
                    "../../../tools-src/voice-transcribe/voice-transcribe-tool.capabilities.json"
                ),
                true,
            ),
            (
                "tools-src/cavepony",
                include_str!("../../../tools-src/cavepony/cavepony-tool.capabilities.json"),
                true,
            ),
        ] {
            let caps = CapabilitiesFile::from_json(json)
                .unwrap_or_else(|error| panic!("{path} capability file must parse: {error}"));
            assert_eq!(
                caps.to_capabilities().shared_conversation,
                expected,
                "{path} declares the wrong room policy"
            );
        }
    }

    fn mock_gotify_capabilities(sidecar: &str, base_url: &str) -> Capabilities {
        use crate::tools::wasm::{CapabilitiesFile, EndpointPattern};

        let mut caps = CapabilitiesFile::from_json(sidecar)
            .expect("parse Gotify capabilities")
            .to_capabilities();
        let http = caps.http.as_mut().expect("Gotify HTTP capability");
        http.allowlist = vec![
            EndpointPattern::host("127.0.0.1")
                .with_path_prefix("/message")
                .with_methods(vec!["POST".into()]),
        ];
        http.credentials
            .get_mut("gotify_app_token")
            .expect("Gotify credential mapping")
            .host_patterns = vec!["127.0.0.1".into()];
        let reader = super::PreloadedWorkspaceReader {
            data: HashMap::from([(
                super::GOTIFY_CONFIG_PATH.to_string(),
                json!({"url": base_url}).to_string(),
            )]),
        };
        caps.workspace_read
            .as_mut()
            .expect("Gotify workspace capability")
            .reader = Some(Arc::new(reader));
        caps
    }

    /// Run from `ic/` with a freshly built Gotify component and a loopback receiver.
    ///
    /// ```bash
    /// taskset -c 0-17 cargo build -j18 --locked --release --target wasm32-wasip2 \
    ///   --manifest-path tools-src/gotify/Cargo.toml
    /// WASM_HTTP_ALLOW_PRIVATE_IPS=1 NO_PROXY=127.0.0.1 \
    ///   taskset -c 0-17 cargo test -j18 --locked --release --lib gotify_priority_contract -- --ignored
    /// ```
    #[tokio::test]
    #[ignore = "requires the built Gotify component and the loopback HTTP opt-in"]
    async fn gotify_priority_contract() {
        use axum::http::StatusCode;
        use serde_json::Value;
        use tokio::sync::mpsc::{UnboundedSender, unbounded_channel};

        use crate::tools::prepare_tool_params;
        use crate::tools::wasm::ResourceLimits;

        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind mock receiver");
        let base_url = format!(
            "http://{}",
            listener.local_addr().expect("mock receiver address")
        );
        let (tx, mut received) = unbounded_channel();
        let receiver = Router::new()
            .route(
                "/message",
                post(
                    |State(tx): State<UnboundedSender<Value>>, Json(body): Json<Value>| async move {
                        tx.send(body).expect("record Gotify request");
                        StatusCode::OK
                    },
                ),
            )
            .with_state(tx);
        let server = tokio::spawn(async move { axum::serve(listener, receiver).await });

        let sidecar = include_str!("../../../tools-src/gotify/gotify.capabilities.json");
        let metadata: Value = serde_json::from_str(sidecar).expect("parse Gotify metadata");
        let caps = mock_gotify_capabilities(sidecar, &base_url);
        let source = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tools-src/gotify");
        let wasm_path = crate::tools::wasm::wasm_artifact_path(&source, "gotify_tool");
        let wasm_bytes = std::fs::read(&wasm_path)
            .unwrap_or_else(|err| panic!("build Gotify first ({}): {err}", wasm_path.display()));
        let mut config = WasmRuntimeConfig::for_testing();
        config.default_limits = ResourceLimits::default();
        let runtime = Arc::new(WasmToolRuntime::new(config).expect("initialize WASM runtime"));
        let prepared = runtime
            .prepare("gotify", &wasm_bytes, None)
            .await
            .expect("prepare Gotify");
        let store = Arc::new(test_secrets_store());
        store
            .create(
                "gotify-test",
                CreateSecretParams::new("gotify_app_token", TEST_BEARER_TOKEN_123),
            )
            .await
            .expect("store fixture credential");
        let tool = super::WasmToolWrapper::new(runtime, prepared, caps).with_secrets_store(store);
        let ctx = JobContext::with_user("gotify-test", "gotify priority", "gotify priority");
        let priority_default = "/properties/priority/default";
        assert_eq!(
            metadata["tools"][0]["parameters"].pointer(priority_default),
            Some(&json!(9)),
            "packaged priority default"
        );
        assert_eq!(
            tool.discovery_schema().pointer(priority_default),
            Some(&json!(9)),
            "guest priority default"
        );

        for (input, expected) in [
            (json!({"message": "omitted"}), 9),
            (json!({"message": "explicit", "priority": "5"}), 5),
        ] {
            let params = prepare_tool_params(&tool, &input);
            if input.get("priority").is_none() {
                assert!(
                    params.get("priority").is_none(),
                    "the guest supplies the default"
                );
            }
            let output = tool
                .execute(params, &ctx)
                .await
                .expect("send Gotify notification");
            assert_eq!(output.result["success"].as_bool(), Some(true));
            let body = received.try_recv().expect("receiver got a POST /message");
            assert_eq!(body["message"], input["message"]);
            assert_eq!(body["priority"], expected);
        }
        assert!(received.is_empty(), "unexpected extra Gotify POST");
        server.abort();
    }

    #[test]
    fn test_host_provisioned_workspace_config_is_gotify_only() {
        let config_prefix = ["config/".to_string()];
        assert_eq!(
            super::host_provisioned_workspace_config("gotify", &config_prefix),
            Some(super::GOTIFY_CONFIG_PATH)
        );
        assert_eq!(
            super::host_provisioned_workspace_config("gotify-tool", &config_prefix),
            Some(super::GOTIFY_CONFIG_PATH)
        );
        // Empty prefixes grant the whole workspace.
        assert_eq!(
            super::host_provisioned_workspace_config("gotify", &[]),
            Some(super::GOTIFY_CONFIG_PATH)
        );
        // An unrelated prefix means the guest cannot read the config at all.
        assert_eq!(
            super::host_provisioned_workspace_config("gotify", &["notes/".to_string()]),
            None
        );
        assert_eq!(
            super::host_provisioned_workspace_config("other-tool", &config_prefix),
            None
        );
    }

    #[test]
    fn test_read_host_provisioned_workspace_config() {
        let tmp = tempfile::tempdir().expect("failed to create temp dir"); // safety: test code only
        let base = tmp.path();
        assert_eq!(
            super::read_host_provisioned_workspace_config(base, super::GOTIFY_CONFIG_PATH),
            None,
            "absent file yields no override"
        );

        let config_dir = base.join("workspace").join("config");
        std::fs::create_dir_all(&config_dir).expect("failed to create config dir"); // safety: test code only
        let config_path = config_dir.join("gotify.json");
        let content = r#"{"url":"https://gotify.example.org","title":"Example"}"#;
        std::fs::write(&config_path, content).expect("failed to write config"); // safety: test code only
        assert_eq!(
            super::read_host_provisioned_workspace_config(base, super::GOTIFY_CONFIG_PATH),
            Some(content.to_string()),
            "mt-admin's on-disk config reaches the preload"
        );

        // A symlinked config is refused: the tree is tenant-writable.
        #[cfg(unix)]
        {
            let link_path = config_dir.join("link.json");
            std::os::unix::fs::symlink(&config_path, &link_path).expect("failed to create symlink"); // safety: test code only
            assert_eq!(
                super::read_host_provisioned_workspace_config(base, "config/link.json"),
                None,
                "symlinked config is not read"
            );
        }

        let oversized = config_dir.join("oversized.json");
        std::fs::File::create(&oversized)
            .and_then(|file| file.set_len(super::MAX_HOST_PROVISIONED_CONFIG_BYTES + 1))
            .expect("failed to create oversized config"); // safety: test code only
        assert_eq!(
            super::read_host_provisioned_workspace_config(base, "config/oversized.json"),
            None,
            "oversized config is not read"
        );
    }

    /// WI#831 (AJB-1): the on-disk operator config must win in the preload,
    /// and only for the tool and prefixes that own it.
    #[cfg(feature = "libsql")]
    #[tokio::test]
    async fn test_preload_merges_host_provisioned_gotify_config_over_store() {
        use crate::tools::wasm::WorkspaceReader;

        let (db, tmp) = crate::testing::test_db().await;
        let base = tmp.path();
        let disk_content = r#"{"url":"https://on-disk.example.org","title":"Operator"}"#;
        let store_content = r#"{"url":"https://workspace-store.example.org"}"#;
        let config_dir = base.join("workspace").join("config");
        std::fs::create_dir_all(&config_dir).expect("failed to create config dir"); // safety: test code only
        std::fs::write(config_dir.join("gotify.json"), disk_content)
            .expect("failed to write on-disk config"); // safety: test code only

        let workspace = crate::workspace::Workspace::new_with_db("wi831-preload", db);
        workspace
            .write(super::GOTIFY_CONFIG_PATH, store_content)
            .await
            .expect("failed to seed the workspace store copy"); // safety: test code only

        // The owning tool with the config prefix: the on-disk file wins.
        let gotify_prefixes = vec!["config/".to_string()];
        let reader =
            super::preload_workspace_reader(&workspace, "gotify", &gotify_prefixes, base).await;
        assert_eq!(
            reader.read(super::GOTIFY_CONFIG_PATH),
            Some(disk_content.to_string()),
            "on-disk operator config must override the workspace store copy"
        );

        // An unrelated tool gets the store copy, never the host merge.
        let reader =
            super::preload_workspace_reader(&workspace, "other-tool", &gotify_prefixes, base).await;
        assert_eq!(
            reader.read(super::GOTIFY_CONFIG_PATH),
            Some(store_content.to_string()),
            "unrelated tools get no host-provisioned merge"
        );

        // A gotify grant that excludes `config/` gets no merge either.
        let notes_prefixes = vec!["notes/".to_string()];
        let reader =
            super::preload_workspace_reader(&workspace, "gotify", &notes_prefixes, base).await;
        assert_eq!(
            reader.read(super::GOTIFY_CONFIG_PATH),
            None,
            "a prefix grant outside config/ must not merge the config"
        );
    }

    #[test]
    fn test_preloaded_workspace_reader() {
        use crate::tools::wasm::WorkspaceReader;

        let mut data = HashMap::new();
        data.insert(
            "config/multica.json".to_string(),
            r#"{"url":"https://example.com","workspace_id":"ws-1"}"#.to_string(),
        );
        data.insert("config/other.txt".to_string(), "other content".to_string());

        let reader = super::PreloadedWorkspaceReader { data };

        assert_eq!(
            reader.read("config/multica.json"),
            Some(r#"{"url":"https://example.com","workspace_id":"ws-1"}"#.to_string())
        );
        assert_eq!(
            reader.read("config/other.txt"),
            Some("other content".to_string())
        );
        assert_eq!(reader.read("config/nonexistent"), None);
    }

    #[test]
    fn test_preloaded_workspace_reader_works_with_host_state() {
        let mut data = HashMap::new();
        data.insert("config/test.json".to_string(), "test data".to_string());

        let reader = Arc::new(super::PreloadedWorkspaceReader { data });
        let capabilities = Capabilities {
            workspace_read: Some(crate::tools::wasm::WorkspaceCapability {
                allowed_prefixes: vec!["config/".to_string()],
                reader: Some(reader),
            }),
            ..Default::default()
        };

        let state = crate::tools::wasm::HostState::new(capabilities);

        let result = state.workspace_read("config/test.json").unwrap();
        assert_eq!(result, Some("test data".to_string()));

        let result = state.workspace_read("other/test.json").unwrap();
        assert_eq!(result, None);
    }

    /// WI#891 end-to-end: drive the real `gitlab-tool` guest through the
    /// sandbox with the payload shape that trapped — a search page whose hits
    /// each carry a long `description` — and assert it returns results, a
    /// zero-match query returns an empty list, and a page too large for the
    /// budget reports a memory limit instead of a reason-less backtrace.
    ///
    /// Ignored by default: it needs the built guest artifact, produced with
    /// `cargo build --release --target wasm32-wasip2 --manifest-path
    /// tools-src/gitlab/Cargo.toml`. Run with `--ignored`.
    #[tokio::test]
    #[ignore = "requires the built gitlab guest wasm (see doc comment)"]
    async fn wi891_search_survives_a_large_matching_page() {
        use crate::llm::recording::{HttpExchangeRequest, HttpExchangeResponse, HttpInterceptor};
        use crate::secrets::{
            CreateSecretParams, CredentialLocation, CredentialMapping, SecretsStore,
        };
        use crate::tools::wasm::capabilities::{
            Capabilities, EndpointPattern, HttpCapability, SecretsCapability,
        };

        let wasm_path = "tools-src/gitlab/target/wasm32-wasip2/release/gitlab_tool.wasm";
        let wasm_bytes = match std::fs::read(wasm_path) {
            Ok(bytes) => bytes,
            Err(error) => {
                eprintln!("skipping: {wasm_path} not built ({error})");
                return;
            }
        };

        /// Replays one canned body for every request, like the live forge
        /// answering the same search page.
        #[derive(Debug)]
        struct CannedSearch {
            body: String,
        }

        #[async_trait]
        impl HttpInterceptor for CannedSearch {
            async fn before_request(
                &self,
                _request: &HttpExchangeRequest,
            ) -> Option<HttpExchangeResponse> {
                Some(HttpExchangeResponse {
                    status: 200,
                    headers: vec![
                        ("content-type".to_string(), "application/json".to_string()),
                        // The live forge sends these, which makes the guest
                        // wrap the array in `{items, pagination}`.
                        ("x-page".to_string(), "1".to_string()),
                        ("x-per-page".to_string(), "20".to_string()),
                    ],
                    body: self.body.clone(),
                })
            }

            async fn after_response(
                &self,
                _request: &HttpExchangeRequest,
                _response: &HttpExchangeResponse,
            ) {
            }
        }

        /// One issue hit as GitLab returns it: the heavy subtrees that used to
        /// be parsed into `Value` trees alongside the fields we keep.
        fn issue_hit(iid: u64, description_chars: usize) -> serde_json::Value {
            serde_json::json!({
                "id": 900_000 + iid,
                "iid": iid,
                "project_id": 35,
                "title": format!("WI#{iid} PostgreSQL finding"),
                "description": "x".repeat(description_chars),
                "state": "opened",
                "web_url": format!("https://git.example.test/lunarwing/lunarwing2/-/work_items/{iid}"),
                "author": { "id": 4, "username": "kageho", "name": "kageho" },
                "assignees": [{ "id": 18, "username": "applejack" }],
                "labels": ["in-progress"],
                "milestone": null,
                "time_stats": { "time_estimate": 0, "total_time_spent": 0 },
                "task_completion_status": { "count": 0, "completed_count": 0 },
            })
        }

        // Production defaults (10 MB / 500M fuel / 60s): `for_testing()`'s
        // 1 MB floor is below this component's own 19-page minimum.
        let mut runtime_config = WasmRuntimeConfig::for_testing();
        runtime_config.default_limits = crate::tools::wasm::ResourceLimits::default();
        let runtime = Arc::new(
            WasmToolRuntime::new(runtime_config).expect("WASM runtime should initialize"), // safety: test-only setup
        );

        let store = Arc::new(test_secrets_store());
        store
            .create(
                "wi891",
                CreateSecretParams::new("gitlab_token", "test-token"),
            )
            .await
            .expect("store the token"); // safety: test-only setup

        let mut credentials = HashMap::new();
        credentials.insert(
            "gitlab_token".to_string(),
            CredentialMapping {
                secret_name: "gitlab_token".to_string(),
                location: CredentialLocation::Header {
                    name: "PRIVATE-TOKEN".to_string(),
                    prefix: None,
                },
                host_patterns: vec!["git.lunarwing.org".to_string()],
                path_patterns: Vec::new(),
                optional: false,
            },
        );
        let caps = Capabilities {
            http: Some(HttpCapability {
                allowlist: vec![EndpointPattern {
                    host: "git.lunarwing.org".to_string(),
                    path_prefix: Some("/api/v4/".to_string()),
                    methods: vec!["GET".to_string()],
                }],
                credentials,
                ..Default::default()
            }),
            secrets: Some(SecretsCapability {
                allowed_names: vec!["gitlab_token".to_string()],
            }),
            ..Default::default()
        };

        // The real reported repro: 20 hits with long descriptions. With the
        // WI#891 cap and typed parse this stays a small retained summary.
        let matching: Vec<serde_json::Value> =
            (0..20).map(|i| issue_hit(800 + i, 16_000)).collect();
        let matching_body = serde_json::to_string(&matching).expect("encode fixture");
        assert!(
            matching_body.len() > 300_000,
            "fixture must be big enough to have trapped before: {}",
            matching_body.len()
        );

        let prepared = runtime
            .prepare("gitlab-tool", &wasm_bytes, None)
            .await
            .expect("gitlab component should prepare"); // safety: test-only setup

        let wrapper = |prepared: Arc<crate::tools::wasm::PreparedModule>, body: String| {
            super::WasmToolWrapper::new(Arc::clone(&runtime), prepared, caps.clone())
                .with_secrets_store(Arc::clone(&store) as Arc<dyn SecretsStore + Send + Sync>)
                .with_http_interceptor(Arc::new(CannedSearch { body }))
        };

        let ctx = JobContext::with_user("wi891", "search", "search");
        let output = wrapper(Arc::clone(&prepared), matching_body)
            .execute(
                serde_json::json!({
                    "action": "search_issues",
                    "project": "lunarwing/lunarwing2",
                    "query": "PostgreSQL",
                }),
                &ctx,
            )
            .await
            .expect("a matching term must return results, not trap"); // safety: test-only assertion
        let rendered = serde_json::to_string(&output.result).expect("output is JSON");
        // With pagination headers the guest wraps the page as
        // `{items, pagination}`; without them it returns the bare array.
        let items = output
            .result
            .get("items")
            .and_then(serde_json::Value::as_array)
            .or_else(|| output.result.as_array())
            .expect("search output carries items");
        assert_eq!(items.len(), 20, "every hit in the page is returned");
        assert_eq!(items[0]["iid"], 800);
        assert!(
            items[0].get("description").is_none(),
            "heavy fields skipped"
        );
        assert!(
            rendered.len() < 40_000,
            "retained page must stay small, got {} bytes",
            rendered.len()
        );

        // A zero-match query is an empty list, not a failure.
        let empty = wrapper(Arc::clone(&prepared), "[]".to_string())
            .execute(
                serde_json::json!({
                    "action": "search_issues",
                    "project": "lunarwing/lunarwing2",
                    "query": "zzzznomatchzzz",
                }),
                &ctx,
            )
            .await
            .expect("zero matches must not fail"); // safety: test-only assertion
        let empty_items = empty
            .result
            .get("items")
            .and_then(serde_json::Value::as_array)
            .or_else(|| empty.result.as_array())
            .map(Vec::len);
        assert_eq!(
            empty_items,
            Some(0),
            "zero-match returns an empty list: {:?}",
            empty.result
        );

        // A page far beyond the sandbox budget must name the memory limit
        // rather than reporting a bare backtrace.
        let huge: Vec<serde_json::Value> = (0..20).map(|i| issue_hit(900 + i, 400_000)).collect();
        let huge_body = serde_json::to_string(&huge).expect("encode fixture");
        // Above the component's 19-page (1.25 MB) minimum, far below the
        // ~8 MB the fixture's `Value` tree would need.
        let small_limits = crate::tools::wasm::ResourceLimits::default()
            .with_memory(3 * 1024 * 1024)
            .with_fuel(500_000_000);
        let tiny = runtime
            .prepare("gitlab-tool-tiny", &wasm_bytes, Some(small_limits))
            .await
            .expect("prepare under a small budget"); // safety: test-only setup
        let trapped = super::WasmToolWrapper::new(Arc::clone(&runtime), tiny, caps)
            .with_secrets_store(Arc::clone(&store) as Arc<dyn SecretsStore + Send + Sync>)
            .with_http_interceptor(Arc::new(CannedSearch { body: huge_body }))
            .execute(
                serde_json::json!({
                    "action": "search_issues",
                    "project": "lunarwing/lunarwing2",
                    "query": "regression",
                }),
                &ctx,
            )
            .await
            .expect_err("an over-budget page must fail");
        let message = trapped.to_string();
        assert!(
            message.contains("memory limit reached") || !message.contains("wasm backtrace"),
            "the failure must name its cause, got: {message}"
        );
    }

    /// WI#1049 end-to-end: the exact reproduction from the report — a
    /// `get_file_content` on `ic/crates/lunarwing_engine/src/runtime/mission.rs`
    /// (634 KB at the reported ref) used to trap the guest. The read must
    /// return a bounded plain-text window with continuation metadata, the
    /// next window must deliver the following bytes intact, a small file must
    /// come back whole, and a windowed read of a file the old path trapped on
    /// under the same memory budget must succeed.
    ///
    /// Ignored by default: it needs the built guest artifact, produced with
    /// `cargo build --release --target wasm32-wasip2 --manifest-path
    /// tools-src/gitlab/Cargo.toml`. Run with `--ignored`.
    #[tokio::test]
    #[ignore = "requires the built gitlab guest wasm (see doc comment)"]
    async fn wi1049_large_file_read_is_bounded_not_a_trap() {
        use crate::llm::recording::{HttpExchangeRequest, HttpExchangeResponse, HttpInterceptor};
        use crate::secrets::{
            CreateSecretParams, CredentialLocation, CredentialMapping, SecretsStore,
        };
        use crate::tools::wasm::capabilities::{
            Capabilities, EndpointPattern, HttpCapability, SecretsCapability,
        };

        let wasm_path = "tools-src/gitlab/target/wasm32-wasip2/release/gitlab_tool.wasm";
        let wasm_bytes = match std::fs::read(wasm_path) {
            Ok(bytes) => bytes,
            Err(error) => {
                eprintln!("skipping: {wasm_path} not built ({error})");
                return;
            }
        };

        /// Intercepts the HEAD and raw GET and answers with the real file,
        /// routed by method exactly like GitLab's file endpoints.
        #[derive(Debug)]
        struct FileServer {
            body: Vec<u8>,
            requests: std::sync::Mutex<Vec<String>>,
        }

        #[async_trait]
        impl HttpInterceptor for FileServer {
            async fn before_request(
                &self,
                request: &HttpExchangeRequest,
            ) -> Option<HttpExchangeResponse> {
                self.requests
                    .lock()
                    .expect("request log")
                    .push(format!("{} {}", request.method, request.url));
                let common = vec![
                    (
                        "content-type".to_string(),
                        "application/octet-stream".to_string(),
                    ),
                    ("x-gitlab-size".to_string(), self.body.len().to_string()),
                    (
                        "x-gitlab-last-commit-id".to_string(),
                        "sha-mission".to_string(),
                    ),
                ];
                if request.method == "HEAD" {
                    return Some(HttpExchangeResponse {
                        status: 200,
                        headers: common,
                        body: String::new(),
                    });
                }
                Some(HttpExchangeResponse {
                    status: 200,
                    headers: common,
                    body: String::from_utf8_lossy(&self.body).to_string(),
                })
            }

            async fn after_response(
                &self,
                _request: &HttpExchangeRequest,
                _response: &HttpExchangeResponse,
            ) {
            }
        }

        // The reported file is 633,913 bytes: ASCII source, above the old
        // whole-response path's budget.
        let source: String = (0..633_913usize)
            .map(|i| match i % 61 {
                60 => '\n',
                0..=25 => char::from(b'a' + (i % 26) as u8),
                _ => char::from(b' '),
            })
            .collect();
        let body = source.clone().into_bytes();
        assert_eq!(body.len(), 633_913);

        // Production defaults (10 MB / 500M fuel / 60s).
        let mut runtime_config = WasmRuntimeConfig::for_testing();
        runtime_config.default_limits = crate::tools::wasm::ResourceLimits::default();
        let runtime = Arc::new(
            WasmToolRuntime::new(runtime_config).expect("WASM runtime should initialize"), // safety: test-only setup
        );

        let store = Arc::new(crate::testing::credentials::test_secrets_store());
        store
            .create(
                "wi1049",
                CreateSecretParams::new("gitlab_token", "test-token"),
            )
            .await
            .expect("store the token"); // safety: test-only setup

        let mut credentials = HashMap::new();
        credentials.insert(
            "gitlab_token".to_string(),
            CredentialMapping {
                secret_name: "gitlab_token".to_string(),
                location: CredentialLocation::Header {
                    name: "PRIVATE-TOKEN".to_string(),
                    prefix: None,
                },
                host_patterns: vec!["git.lunarwing.org".to_string()],
                path_patterns: Vec::new(),
                optional: false,
            },
        );
        let caps = Capabilities {
            http: Some(HttpCapability {
                allowlist: vec![EndpointPattern {
                    host: "git.lunarwing.org".to_string(),
                    path_prefix: Some("/api/v4/".to_string()),
                    methods: vec!["GET".to_string(), "HEAD".to_string()],
                }],
                credentials,
                ..Default::default()
            }),
            secrets: Some(SecretsCapability {
                allowed_names: vec!["gitlab_token".to_string()],
            }),
            ..Default::default()
        };

        let prepared = runtime
            .prepare("gitlab-tool-wi1049", &wasm_bytes, None)
            .await
            .expect("gitlab component should prepare"); // safety: test-only setup
        let server = Arc::new(FileServer {
            body: body.clone(),
            requests: std::sync::Mutex::new(Vec::new()),
        });
        let wrapper = super::WasmToolWrapper::new(Arc::clone(&runtime), prepared, caps.clone())
            .with_secrets_store(Arc::clone(&store) as Arc<dyn SecretsStore + Send + Sync>)
            .with_http_interceptor(Arc::clone(&server) as Arc<dyn HttpInterceptor>);

        let ctx = JobContext::with_user("wi1049", "read", "read");
        let output = wrapper
            .execute(
                serde_json::json!({
                    "action": "get_file_content",
                    "project": "lunarwing/lunarwing2",
                    "path": "ic/crates/lunarwing_engine/src/runtime/mission.rs",
                    "ref": "master",
                }),
                &ctx,
            )
            .await
            .expect("a large file must return a window, not trap"); // safety: test-only assertion
        assert_eq!(output.result["size"], 633_913u64);
        assert_eq!(output.result["start_byte"], 0);
        assert_eq!(output.result["end_byte"], 4096);
        assert_eq!(output.result["encoding"], "text");
        assert_eq!(output.result["truncated"], true);
        assert_eq!(output.result["next_start_byte"], 4096);
        assert_eq!(output.result["last_commit_id"], "sha-mission");
        assert_eq!(
            output.result["content"].as_str(),
            Some(&source[..4096]),
            "first window is intact source text"
        );
        // The response is bounded rather than the whole file.
        let rendered = serde_json::to_string(&output.result).expect("output is JSON");
        assert!(
            rendered.len() < 6_000,
            "bounded response: {}",
            rendered.len()
        );

        let next = wrapper
            .execute(
                serde_json::json!({
                    "action": "get_file_content",
                    "project": "lunarwing/lunarwing2",
                    "path": "ic/crates/lunarwing_engine/src/runtime/mission.rs",
                    "ref": "master",
                    "start_byte": 4096,
                }),
                &ctx,
            )
            .await
            .expect("the continuation window must read"); // safety: test-only assertion
        assert_eq!(next.result["start_byte"], 4096);
        assert_eq!(next.result["content"].as_str(), Some(&source[4096..8192]));

        // The small-file control from the report: whole, plain, untruncated.
        let small = "## mission\nrun the self-improvement loop\n".to_string();
        let small_server = Arc::new(FileServer {
            body: small.clone().into_bytes(),
            requests: std::sync::Mutex::new(Vec::new()),
        });
        let small_prepared = runtime
            .prepare("gitlab-tool-wi1049-small", &wasm_bytes, None)
            .await
            .expect("prepare the small control"); // safety: test-only setup
        let small_wrapper =
            super::WasmToolWrapper::new(Arc::clone(&runtime), small_prepared, caps.clone())
                .with_secrets_store(Arc::clone(&store) as Arc<dyn SecretsStore + Send + Sync>)
                .with_http_interceptor(Arc::clone(&small_server) as Arc<dyn HttpInterceptor>);
        let small_output = small_wrapper
            .execute(
                serde_json::json!({
                    "action": "get_file_content",
                    "project": "lunarwing/lunarwing2",
                    "path": "ic/crates/lunarwing_engine/prompts/mission_self_improvement.md",
                    "ref": "master",
                }),
                &ctx,
            )
            .await
            .expect("a small file must read whole"); // safety: test-only assertion
        assert_eq!(
            small_output.result["content"].as_str(),
            Some(small.as_str())
        );
        assert_eq!(small_output.result["truncated"], false);
        assert_eq!(small_output.result["encoding"], "text");

        // Each read is a size-only HEAD followed by one raw GET: the body is
        // never requested for a file the metadata already refuses.
        let requests = server.requests.lock().expect("request log").clone();
        let methods: Vec<&str> = requests
            .iter()
            .map(|entry| entry.split(' ').next().unwrap_or_default())
            .collect();
        assert_eq!(methods, vec!["HEAD", "GET", "HEAD", "GET"], "{requests:?}");
        assert!(
            requests[0].ends_with("/raw?ref=master"),
            "{:?}",
            requests[0]
        );
        assert!(
            requests[0].contains("src%2Fruntime%2Fmission.rs"),
            "{:?}",
            requests[0]
        );
    }
}
