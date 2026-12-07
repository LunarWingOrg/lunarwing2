//! HTTP client for worker-to-orchestrator communication.
//!
//! Every request includes a bearer token from the `LUNARWING_WORKER_TOKEN` env var
//! (legacy alias `IRONCLAW_WORKER_TOKEN` still accepted).
//! The orchestrator validates this token is scoped to the correct job.

use std::time::Duration;

use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::error::WorkerError;
use crate::tools::mcp::config::McpServerConfig;

const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const REQUEST_TIMEOUT: Duration = Duration::from_secs(120);
use crate::llm::{
    ChatMessage, CompletionRequest, CompletionResponse, FinishReason, ToolCall,
    ToolCompletionRequest, ToolCompletionResponse, ToolDefinition,
};

/// HTTP client that a container worker uses to talk to the orchestrator.
pub struct WorkerHttpClient {
    client: reqwest::Client,
    orchestrator_url: String,
    job_id: Uuid,
    token: String,
}

/// Status update sent from worker to orchestrator.
#[derive(Debug, Serialize, Deserialize)]
pub struct StatusUpdate {
    pub state: String,
    pub message: Option<String>,
    pub iteration: u32,
}

/// Job description fetched from orchestrator.
#[derive(Debug, Serialize, Deserialize)]
pub struct JobDescription {
    pub title: String,
    pub description: String,
    pub project_dir: Option<String>,
    #[serde(default)]
    pub owner_id: String,
    /// Immutable, sanitized MCP configuration snapshot for this job.
    #[serde(default)]
    pub mcp_servers: Vec<McpServerConfig>,
}

/// Completion result from the orchestrator (proxied from the real LLM).
#[derive(Debug, Serialize, Deserialize)]
pub struct ProxyCompletionRequest {
    pub messages: Vec<ChatMessage>,
    pub model: Option<String>,
    pub max_tokens: Option<u32>,
    pub temperature: Option<f32>,
    pub stop_sequences: Option<Vec<String>>,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct ProxyCompletionResponse {
    pub content: String,
    #[serde(default)]
    pub reasoning: Option<String>,
    pub input_tokens: u32,
    pub output_tokens: u32,
    #[serde(default)]
    pub reasoning_tokens: u32,
    pub finish_reason: String,
    #[serde(default)]
    pub cache_read_input_tokens: u32,
    #[serde(default)]
    pub cache_creation_input_tokens: u32,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct ProxyToolCompletionRequest {
    pub messages: Vec<ChatMessage>,
    pub tools: Vec<ToolDefinition>,
    pub model: Option<String>,
    pub max_tokens: Option<u32>,
    pub temperature: Option<f32>,
    pub stop_sequences: Option<Vec<String>>,
    pub tool_choice: Option<String>,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct ProxyToolCompletionResponse {
    pub content: Option<String>,
    pub tool_calls: Vec<ToolCall>,
    #[serde(default)]
    pub reasoning: Option<String>,
    pub input_tokens: u32,
    pub output_tokens: u32,
    #[serde(default)]
    pub reasoning_tokens: u32,
    pub finish_reason: String,
    #[serde(default)]
    pub cache_read_input_tokens: u32,
    #[serde(default)]
    pub cache_creation_input_tokens: u32,
}

/// Completion result for the worker to report when done.
#[derive(Debug, Serialize, Deserialize)]
pub struct CompletionReport {
    pub success: bool,
    pub message: Option<String>,
    pub iterations: u32,
}

/// Payload sent to the orchestrator for each sandbox worker job event.
#[derive(Debug, Serialize, Deserialize)]
pub struct JobEventPayload {
    pub event_type: String,
    pub data: serde_json::Value,
}

/// Response from the prompt polling endpoint.
#[derive(Debug, Deserialize)]
pub struct PromptResponse {
    pub content: String,
    #[serde(default)]
    pub done: bool,
}

/// A single credential delivered from the orchestrator to a container worker.
///
/// Shared between the orchestrator endpoint and the worker client.
#[derive(Debug, Serialize, Deserialize)]
pub struct CredentialResponse {
    pub env_var: String,
    pub value: String,
}

/// MCP-only credential delivered through the dedicated worker endpoint.
#[derive(Serialize, Deserialize)]
pub struct McpCredentialResponse {
    pub server_name: String,
    pub env_var: String,
    pub value: String,
}

/// A single harness-mode secret file (WI#326): the worker writes the value
/// to `/run/secrets/<file_name>` on tmpfs. Values never enter the env.
/// No `Debug` derive: a debug print must never carry the value (CV-10).
#[derive(Serialize, Deserialize)]
pub struct HarnessSecretFileResponse {
    pub file_name: String,
    pub value: String,
}

/// Envelope for the harness-secrets endpoint.
#[derive(Serialize, Deserialize)]
pub struct HarnessSecretsResponse {
    pub secrets: Vec<HarnessSecretFileResponse>,
}

impl WorkerHttpClient {
    /// Create a new client from environment.
    ///
    /// Reads `LUNARWING_WORKER_TOKEN` from the environment (legacy alias
    /// `IRONCLAW_WORKER_TOKEN` still accepted).
    pub fn from_env(orchestrator_url: String, job_id: Uuid) -> Result<Self, WorkerError> {
        let token = std::env::var("LUNARWING_WORKER_TOKEN")
            .or_else(|_| std::env::var("IRONCLAW_WORKER_TOKEN"))
            .map_err(|_| WorkerError::MissingToken)?;
        protect_worker_credentials()?;

        Ok(Self {
            client: Self::build_client(),
            orchestrator_url: orchestrator_url.trim_end_matches('/').to_string(),
            job_id,
            token,
        })
    }

    /// Create with an explicit token (for testing).
    pub fn new(orchestrator_url: String, job_id: Uuid, token: String) -> Self {
        Self {
            client: Self::build_client(),
            orchestrator_url: orchestrator_url.trim_end_matches('/').to_string(),
            job_id,
            token,
        }
    }

    fn build_client() -> reqwest::Client {
        crate::net::tls_kex::observed_client_builder()
            .connect_timeout(CONNECT_TIMEOUT)
            .timeout(REQUEST_TIMEOUT)
            .build()
            .unwrap_or_else(|error| {
                tracing::warn!(
                    error = %error,
                    "could not build an observed worker client"
                );
                crate::net::tls_kex::observed_client()
            })
    }

    /// Get the base orchestrator URL.
    pub fn orchestrator_url(&self) -> &str {
        &self.orchestrator_url
    }

    /// The per-job bearer token. Exposed only so the worker-side event
    /// redactor can scrub it from job output (DG-7: job children can read
    /// it via /proc/1/environ) — never log or return it.
    pub(crate) fn bearer_token(&self) -> &str {
        &self.token
    }

    fn url(&self, path: &str) -> String {
        format!("{}/worker/{}/{}", self.orchestrator_url, self.job_id, path)
    }

    /// Send a GET request, check the status, and deserialize the JSON body.
    async fn get_json<T: serde::de::DeserializeOwned>(
        &self,
        path: &str,
        context: &str,
    ) -> Result<T, WorkerError> {
        let resp = crate::net::tls_kex::send_observed(
            self.client.get(self.url(path)).bearer_auth(&self.token),
        )
        .await
        .map_err(|e| WorkerError::ConnectionFailed {
            url: self.orchestrator_url.clone(),
            reason: e.to_string(),
        })?;

        if !resp.status().is_success() {
            return Err(WorkerError::OrchestratorRejected {
                job_id: self.job_id,
                reason: format!("{} returned {}", context, resp.status()),
            });
        }

        resp.json().await.map_err(|e| WorkerError::LlmProxyFailed {
            reason: format!("{}: failed to parse response: {}", context, e),
        })
    }

    /// Send a POST request with a JSON body, check the status, and deserialize the response.
    async fn post_json<B: Serialize, T: serde::de::DeserializeOwned>(
        &self,
        path: &str,
        body: &B,
        context: &str,
    ) -> Result<T, WorkerError> {
        let resp = crate::net::tls_kex::send_observed(
            self.client
                .post(self.url(path))
                .bearer_auth(&self.token)
                .json(body),
        )
        .await
        .map_err(|e| WorkerError::LlmProxyFailed {
            reason: format!("{}: {}", context, e),
        })?;

        if !resp.status().is_success() {
            let status = resp.status();
            let body = resp.text().await.unwrap_or_default();
            return Err(WorkerError::LlmProxyFailed {
                reason: format!("{}: orchestrator returned {}: {}", context, status, body),
            });
        }

        resp.json().await.map_err(|e| WorkerError::LlmProxyFailed {
            reason: format!("{}: failed to parse response: {}", context, e),
        })
    }

    /// Fetch the job description from the orchestrator.
    pub async fn get_job(&self) -> Result<JobDescription, WorkerError> {
        self.get_json("job", "GET /job").await
    }

    /// Proxy an LLM completion request through the orchestrator.
    pub async fn llm_complete(
        &self,
        request: &CompletionRequest,
    ) -> Result<CompletionResponse, WorkerError> {
        let proxy_req = ProxyCompletionRequest {
            messages: request.messages.clone(),
            model: request.model.clone(),
            max_tokens: request.max_tokens,
            temperature: request.temperature,
            stop_sequences: request.stop_sequences.clone(),
        };

        let proxy_resp: ProxyCompletionResponse = self
            .post_json("llm/complete", &proxy_req, "LLM complete")
            .await?;

        Ok(CompletionResponse {
            content: proxy_resp.content,
            reasoning: proxy_resp.reasoning,
            input_tokens: proxy_resp.input_tokens,
            output_tokens: proxy_resp.output_tokens,
            reasoning_tokens: proxy_resp.reasoning_tokens,
            finish_reason: parse_finish_reason(&proxy_resp.finish_reason),
            cache_read_input_tokens: proxy_resp.cache_read_input_tokens,
            cache_creation_input_tokens: proxy_resp.cache_creation_input_tokens,
        })
    }

    /// Proxy an LLM tool completion request through the orchestrator.
    pub async fn llm_complete_with_tools(
        &self,
        request: &ToolCompletionRequest,
    ) -> Result<ToolCompletionResponse, WorkerError> {
        let proxy_req = ProxyToolCompletionRequest {
            messages: request.messages.clone(),
            tools: request.tools.clone(),
            model: request.model.clone(),
            max_tokens: request.max_tokens,
            temperature: request.temperature,
            stop_sequences: request.stop_sequences.clone(),
            tool_choice: request.tool_choice.clone(),
        };

        let proxy_resp: ProxyToolCompletionResponse = self
            .post_json("llm/complete_with_tools", &proxy_req, "LLM tool complete")
            .await?;

        Ok(ToolCompletionResponse {
            content: proxy_resp.content,
            reasoning: proxy_resp.reasoning,
            tool_calls: proxy_resp.tool_calls,
            input_tokens: proxy_resp.input_tokens,
            output_tokens: proxy_resp.output_tokens,
            reasoning_tokens: proxy_resp.reasoning_tokens,
            finish_reason: parse_finish_reason(&proxy_resp.finish_reason),
            cache_read_input_tokens: proxy_resp.cache_read_input_tokens,
            cache_creation_input_tokens: proxy_resp.cache_creation_input_tokens,
        })
    }

    /// Report status to the orchestrator.
    pub async fn report_status(&self, update: &StatusUpdate) -> Result<(), WorkerError> {
        let resp = crate::net::tls_kex::send_observed(
            self.client
                .post(self.url("status"))
                .bearer_auth(&self.token)
                .json(update),
        )
        .await
        .map_err(|e| WorkerError::ConnectionFailed {
            url: self.orchestrator_url.clone(),
            reason: e.to_string(),
        })?;

        if !resp.status().is_success() {
            tracing::warn!(
                "Status report failed with {}: {}",
                resp.status(),
                resp.text().await.unwrap_or_default()
            );
        }

        Ok(())
    }

    /// Post a job event to the orchestrator (fire-and-forget style, logs on failure).
    pub async fn post_event(&self, payload: &JobEventPayload) {
        let resp = crate::net::tls_kex::send_observed(
            self.client
                .post(self.url("event"))
                .bearer_auth(&self.token)
                .json(payload),
        )
        .await;

        match resp {
            Ok(r) if !r.status().is_success() => {
                tracing::debug!(
                    job_id = %self.job_id,
                    event_type = %payload.event_type,
                    status = %r.status(),
                    "Job event POST rejected"
                );
            }
            Err(e) => {
                tracing::debug!(
                    job_id = %self.job_id,
                    event_type = %payload.event_type,
                    "Job event POST failed: {}", e
                );
            }
            _ => {}
        }
    }

    /// Poll the orchestrator for a follow-up prompt.
    ///
    /// Returns `None` if no prompt is available (204 No Content).
    pub async fn poll_prompt(&self) -> Result<Option<PromptResponse>, WorkerError> {
        let resp = crate::net::tls_kex::send_observed(
            self.client.get(self.url("prompt")).bearer_auth(&self.token),
        )
        .await
        .map_err(|e| WorkerError::ConnectionFailed {
            url: self.orchestrator_url.clone(),
            reason: e.to_string(),
        })?;

        if resp.status() == reqwest::StatusCode::NO_CONTENT {
            return Ok(None);
        }

        if !resp.status().is_success() {
            return Err(WorkerError::OrchestratorRejected {
                job_id: self.job_id,
                reason: format!("prompt endpoint returned {}", resp.status()),
            });
        }

        let prompt: PromptResponse =
            resp.json().await.map_err(|e| WorkerError::LlmProxyFailed {
                reason: format!("failed to parse prompt response: {}", e),
            })?;

        Ok(Some(prompt))
    }

    /// Fetch credentials granted to this job from the orchestrator.
    ///
    /// Returns an empty vec if no credentials are granted (204 No Content)
    /// or if the endpoint returns 404. The caller should set each credential
    /// as an environment variable before starting the execution loop.
    pub async fn fetch_credentials(&self) -> Result<Vec<CredentialResponse>, WorkerError> {
        let resp = crate::net::tls_kex::send_observed(
            self.client
                .get(self.url("credentials"))
                .bearer_auth(&self.token),
        )
        .await
        .map_err(|e| WorkerError::ConnectionFailed {
            url: self.orchestrator_url.clone(),
            reason: e.to_string(),
        })?;

        // 204 or 404 means no credentials granted, not an error
        if resp.status() == reqwest::StatusCode::NO_CONTENT
            || resp.status() == reqwest::StatusCode::NOT_FOUND
        {
            return Ok(vec![]);
        }

        if !resp.status().is_success() {
            return Err(WorkerError::SecretResolveFailed {
                secret_name: "(all)".to_string(),
                reason: format!("credentials endpoint returned {}", resp.status()),
            });
        }

        resp.json()
            .await
            .map_err(|e| WorkerError::SecretResolveFailed {
                secret_name: "(all)".to_string(),
                reason: format!("failed to parse credentials response: {}", e),
            })
    }

    /// Fetch only MCP process credentials granted to this job.
    pub async fn fetch_mcp_credentials(&self) -> Result<Vec<McpCredentialResponse>, WorkerError> {
        let resp = crate::net::tls_kex::send_observed(
            self.client
                .get(self.url("mcp/credentials"))
                .bearer_auth(&self.token),
        )
        .await
        .map_err(|e| WorkerError::ConnectionFailed {
            url: self.orchestrator_url.clone(),
            reason: e.to_string(),
        })?;

        if resp.status() == reqwest::StatusCode::NO_CONTENT
            || resp.status() == reqwest::StatusCode::NOT_FOUND
        {
            return Ok(Vec::new());
        }
        if !resp.status().is_success() {
            return Err(WorkerError::SecretResolveFailed {
                secret_name: "(mcp)".to_string(),
                reason: format!("MCP credentials endpoint returned {}", resp.status()),
            });
        }
        resp.json()
            .await
            .map_err(|e| WorkerError::SecretResolveFailed {
                secret_name: "(mcp)".to_string(),
                reason: format!("failed to parse MCP credentials response: {e}"),
            })
    }

    /// Fetch harness-mode secret files granted to this job (WI#326 CV-2).
    ///
    /// Returns an empty vec when the job mounts no secrets (204/404). The
    /// caller verifies the delivered set against LUNARWING_SECRET_FILES and
    /// fails closed on any mismatch.
    pub async fn fetch_harness_secrets(
        &self,
    ) -> Result<Vec<HarnessSecretFileResponse>, WorkerError> {
        let resp = crate::net::tls_kex::send_observed(
            self.client
                .get(self.url("harness-secrets"))
                .bearer_auth(&self.token),
        )
        .await
        .map_err(|e| WorkerError::ConnectionFailed {
            url: self.orchestrator_url.clone(),
            reason: e.to_string(),
        })?;

        if resp.status() == reqwest::StatusCode::NO_CONTENT
            || resp.status() == reqwest::StatusCode::NOT_FOUND
        {
            return Ok(vec![]);
        }

        if !resp.status().is_success() {
            return Err(WorkerError::SecretResolveFailed {
                secret_name: "(harness)".to_string(),
                reason: format!("harness-secrets endpoint returned {}", resp.status()),
            });
        }

        let envelope: HarnessSecretsResponse =
            resp.json()
                .await
                .map_err(|e| WorkerError::SecretResolveFailed {
                    secret_name: "(harness)".to_string(),
                    reason: format!("failed to parse harness-secrets response: {e}"),
                })?;
        Ok(envelope.secrets)
    }

    /// Signal job completion to the orchestrator.
    pub async fn report_complete(&self, report: &CompletionReport) -> Result<(), WorkerError> {
        let _: serde_json::Value = self
            .post_json("complete", report, "report complete")
            .await?;
        Ok(())
    }
}

#[cfg(target_os = "linux")]
fn protect_worker_credentials() -> Result<(), WorkerError> {
    // Worker children run under the same UID. Keep bearer tokens and resolved
    // credentials in this trusted parent unreadable through /proc or ptrace.
    let result = unsafe { libc::prctl(libc::PR_SET_DUMPABLE, 0) };
    if result == 0 {
        Ok(())
    } else {
        Err(WorkerError::ExecutionFailed {
            reason: format!(
                "failed to protect worker credentials: {}",
                std::io::Error::last_os_error()
            ),
        })
    }
}

#[cfg(not(target_os = "linux"))]
fn protect_worker_credentials() -> Result<(), WorkerError> {
    Ok(())
}

/// Parse the canonical finish-reason spelling (plus the legacy `"tool_use"`
/// alias older orchestrators may still emit) — the same parser as streamed
/// terminal metadata, so the proxy and stream surfaces agree.
fn parse_finish_reason(s: &str) -> FinishReason {
    FinishReason::from_stream_reason(s)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::credentials::TEST_BEARER_TOKEN;

    #[test]
    fn test_url_construction() {
        let client = WorkerHttpClient::new(
            "http://host.docker.internal:50051".to_string(),
            Uuid::nil(),
            TEST_BEARER_TOKEN.to_string(),
        );

        assert_eq!(
            client.url("llm/complete"),
            format!(
                "http://host.docker.internal:50051/worker/{}/llm/complete",
                Uuid::nil()
            )
        );
    }

    #[test]
    fn test_parse_finish_reason() {
        assert_eq!(parse_finish_reason("stop"), FinishReason::Stop);
        assert_eq!(parse_finish_reason("tool_calls"), FinishReason::ToolUse);
        // Legacy alias emitted by orchestrators older than the spelling fix.
        assert_eq!(parse_finish_reason("tool_use"), FinishReason::ToolUse);
        assert_eq!(parse_finish_reason("unknown"), FinishReason::Unknown);
    }

    #[test]
    fn test_credentials_url_construction() {
        let client = WorkerHttpClient::new(
            "http://host.docker.internal:50051".to_string(),
            Uuid::nil(),
            TEST_BEARER_TOKEN.to_string(),
        );

        assert_eq!(
            client.url("credentials"),
            format!(
                "http://host.docker.internal:50051/worker/{}/credentials",
                Uuid::nil()
            )
        );
    }

    #[test]
    fn test_job_description_deserialization() {
        let json = r#"{"title":"Test","description":"desc","project_dir":null}"#;
        let job: JobDescription = serde_json::from_str(json).unwrap();
        assert_eq!(job.title, "Test");
        assert_eq!(job.description, "desc");
        assert!(job.project_dir.is_none());
        assert!(job.owner_id.is_empty());
        assert!(job.mcp_servers.is_empty());
    }

    #[test]
    fn test_mcp_credentials_url_construction() {
        let client = WorkerHttpClient::new(
            "http://host.docker.internal:50051".to_string(),
            Uuid::nil(),
            TEST_BEARER_TOKEN.to_string(),
        );
        assert_eq!(
            client.url("mcp/credentials"),
            format!(
                "http://host.docker.internal:50051/worker/{}/mcp/credentials",
                Uuid::nil()
            )
        );
    }
}
