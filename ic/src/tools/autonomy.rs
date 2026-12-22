use std::collections::HashSet;
use std::sync::Arc;

use crate::extensions::ExtensionManager;
use crate::llm::ToolDefinition;

use super::ToolRegistry;

// Share the planner's list so discovery and lease classification cannot drift.
pub use lunarwing_engine::gate::tool_tier::AUTONOMOUS_TOOL_DENYLIST;

pub fn is_autonomous_tool_denylisted(tool_name: &str) -> bool {
    AUTONOMOUS_TOOL_DENYLIST.contains(&tool_name)
}

/// `ToolError::AutonomousUnavailable`'s `Display` template, up to the reason.
const AUTONOMOUS_UNAVAILABLE_CLASS: &str = " is not available for autonomous execution: ";

/// Whether `error_message` is a `ToolError::AutonomousUnavailable` rendered for
/// `tool_name` (WI#1266).
///
/// Matching is anchored on the outer failure class *and* its tool name, not on
/// a loose substring: an `ExecutionFailed` whose detail merely quotes another
/// tool's refusal is a real execution fault and must stay detectable. The
/// reason is never inspected, so a refusal that quotes anything stays a
/// refusal, while an execution error stays an execution error.
pub fn is_autonomous_refusal_message(error_message: &str, tool_name: &str) -> bool {
    refusal_subject(error_message).is_some_and(|subject| subject == tool_name)
}

/// The tool a rendered refusal names, when `error_message` is one.
///
/// `ToolError`'s own `Display` renders `Tool {name} is not available for
/// autonomous execution: {reason}`; `Error::Tool`'s wrapper prefixes it with
/// `Tool error: `. Only the outer class is parsed, so the reason — which may
/// quote another tool's refusal — cannot change the classification.
fn refusal_subject(error_message: &str) -> Option<&str> {
    let body = error_message
        .strip_prefix("Tool error: Tool ")
        .unwrap_or(error_message);
    let body = body.strip_prefix("Tool ").unwrap_or(body);
    let (subject, _reason) = body.split_once(AUTONOMOUS_UNAVAILABLE_CLASS)?;
    // The outer class names a tool, never a sentence: a quoted refusal keeps
    // its `Tool error: Tool ` / `Tool ` prefix on the inner copy, which this
    // single split leaves inside `_reason`.
    if subject.is_empty() || subject.contains(' ') {
        return None;
    }
    Some(subject)
}

/// Whether a rendered message is a policy refusal, when the stored tool name is
/// unknown. Prefer [`is_autonomous_refusal_message`] whenever the row's tool
/// name is at hand.
pub fn is_autonomous_refusal_text(error_message: &str) -> bool {
    refusal_subject(error_message).is_some()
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

pub async fn autonomous_allowed_tool_names(
    tools: &Arc<ToolRegistry>,
    extension_manager: Option<&Arc<ExtensionManager>>,
    owner_id: &str,
) -> HashSet<String> {
    let mut allowed = tools.builtin_tool_names().await;
    allowed.retain(|name| !is_autonomous_tool_denylisted(name));

    if let Some(extension_manager) = extension_manager
        && extension_manager.owner_id() == owner_id
    {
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

    struct FakeTool {
        name: &'static str,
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
    async fn autonomous_scope_excludes_active_extension_tools_for_other_owner() {
        let temp_dir = tempfile::tempdir().expect("tempdir");
        let tools_dir = temp_dir.path().join("wasm-tools");
        let tools = Arc::new(ToolRegistry::new());
        tools
            .register(Arc::new(FakeTool { name: "owner_gate" }))
            .await;
        write_test_extension_wasm(&tools_dir, "owner_gate").await;
        let manager = make_extension_manager(tools.clone(), &tools_dir, "someone-else");

        let allowed = autonomous_allowed_tool_names(&tools, Some(&manager), "default").await;

        assert!(!allowed.contains("owner_gate"));
    }

    /// WI#1266: the per-tool owner gate must still drop an owner-scoped (MCP)
    /// tool for a run whose identity is not its owner.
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

    /// WI#1266: the advertised catalog must never contain a tool the
    /// execution gate would refuse.
    #[tokio::test]
    async fn autonomous_tool_definitions_hide_tools_the_gate_refuses() {
        let tools = Arc::new(ToolRegistry::new());
        tools.register_sync(Arc::new(OwnerScopedTool {
            name: "mcp_scoped",
            owner: "tenant-owner",
        }));
        tools.register_sync(Arc::new(FakeTool { name: "unscoped" }));

        let allowed = autonomous_allowed_tool_names(&tools, None, "room@conference.example").await;
        let defs = autonomous_tool_definitions(&tools, &allowed, "room@conference.example").await;
        let names: Vec<&str> = defs.iter().map(|def| def.name.as_str()).collect();

        assert_eq!(names, vec!["unscoped"]);
    }

    /// WI#1266: a refusal must be recognized by its outer class and tool
    /// name; an execution error quoting another tool's refusal must not be.
    #[test]
    fn refusal_classification_is_anchored_on_the_outer_class() {
        let refusal = autonomous_unavailable_error("gotify", "room@conf.example").to_string();
        let quoting = crate::error::ToolError::ExecutionFailed {
            name: "gotify".to_string(),
            reason: format!("upstream said: {refusal}"),
        }
        .to_string();

        assert!(is_autonomous_refusal_message(&refusal, "gotify"));
        assert!(
            !is_autonomous_refusal_message(&quoting, "gotify"),
            "a real execution failure quoting a refusal must stay detectable"
        );
        assert!(
            !is_autonomous_refusal_message(&refusal, "other_tool"),
            "another tool's refusal is not this tool's refusal"
        );
        assert!(is_autonomous_refusal_text(&refusal));
        assert!(
            !is_autonomous_refusal_text(&quoting),
            "an execution error is classified by its outer class, not its detail"
        );
        assert!(!is_autonomous_refusal_text(
            "Tool gotify failed: connection refused"
        ));
        // The wrapper form the worker stores via `Error::to_string`.
        let wrapped = format!("Tool error: {refusal}");
        assert!(is_autonomous_refusal_message(&wrapped, "gotify"));
    }
}
