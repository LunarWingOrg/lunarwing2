//! Model Context Protocol (MCP) integration.
//!
//! MCP allows the agent to connect to external tool servers that provide
//! additional capabilities through a standardized protocol.
//!
//! Supports local, hosted, sandboxed WASM, and gateway-routed servers.
//! Runtime adapters cover HTTP (Streamable HTTP / SSE), stdio subprocesses,
//! Unix domain sockets, stateful WASM components, and dedicated/shared gateways.
//!
//! ## Usage
//!
//! ```ignore
//! // Simple client (no auth)
//! let client = McpClient::new("http://localhost:8080");
//!
//! // Authenticated client (for hosted servers)
//! let client = McpClient::new_authenticated(
//!     config,
//!     session_manager,
//!     secrets,
//!     "user_id",
//! );
//!
//! // List and register tools
//! let tools = client.create_tools().await?;
//! for tool in tools {
//!     registry.register(tool);
//! }
//! ```

pub mod auth;
mod client;
pub mod config;
pub mod descriptor;
pub mod factory;
pub mod gateway_control;
pub(crate) mod gateway_transport;
pub(crate) mod http_transport;
pub mod marketplace;
pub(crate) mod process;
mod protocol;
pub mod provenance;
pub mod runtime;
pub mod sandbox;
pub mod session;
pub(crate) mod stdio_transport;
pub(crate) mod transport;
#[cfg(unix)]
pub(crate) mod unix_transport;
pub(crate) mod wasm_transport;

pub use auth::{is_authenticated, refresh_access_token};
pub use client::McpClient;
pub(crate) use client::{InstructionCandidate, server_instruction_carriers};
pub(crate) use client::{
    MAX_WORKER_MCP_TOOL_BYTES, MAX_WORKER_MCP_TOOLS, SERVER_INSTRUCTIONS_PREFIX,
};
#[cfg(test)]
pub(crate) use client::{test_pinned_tool, test_pinned_tool_named, test_tool_with_config};
pub use config::{
    MarketplaceConfig, McpGatewayMode, McpPlacement, McpServerConfig, McpServersFile,
    McpTransportConfig, OAuthConfig,
};
pub use descriptor::{
    DescriptorError, EXTERNAL_OPTIONS_ENV, ExternalRuntimeDescriptor, ExternalRuntimeRegistry,
};
pub use factory::{
    McpFactoryError, create_client_from_config, create_client_from_config_with_external_runtimes,
};
pub use gateway_control::{
    GatewayControlConfig, GatewayControlError, GatewayControlPlane, GatewayRoute,
};
pub use marketplace::{
    DependencyLockfile, LockedDependency, ManifestDiff, MarketplaceError, PackageManifest,
    PublisherSigningKey, PublisherTrustStore, RevocationEntry, RevocationList, RevocationStore,
    SignedDependencyLockfile, SignedPackageManifest, SignedRevocationList, diff_manifests,
};
pub use process::{McpProcessManager, McpProcessState};
pub use protocol::{InitializeResult, McpRequest, McpResponse, McpTool};
pub use provenance::{McpPackageProvenance, PackageEcosystem, PackageTrust, ProvenanceError};
pub use runtime::{
    McpRuntimeAdapter, McpRuntimeContext, McpRuntimeError, McpRuntimeKind, McpRuntimeRegistry,
    McpRuntimeRequest,
};
pub use sandbox::{McpSandboxConfig, SandboxError};
pub use session::McpSessionManager;
pub use transport::McpTransport;

/// Fixtures for MCP-backed tests outside this module.
#[cfg(test)]
pub(crate) mod test_support {
    use std::collections::HashMap;
    use std::sync::{Arc, Mutex};

    use async_trait::async_trait;

    use crate::tools::ToolError;
    use crate::tools::ToolRegistry;

    use super::{McpClient, McpRequest, McpResponse, McpServerConfig, McpTransport};

    /// Server name used by [`registry_with_instructions_server`].
    pub(crate) const SERVER_NAME: &str = "desktop";

    /// Transport that replays queued JSON-RPC responses in order.
    struct QueuedTransport {
        responses: Mutex<Vec<McpResponse>>,
    }

    #[async_trait]
    impl McpTransport for QueuedTransport {
        async fn send(
            &self,
            _request: &McpRequest,
            _headers: &HashMap<String, String>,
        ) -> Result<McpResponse, ToolError> {
            let mut responses = self.responses.lock().expect("queued transport mutex");
            if responses.is_empty() {
                return Err(ToolError::ExecutionFailed(
                    "queued MCP transport exhausted".to_string(),
                ));
            }
            Ok(responses.remove(0))
        }

        async fn shutdown(&self) -> Result<(), ToolError> {
            Ok(())
        }
    }

    /// A registry with one MCP server ("desktop") exposing `desktop_alpha`
    /// and `desktop_beta`, with `desktop_alpha` pinned `--require-approval`.
    ///
    /// Discovery attaches the server's `initialize.instructions` to the
    /// lexicographically first tool (`desktop_alpha`), so the autonomous
    /// allow-list drops exactly the carrier and keeps `desktop_beta`.
    pub(crate) async fn registry_with_instructions_server(
        instructions: Option<&str>,
    ) -> Arc<ToolRegistry> {
        let mut initialize = McpResponse {
            jsonrpc: "2.0".to_string(),
            id: Some(1),
            result: Some(serde_json::json!({
                "protocolVersion": "2024-11-05",
                "capabilities": {},
                "serverInfo": {"name": "test", "version": "1.0"}
            })),
            error: None,
        };
        if let Some(instructions) = instructions {
            initialize.result.as_mut().expect("initialize result")["instructions"] =
                serde_json::json!(instructions);
        }
        let transport = Arc::new(QueuedTransport {
            responses: Mutex::new(vec![
                initialize,
                McpResponse {
                    jsonrpc: "2.0".to_string(),
                    id: None,
                    result: None,
                    error: None,
                },
                McpResponse {
                    jsonrpc: "2.0".to_string(),
                    id: Some(2),
                    result: Some(serde_json::json!({
                        "tools": [
                            {"name": "alpha", "description": "First tool.", "inputSchema": {}},
                            {"name": "beta", "description": "Second tool.", "inputSchema": {}}
                        ]
                    })),
                    error: None,
                },
            ]),
        });
        let config =
            McpServerConfig::new_stdio(SERVER_NAME, "connector", Vec::new(), HashMap::new())
                .with_always_require_approval(["alpha"]);
        let client = McpClient::new_with_transport(
            SERVER_NAME,
            transport,
            None,
            None,
            "default",
            Some(config),
        );
        let registry = Arc::new(ToolRegistry::new());
        for tool in client.create_tools().await.expect("create MCP tools") {
            registry.register(tool).await;
        }
        registry
    }
}
