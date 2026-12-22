use std::collections::HashSet;
use std::sync::Arc;

use crate::extensions::ExtensionManager;
use crate::llm::ToolDefinition;

use super::ToolRegistry;

// Share the planner's list so discovery and lease classification cannot drift.
pub use lunarwing_engine::gate::tool_tier::AUTONOMOUS_TOOL_DENYLIST;

/// Marker rendered by `ToolError::AutonomousUnavailable`. A recorded tool
/// failure carrying it is a policy refusal — the tool was never executed, so
/// the row is not evidence that the tool is broken (WI#1266).
const AUTONOMOUS_UNAVAILABLE_MARKER: &str = "is not available for autonomous execution:";

pub fn is_autonomous_tool_denylisted(tool_name: &str) -> bool {
    AUTONOMOUS_TOOL_DENYLIST.contains(&tool_name)
}

/// Whether a recorded tool-failure message is a policy refusal rather than an
/// execution fault.
pub fn is_autonomous_refusal_message(error_message: &str) -> bool {
    error_message.contains(AUTONOMOUS_UNAVAILABLE_MARKER)
}

pub fn autonomous_unavailable_message(tool_name: &str, owner_id: &str) -> String {
    if is_autonomous_tool_denylisted(tool_name) {
        format!(
            "Tool '{tool_name}' is not available in autonomous jobs or routines. This call cannot succeed unchanged; choose an advertised autonomous tool, or ask the user to run '{tool_name}' interactively."
        )
    } else {
        format!(
            "Tool '{tool_name}' is not currently available for owner '{owner_id}'. Choose an advertised tool, or ask the owner/operator to install, activate, or grant this tool before retrying."
        )
    }
}

pub fn autonomous_unavailable_error(tool_name: &str, owner_id: &str) -> crate::error::ToolError {
    crate::error::ToolError::AutonomousUnavailable {
        name: tool_name.to_string(),
        reason: autonomous_unavailable_message(tool_name, owner_id),
    }
}

/// The model-facing tool list for an autonomous run: the tools visible to
/// `user_id`, narrowed to what `allowed` permits, re-annotated with each MCP
/// server's instructions.
///
/// The autonomous filter can drop exactly the tool that carried its server's
/// instructions at discovery time (WI#986), so they are re-attached to the
/// first surviving tool of each server. Sharing this helper keeps the worker
/// and the lightweight routine path filtering identically, so a tool is never
/// advertised and then refused by the execution gate (WI#1266).
pub async fn autonomous_tool_definitions(
    tools: &ToolRegistry,
    allowed: &HashSet<String>,
    user_id: &str,
) -> Vec<ToolDefinition> {
    let mut defs: Vec<ToolDefinition> = tools
        .tool_definitions_for_user(user_id)
        .await
        .into_iter()
        .filter(|definition| allowed.contains(&definition.name))
        .collect();
    tools.attach_server_instructions(&mut defs).await;
    defs
}

/// The autonomous execution allow-list for a job or routine.
///
/// `owner_id` is the run's identity, not necessarily the tenant owner: a
/// routine created from a shared conversation carries that conversation's
/// JID. Owner equality is therefore enforced per tool through
/// `get_resolved_for_user` — an owner-scoped tool (MCP) is only admitted for
/// its own owner — instead of dropping every active extension when the run's
/// identity differs from `ExtensionManager::owner_id()` (WI#1266). WASM
/// extension tools are unscoped (`owner_user_id() == None`), so they stay
/// subject to the same per-tool owner check as builtins.
pub async fn autonomous_allowed_tool_names(
    tools: &ToolRegistry,
    extension_manager: Option<&Arc<ExtensionManager>>,
    owner_id: &str,
) -> HashSet<String> {
    let mut allowed = tools.builtin_tool_names().await;
    allowed.retain(|name| !is_autonomous_tool_denylisted(name));

    if let Some(extension_manager) = extension_manager {
        allowed.extend(
            extension_manager
                .active_tool_names()
                .await
                .into_iter()
                .filter(|name| !is_autonomous_tool_denylisted(name)),
        );
    }

    // Per-tool opt-outs are independent of the static name denylist. Resolve
    // owner-scoped tools here so lightweight routines inherit this gate too.
    let mut permitted = HashSet::new();
    for name in allowed {
        if let Some((_, tool)) = tools.get_resolved_for_user(&name, owner_id).await
            && tool.allows_autonomous_execution()
        {
            permitted.insert(name);
        }
    }
    permitted
}

#[cfg(test)]
mod tests {
    use std::path::Path;
    use std::time::Duration;

    use async_trait::async_trait;
    use secrecy::SecretString;

    use super::*;
    use crate::context::JobContext;
    use crate::extensions::ExtensionManager;
    use crate::hooks::HookRegistry;
    use crate::secrets::{InMemorySecretsStore, SecretsCrypto, SecretsStore};
    use crate::tools::mcp::{McpProcessManager, McpSessionManager};
    use crate::tools::{Tool, ToolError, ToolOutput};

    struct FakeTool {
        name: &'static str,
    }

    /// Owner-bound tool, as MCP registrations are (`Tool::owner_user_id`).
    struct OwnerScopedTool {
        name: &'static str,
        owner: &'static str,
    }

    #[async_trait]
    impl Tool for OwnerScopedTool {
        fn name(&self) -> &str {
            self.name
        }

        fn description(&self) -> &str {
            "owner-scoped test tool"
        }

        fn owner_user_id(&self) -> Option<&str> {
            Some(self.owner)
        }

        fn parameters_schema(&self) -> serde_json::Value {
            serde_json::json!({
                "type": "object",
                "properties": {},
            })
        }

        async fn execute(
            &self,
            _params: serde_json::Value,
            _ctx: &JobContext,
        ) -> Result<ToolOutput, ToolError> {
            Ok(ToolOutput::text("ok", Duration::from_millis(1)))
        }
    }

    #[async_trait]
    impl Tool for FakeTool {
        fn name(&self) -> &str {
            self.name
        }

        fn description(&self) -> &str {
            "test tool"
        }

        fn allows_autonomous_execution(&self) -> bool {
            self.name != "interactive_only"
        }

        fn parameters_schema(&self) -> serde_json::Value {
            serde_json::json!({
                "type": "object",
                "properties": {},
            })
        }

        async fn execute(
            &self,
            _params: serde_json::Value,
            _ctx: &JobContext,
        ) -> Result<ToolOutput, ToolError> {
            Ok(ToolOutput::text("ok", Duration::from_millis(1)))
        }
    }

    async fn write_test_extension_wasm(tools_dir: &Path, name: &str) {
        tokio::fs::create_dir_all(tools_dir)
            .await
            .expect("create test tools dir");
        tokio::fs::write(tools_dir.join(format!("{name}.wasm")), b"\0asm")
            .await
            .expect("write wasm marker");
    }

    fn make_extension_manager(
        tools: Arc<ToolRegistry>,
        tools_dir: &Path,
        owner_id: &str,
    ) -> Arc<ExtensionManager> {
        let crypto = Arc::new(
            SecretsCrypto::new(SecretString::from(
                "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef",
            ))
            .expect("test crypto"),
        );
        let secrets: Arc<dyn SecretsStore + Send + Sync> =
            Arc::new(InMemorySecretsStore::new(crypto));

        Arc::new(ExtensionManager::new(
            Arc::new(McpSessionManager::new()),
            Arc::new(McpProcessManager::new()),
            secrets,
            tools,
            Some(Arc::new(HookRegistry::default())),
            None,
            tools_dir.to_path_buf(),
            tools_dir.join("channels"),
            None,
            owner_id.to_string(),
            None,
            Vec::new(),
        ))
    }

    #[test]
    fn denylisted_tool_message_names_interactive_unlock_path() {
        let message = autonomous_unavailable_message("restart", "default");

        assert!(message.contains("cannot succeed unchanged"));
        assert!(message.contains("run 'restart' interactively"));
    }

    #[test]
    fn owner_scoped_tool_message_names_install_or_grant_unlock_path() {
        let message = autonomous_unavailable_message("owner_tool", "tenant-a");

        assert!(message.contains("advertised tool"));
        assert!(message.contains("install, activate, or grant"));
    }

    #[tokio::test]
    async fn autonomous_scope_keeps_allowed_builtins_and_blocks_denylisted_builtins() {
        let tools = Arc::new(ToolRegistry::new());
        tools.register_sync(Arc::new(FakeTool { name: "echo" }));
        tools.register_sync(Arc::new(FakeTool { name: "restart" }));
        tools.register_sync(Arc::new(FakeTool { name: "ssh" }));
        tools.register_sync(Arc::new(FakeTool {
            name: "interactive_only",
        }));

        let allowed = autonomous_allowed_tool_names(&tools, None, "default").await;

        assert!(allowed.contains("echo"));
        assert!(!allowed.contains("restart"));
        assert!(!allowed.contains("ssh"));
        assert!(!allowed.contains("interactive_only"));
    }

    #[tokio::test]
    async fn autonomous_scope_includes_active_extension_tools_for_matching_owner() {
        let temp_dir = tempfile::tempdir().expect("tempdir");
        let tools_dir = temp_dir.path().join("wasm-tools");
        let tools = Arc::new(ToolRegistry::new());
        tools
            .register(Arc::new(FakeTool { name: "owner_gate" }))
            .await;
        write_test_extension_wasm(&tools_dir, "owner_gate").await;
        tools
            .register(Arc::new(FakeTool {
                name: "interactive_only",
            }))
            .await;
        write_test_extension_wasm(&tools_dir, "interactive_only").await;
        let manager = make_extension_manager(tools.clone(), &tools_dir, "default");

        let allowed = autonomous_allowed_tool_names(&tools, Some(&manager), "default").await;

        assert!(allowed.contains("owner_gate"));
        assert!(!allowed.contains("interactive_only"));
    }

    #[tokio::test]
    async fn autonomous_scope_excludes_inactive_extension_tools() {
        let temp_dir = tempfile::tempdir().expect("tempdir");
        let tools_dir = temp_dir.path().join("wasm-tools");
        let tools = Arc::new(ToolRegistry::new());
        let manager = make_extension_manager(tools.clone(), &tools_dir, "default");

        let allowed = autonomous_allowed_tool_names(&tools, Some(&manager), "default").await;

        assert!(!allowed.contains("owner_gate"));
    }

    #[tokio::test]
    async fn autonomous_scope_keeps_active_extension_tools_for_room_scoped_run() {
        let temp_dir = tempfile::tempdir().expect("tempdir");
        let tools_dir = temp_dir.path().join("wasm-tools");
        let tools = Arc::new(ToolRegistry::new());
        tools
            .register(Arc::new(FakeTool { name: "owner_gate" }))
            .await;
        write_test_extension_wasm(&tools_dir, "owner_gate").await;
        let manager = make_extension_manager(tools.clone(), &tools_dir, "tenant-owner");

        // A routine created in a shared conversation carries the room JID as
        // its user_id; the active extension tool must still be reachable.
        let allowed =
            autonomous_allowed_tool_names(&tools, Some(&manager), "room@conference.example").await;

        assert!(allowed.contains("owner_gate"));
    }

    /// `register_sync` is what marks a name builtin, so these fixtures start
    /// from the builtin set the allow-list is built from.
    #[tokio::test]
    async fn autonomous_scope_excludes_owner_scoped_tools_for_other_owner() {
        let tools = Arc::new(ToolRegistry::new());
        tools.register_sync(Arc::new(OwnerScopedTool {
            name: "mcp_scoped",
            owner: "tenant-owner",
        }));
        tools.register_sync(Arc::new(FakeTool { name: "unscoped" }));

        let allowed = autonomous_allowed_tool_names(&tools, None, "room@conference.example").await;

        assert!(allowed.contains("unscoped"));
        assert!(!allowed.contains("mcp_scoped"));
    }

    #[tokio::test]
    async fn autonomous_tool_definitions_hide_tools_the_gate_refuses() {
        let tools = Arc::new(ToolRegistry::new());
        tools.register_sync(Arc::new(OwnerScopedTool {
            name: "mcp_scoped",
            owner: "tenant-owner",
        }));
        tools.register_sync(Arc::new(FakeTool { name: "unscoped" }));

        // `unscoped` is the only name the gate permits for a room-scoped run.
        let allowed = autonomous_allowed_tool_names(&tools, None, "room@conference.example").await;
        let defs = autonomous_tool_definitions(&tools, &allowed, "room@conference.example").await;
        let names: Vec<&str> = defs.iter().map(|def| def.name.as_str()).collect();

        assert_eq!(names, vec!["unscoped"]);
    }

    #[test]
    fn refusal_messages_are_distinguishable_from_execution_failures() {
        let refusal = autonomous_unavailable_error("gotify", "room@conference.example").to_string();

        assert!(is_autonomous_refusal_message(&refusal));
        assert!(!is_autonomous_refusal_message(
            "Tool gotify failed: connection refused"
        ));
    }
}
