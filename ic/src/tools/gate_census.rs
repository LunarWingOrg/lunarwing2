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

#![cfg(all(test, feature = "libsql"))]

use std::collections::BTreeSet;
use std::sync::Arc;

use crate::agent::routine_engine::SandboxReadiness;
use crate::config::RoutineConfig;
use crate::context::ContextManager;
use crate::safety::SafetyLayer;
use crate::tools::ToolRegistry;
use crate::tools::tool::ApprovalRequirement;
use crate::workspace::Workspace;
use lunarwing_safety::SafetyConfig;

/// Decision recorded for a registered tool that overrides neither half of the
/// shared-conversation gate.
enum SharedConversationDecision {
    /// A room turn may use it. The text states what the tool can reach and
    /// why that is safe.
    Allowed(&'static str),
    /// Still ungated, and the named work item owns the decision to gate it.
    /// The census fails on a `Pending` entry whose tool is gone, and on any
    /// ungated tool with no entry at all, so a new tool cannot quietly
    /// inherit the permissive defaults.
    Pending(&'static str),
}

/// Registered tools that legitimately override neither half of the gate.
///
/// Anything not listed here must return `false` from
/// `allows_shared_conversation()` or a `requires_approval()` above `Never`.
/// `Pending` entries name the work item that still owns a decision; WI#1004
/// gated the job/routine-history tools and WI#1010 gated the routine
/// lifecycle family, leaving the entries below.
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
    (
        "http",
        SharedConversationDecision::Pending(
            "WI#1002: outbound HTTP reaches the owner's allowlisted network",
        ),
    ),
    (
        "image_generate",
        SharedConversationDecision::Pending(
            "WI#1002: writes generated images into the owner's base dir",
        ),
    ),
    (
        "list_dir",
        SharedConversationDecision::Pending("WI#1002: lists an owner filesystem directory"),
    ),
];

/// Build the registry the census inspects, through the same registration
/// entrypoints the daemon uses for the dependency-free tools plus direct
/// construction where a registration path needs an LLM or engine.
async fn census_registry() -> (Arc<ToolRegistry>, Vec<tempfile::TempDir>) {
    let (store, db_guard) = crate::testing::test_db().await;
    let registry = Arc::new(ToolRegistry::new());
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
        Some(Arc::clone(&store)),
        None,
        None,
        None,
        None,
        None,
    );

    let workspace = Arc::new(Workspace::new_with_db("census", Arc::clone(&store)));
    registry.register_memory_tools(Arc::clone(&workspace));
    let (notify_tx, _notify_rx) = tokio::sync::mpsc::channel(1);
    let engine = Arc::new(crate::agent::routine_engine::RoutineEngine::new(
        RoutineConfig::default(),
        Arc::clone(&store),
        Arc::new(crate::testing::StubLlm::new("census")),
        workspace,
        notify_tx,
        None,
        None,
        Arc::clone(&registry),
        Arc::new(SafetyLayer::new(&SafetyConfig {
            max_output_length: 1_000,
            injection_check_enabled: false,
        })),
        SandboxReadiness::DisabledByConfig,
    ));
    registry.register_routine_tools(store, engine);

    (registry, vec![db_guard])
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

    // WI#1004's four tools, the Engine V2 mission-history target, and the
    // routine lifecycle family WI#1010 gates.
    for name in [
        "job_events",
        "job_status",
        "list_jobs",
        "routine_history",
        "routine_create",
        "routine_list",
        "routine_update",
        "routine_delete",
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
    // reaches and why a room may use it, and `Pending` names the work item
    // that owns the gate.
    for (name, decision) in SHARED_CONVERSATION_ALLOWLIST {
        match decision {
            SharedConversationDecision::Allowed(justification) => assert!(
                justification.len() > 20,
                "{name}'s allowlist justification must state what it reaches: {justification:?}"
            ),
            SharedConversationDecision::Pending(owner) => assert!(
                owner.starts_with("WI#"),
                "{name} is still ungated and must name its owning work item: {owner:?}"
            ),
        }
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
