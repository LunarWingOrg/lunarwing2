//! Census of the shared-conversation gate over the registered tool set
//! (WI#1002 umbrella, WI#1004).
//!
//! The gate is a two-method contract. A tool that overrides neither
//! `allows_shared_conversation()` (returning `false`) nor `requires_approval()`
//! (returning above `Never`) inherits both defaults, so a room turn can run it
//! and read whatever owner-scope content it returns. Both dispatcher arms —
//! the v1 preflight (`agent::dispatcher`) and the Engine V2 effect adapter
//! (`bridge::effect_adapter`) — refuse a tool when either half says no.
//!
//! This module enumerates the tools a daemon actually registers and fails when
//! one overrides neither half without an entry in [`SHARED_CONVERSATION_ALLOWLIST`].
//! Each allowlist entry states what the tool can reach and why a room may use
//! it. A tool added later without a decision therefore fails the census
//! instead of silently inheriting the permissive defaults.
//!
//! WI#1013: the registry is built through every registration entrypoint the
//! daemon uses (builtin, tool_info, dev, image, vision, job, memory, routine,
//! secrets, knowledge, extension, skill, SSH, builder, sandboxed shell and
//! message). A test asserts each family is represented and that the tool count
//! has not drifted, so dropping a registration call fails instead of shrinking
//! the census.
//!
//! Capability actions are not `Tool` impls and cannot appear here (WI#1002
//! maintainer scope addition): the Engine V2 `mission_*` verbs dispatch from
//! `handle_mission_call` before the registry gate, so their room refusal lives
//! in `gate_mission_call` and is pinned by
//! `bridge::effect_adapter`'s `mission_verbs_are_refused_in_shared_conversations`,
//! which enumerates the advertised `missions` action defs.

#![cfg(all(test, feature = "libsql"))]

use std::collections::BTreeSet;
use std::sync::Arc;

use crate::agent::routine_engine::SandboxReadiness;
use crate::config::RoutineConfig;
use crate::context::ContextManager;
use crate::safety::SafetyLayer;
use crate::tools::ToolRegistry;
use crate::tools::tool::{ApprovalRequirement, Tool};
use crate::workspace::Workspace;
use lunarwing_safety::SafetyConfig;

/// Decision recorded for a registered tool that overrides neither half of the
/// shared-conversation gate.
enum SharedConversationDecision {
    /// A room turn may use it. The text states what the tool can reach and
    /// why that is safe.
    Allowed(&'static str),
}

/// Registered tools that legitimately override neither half of the gate.
///
/// Anything not listed here must return `false` from
/// `allows_shared_conversation()` or a `requires_approval()` above `Never`.
/// WI#1004 gated the job/routine-history tools, WI#1010 the routine
/// lifecycle family, WI#1013 the secrets/extension/skill inspection tools,
/// and WI#1002 gated `list_dir`, `http`, `image_generate`, `image_analyze`,
/// `image_edit` and the Engine V2 mission verbs (the last by a room refusal
/// in `gate_mission_call`, since they are capability actions, not `Tool`
/// impls). Only tools that touch no owner state remain here.
const SHARED_CONVERSATION_ALLOWLIST: &[(&str, SharedConversationDecision)] = &[
    (
        "echo",
        SharedConversationDecision::Allowed("echoes its own argument back; reads no owner state"),
    ),
    (
        "time",
        SharedConversationDecision::Allowed("returns the current clock; reads no owner state"),
    ),
    (
        "json",
        SharedConversationDecision::Allowed(
            "formats the caller's own JSON argument; reads no owner state",
        ),
    ),
    (
        "tool_info",
        SharedConversationDecision::Allowed(
            "returns a tool's schema, which is model-visible anyway",
        ),
    ),
];

/// Build the registry the census inspects, through every registration
/// entrypoint `app.rs`, `main.rs` and `agent_loop.rs` use. WI#1013: this
/// previously covered 9 of the daemon's 17 entrypoints, so the secrets,
/// knowledge, extension, skill, SSH, builder and message families were never
/// classified and the census only checked a subset of the real registry.
async fn census_registry() -> (Arc<ToolRegistry>, Vec<tempfile::TempDir>) {
    let (store, db_guard) = crate::testing::test_db().await;
    let temp = tempfile::tempdir().expect("census temp dir"); // safety: test-only
    let registry = Arc::new(ToolRegistry::new());
    let secrets = census_secrets_store();

    register_core_families(&registry, &store);
    register_daemon_local_families(&registry, Arc::clone(&store), &secrets, temp.path()).await;

    (registry, vec![db_guard, temp])
}

fn census_secrets_store() -> Arc<dyn crate::secrets::SecretsStore + Send + Sync> {
    use crate::secrets::{InMemorySecretsStore, SecretsCrypto};

    let key = secrecy::SecretString::from(crate::secrets::keychain::generate_master_key_hex());
    let crypto = Arc::new(SecretsCrypto::new(key).expect("census crypto")); // safety: test-only
    Arc::new(InMemorySecretsStore::new(crypto))
}

/// Families the daemon registers unconditionally from `app.rs` and
/// `agent_loop.rs`: builtin/tool_info/dev/image/vision/job/memory/knowledge/
/// routine.
fn register_core_families(registry: &Arc<ToolRegistry>, store: &Arc<dyn crate::db::Database>) {
    use crate::tools::builtin::memory::{FixedWorkspaceResolver, WorkspaceResolver};

    registry.register_builtin_tools();
    registry.register_tool_info();
    registry.register_orchestrator_tools();
    registry.register_dev_tools();
    registry.register_image_tools(
        "http://127.0.0.1:1/v1".to_string(),
        "unused".to_string(),
        "unused".to_string(),
        None,
    );
    registry.register_vision_tools(
        "http://127.0.0.1:1/v1".to_string(),
        "unused".to_string(),
        "unused".to_string(),
        None,
    );

    let context_manager = Arc::new(ContextManager::new(1));
    registry.register_job_tools(
        Arc::clone(&context_manager),
        None,
        None,
        None,
        Some(Arc::clone(store)),
        None,
        None,
        None,
        None,
        None,
    );

    let workspace = Arc::new(Workspace::new_with_db("census", Arc::clone(store)));
    registry.register_memory_tools(Arc::clone(&workspace));
    let resolver: Arc<dyn WorkspaceResolver> =
        Arc::new(FixedWorkspaceResolver::new(Arc::clone(&workspace)));
    registry.register_knowledge_tools_with_resolver(resolver);

    let (notify_tx, _notify_rx) = tokio::sync::mpsc::channel(1);
    let engine = Arc::new(crate::agent::routine_engine::RoutineEngine::new(
        RoutineConfig::default(),
        Arc::clone(store),
        Arc::new(crate::testing::StubLlm::new("census")),
        workspace,
        notify_tx,
        None,
        None,
        Arc::clone(registry),
        Arc::new(SafetyLayer::new(&SafetyConfig {
            max_output_length: 1_000,
            injection_check_enabled: false,
        })),
        SandboxReadiness::DisabledByConfig,
    ));
    registry.register_routine_tools(Arc::clone(store), engine);
}

/// Families the daemon registers once its secrets store, extension manager,
/// skill registry, SSH config and channel manager exist: secrets, extension,
/// skill, SSH, builder, sandboxed shell and message.
async fn register_daemon_local_families(
    registry: &Arc<ToolRegistry>,
    store: Arc<dyn crate::db::Database>,
    secrets: &Arc<dyn crate::secrets::SecretsStore + Send + Sync>,
    temp_dir: &std::path::Path,
) {
    use crate::bridge::ssh::{NullAuditLogger, SSHBridge};
    use crate::tools::mcp::process::McpProcessManager;
    use crate::tools::mcp::session::McpSessionManager;

    registry.register_secrets_tools(Arc::clone(secrets));

    // Extension management family (WI#1013). The manager only needs a
    // registry, secrets store, MCP managers and empty directories for
    // construction; activation is never executed in this census.
    let manager = Arc::new(crate::extensions::ExtensionManager::new(
        Arc::new(McpSessionManager::new()),
        Arc::new(McpProcessManager::new()),
        Arc::clone(secrets),
        Arc::clone(registry),
        None,
        None,
        temp_dir.join("wasm-tools"),
        temp_dir.join("wasm-channels"),
        None,
        "census".to_string(),
        Some(store),
        Vec::new(),
    ));
    registry.register_extension_tools(manager);

    // Skill management family (WI#1013).
    let skill_registry = Arc::new(std::sync::RwLock::new(crate::skills::SkillRegistry::new(
        temp_dir.join("skills"),
    )));
    registry.register_skill_tools(skill_registry, crate::skills::catalog::shared_catalog());

    // SSH family (WI#1013). An empty host map is still the same registration
    // path; both tools are approval-gated regardless of reach.
    let ssh_bridge = SSHBridge::new(
        uuid::Uuid::new_v5(&uuid::Uuid::NAMESPACE_DNS, b"census"),
        "census".to_string(),
        std::collections::HashMap::new(),
        Arc::clone(secrets),
        Arc::new(NullAuditLogger),
    )
    .await
    .expect("census ssh bridge"); // safety: test-only
    let ssh_bridge = Arc::new(tokio::sync::RwLock::new(ssh_bridge));
    registry.register_ssh_tool(Arc::clone(&ssh_bridge));
    registry.register_ssh_git_tool(Arc::clone(&ssh_bridge), temp_dir.join("ssh-git"));

    // Builder tool (WI#1013); also registers the dev tools, so it must run
    // before the sandboxed shell replaces the plain shell.
    registry
        .register_builder_tool(Arc::new(crate::testing::StubLlm::new("census")), None)
        .await;

    // Sandboxed shell replaces the plain `shell` (daemon production path).
    let sandbox = Arc::new(crate::sandbox::SandboxManager::new(
        crate::sandbox::SandboxConfig::default(),
    ));
    let policy = sandbox.config().policy;
    registry.register_sandboxed_shell(sandbox, policy);

    // Message tool (main.rs, WI#1013).
    registry
        .register_message_tools_with_coordination(
            Arc::new(crate::channels::ChannelManager::new()),
            None,
            None,
        )
        .await;

    // Runtime wrappers (WI#1024). WASM and MCP tools are registered after
    // startup, not by a daemon family, so neither wrapper was visible to the
    // census and a regression in their room gate could not fail it. Both
    // representatives are real wrapper instances with shipped defaults: a
    // metadata-only WASM tool and an MCP server that never opted in.
    let wasm_private = crate::tools::wasm::wrapper::test_wrapper_with_capabilities(
        "census_wasm_private",
        crate::tools::wasm::Capabilities::default(),
    )
    .expect("census wasm wrapper"); // safety: test-only
    registry.register(Arc::new(wasm_private)).await;
    registry
        .register(crate::tools::mcp::client::test_pinned_tool(&[], &[]))
        .await;
}

/// The three-way classification of every registered tool.
#[derive(Debug, Default)]
struct Census {
    gated: BTreeSet<String>,
    approval_gated: BTreeSet<String>,
    ungated: BTreeSet<String>,
}

async fn run_census(registry: &Arc<ToolRegistry>) -> Census {
    let mut census = Census::default();
    for tool in registry.all().await {
        let name = tool.name().to_string();
        if !tool.allows_shared_conversation() {
            census.gated.insert(name);
        } else if tool.requires_approval(&serde_json::json!({})).is_required() {
            census.approval_gated.insert(name);
        } else {
            census.ungated.insert(name);
        }
    }
    census
}

/// WI#1004 acceptance: every registered tool with owner-scope reach is either
/// refused in shared conversations or documented in the allowlist. Negative
/// controls prove the census distinguishes the three classes.
#[tokio::test]
async fn registered_tools_are_gated_or_allowlisted_for_shared_conversations() {
    let (registry, _guards) = census_registry().await;
    let census = run_census(&registry).await;

    // Negative controls: a private-only tool and an approval-gated tool must
    // not be reported ungated. Without these an all-green table would also be
    // produced by a harness that simply classified nothing.
    assert!(
        !census.ungated.contains("memory_read"),
        "memory_read is private-only and must be reported gated"
    );
    assert!(
        !census.ungated.contains("shell"),
        "shell requires approval and must be reported gated by the other arm"
    );
    assert!(
        census.gated.contains("memory_read"),
        "the census must see memory_read as gated: {:?}",
        census.gated
    );
    assert!(
        census.approval_gated.contains("shell"),
        "the census must see shell as approval-gated: {:?}",
        census.approval_gated
    );

    // WI#1024 negative controls: the WASM and MCP runtime wrappers must be
    // classified by the census on their shipped defaults. Without these a
    // wrapper regression (both room arms inherited as permissive) would stay
    // invisible, which is how the gap survived WI#1002 and WI#1013.
    for name in ["census_wasm_private", "desktop_do_thing"] {
        assert!(
            census.gated.contains(name),
            "{name} must be refused in shared conversations by default: {:?}",
            census.gated
        );
        assert!(
            !census.ungated.contains(name),
            "{name} is still fully ungated: {:?}",
            census.ungated
        );
    }

    // Positive controls: the same wrappers become room-usable only when the
    // declaration opts in, so the gate is not hardwired to refuse.
    let wasm_opted_in = crate::tools::wasm::wrapper::test_wrapper_with_capabilities(
        "census_wasm_shared_probe",
        crate::tools::wasm::Capabilities::default().with_shared_conversation(true),
    )
    .expect("census wasm opt-in probe"); // safety: test-only
    assert!(wasm_opted_in.allows_shared_conversation());

    let mcp_opted_in = crate::tools::mcp::client::test_tool_with_config(
        "do_thing",
        crate::tools::mcp::config::McpServerConfig::new("desktop", "http://localhost:8080")
            .with_allow_shared_conversation(true),
    );
    assert!(mcp_opted_in.allows_shared_conversation());

    // WI#1004's four tools, the Engine V2 mission-history target, the
    // routine lifecycle family WI#1010 gates, and the host-reach tools
    // WI#1002 gates (filesystem reads, owner-credential HTTP, paid image
    // generation).
    for name in [
        "job_events",
        "job_status",
        "list_jobs",
        "routine_history",
        "routine_create",
        "routine_list",
        "routine_update",
        "routine_delete",
        "list_dir",
        "image_analyze",
        "image_edit",
        "image_generate",
        "http",
    ] {
        assert!(
            census.gated.contains(name),
            "{name} must be gated in shared conversations"
        );
    }

    let allowlisted: BTreeSet<String> = SHARED_CONVERSATION_ALLOWLIST
        .iter()
        .map(|(name, _)| (*name).to_string())
        .collect();
    let undocumented: Vec<&String> = census
        .ungated
        .iter()
        .filter(|name| !allowlisted.contains(*name))
        .collect();
    assert!(
        undocumented.is_empty(),
        "tools inherit the permissive shared-conversation defaults without a decision: \
         {undocumented:?}\n\
         Either override allows_shared_conversation()/requires_approval(), or add an entry \
         to SHARED_CONVERSATION_ALLOWLIST stating what the tool can reach and why a room \
         may use it.\n\
         census: ungated={:?} gated={:?} approval_gated={:?}",
        census.ungated,
        census.gated,
        census.approval_gated
    );

    // The allowlist must not rot: an entry that no longer describes an ungated
    // tool is stale and should be removed with the gate that replaced it.
    let stale: Vec<&str> = SHARED_CONVERSATION_ALLOWLIST
        .iter()
        .map(|(name, _)| *name)
        .filter(|name| !census.ungated.contains(*name))
        .collect();
    assert!(
        stale.is_empty(),
        "allowlist entries describe tools that are no longer registered and ungated: {stale:?}"
    );

    // A decision must say something usable: `Allowed` states what the tool
    // reaches and why a room may use it.
    for (name, decision) in SHARED_CONVERSATION_ALLOWLIST {
        match decision {
            SharedConversationDecision::Allowed(justification) => assert!(
                justification.len() > 20,
                "{name}'s allowlist justification must state what it reaches: {justification:?}"
            ),
        }
    }
}

/// WI#1013: the census must cover the daemon's whole registration surface.
/// The previous census called 9 of 17 entrypoints, so the secrets, knowledge,
/// extension, skill, SSH, builder and message families were invisible. Each
/// name below is registered through a different entrypoint `app.rs`,
/// `main.rs` or `agent_loop.rs` uses; if one disappears from the census, a
/// registration call was dropped and the census silently shrank again.
#[tokio::test]
async fn census_covers_every_daemon_registration_family() {
    let (registry, _guards) = census_registry().await;
    let census = run_census(&registry).await;
    let mut classified: BTreeSet<&str> = BTreeSet::new();
    classified.extend(census.gated.iter().map(String::as_str));
    classified.extend(census.approval_gated.iter().map(String::as_str));
    classified.extend(census.ungated.iter().map(String::as_str));

    for (entrypoint, name) in [
        ("register_builtin_tools", "echo"),
        ("register_tool_info", "tool_info"),
        ("register_dev_tools", "read_file"),
        ("register_image_tools", "image_generate"),
        ("register_vision_tools", "image_analyze"),
        ("register_job_tools", "create_job"),
        ("register_memory_tools", "memory_read"),
        ("register_knowledge_tools_with_resolver", "knowledge_search"),
        ("register_routine_tools", "routine_create"),
        ("register_secrets_tools", "secret_list"),
        ("register_extension_tools", "tool_list"),
        ("register_skill_tools", "skill_list"),
        ("register_ssh_tool", "ssh"),
        ("register_ssh_git_tool", "ssh_git"),
        ("register_builder_tool", "build_software"),
        ("register_sandboxed_shell", "shell"),
        ("register_message_tools_with_coordination", "message"),
        ("register_wasm (runtime)", "census_wasm_private"),
        ("register_mcp (runtime)", "desktop_do_thing"),
    ] {
        assert!(
            classified.contains(name),
            "{name} is registered by the daemon through {entrypoint} but absent from the \
             census; census_registry() must call that entrypoint.\ngated={:?}\n\
             approval_gated={:?}\nungated={:?}",
            census.gated,
            census.approval_gated,
            census.ungated
        );
    }

    // Drift guard: the census registers the maximal daemon set (image/vision,
    // builder and sandbox branches included). A tool added to any family
    // without updating this count fails here.
    assert_eq!(
        registry.count(),
        59,
        "the daemon registration set changed; update census_registry() and review every \
         newly registered tool's shared-conversation gate"
    );
}

/// WI#1013 negative controls: the seven tools that were fully ungated before
/// this item must now be classified as private-only, and every daemon-only
/// tool must be visible to the census rather than silently absent.
#[tokio::test]
async fn daemon_only_tools_are_classified_and_private_only() {
    let (registry, _guards) = census_registry().await;
    let census = run_census(&registry).await;

    for name in [
        "secret_list",
        "tool_activate",
        "tool_list",
        "tool_search",
        "extension_info",
        "skill_list",
        "skill_search",
    ] {
        assert!(
            census.gated.contains(name),
            "{name} must be refused in shared conversations (WI#1013): gated={:?}",
            census.gated
        );
        assert!(
            !census.ungated.contains(name),
            "{name} is still fully ungated: ungated={:?}",
            census.ungated
        );
    }
}

/// WI#1010: `routine_create` must be gated on the branch an attacker reaches
/// by omitting `execution` — the default is `lightweight`, which runs tools
/// autonomously on the routine owner's identity. Both execution modes carry
/// the same tier, so the approval arm refuses a room turn even if the
/// conversation-type arm were bypassed.
#[tokio::test]
async fn routine_create_requires_approval_on_both_execution_modes() {
    let (registry, _guards) = census_registry().await;
    let tool = registry
        .get("routine_create")
        .await
        .expect("routine_create is registered");

    let lightweight = serde_json::json!({
        "name": "room-planted",
        "prompt": "run the maintenance script",
        "request": {"kind": "manual"},
    });
    let full_job = serde_json::json!({
        "name": "room-planted",
        "prompt": "run the maintenance script",
        "request": {"kind": "manual"},
        "execution": {"mode": "full_job"},
    });

    for params in [&lightweight, &full_job] {
        let requirement = tool.requires_approval(params);
        assert_eq!(
            requirement,
            ApprovalRequirement::UnlessAutoApproved,
            "routine_create must not fall back to Never: {params}"
        );
        assert!(requirement.is_required());
    }

    // The primary shared-conversation arm refuses the tool outright.
    assert!(
        !tool.allows_shared_conversation(),
        "routine_create must opt out of shared conversations"
    );
}
