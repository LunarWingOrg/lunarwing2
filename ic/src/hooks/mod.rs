//! Lifecycle hooks for intercepting and transforming agent operations.
//!
//! The hook system provides 6 well-defined interception points:
//!
//! - **BeforeInbound** — Before processing an inbound user message
//! - **BeforeToolCall** — Before executing a tool call
//! - **BeforeOutbound** — Before sending an outbound response
//! - **OnSessionStart** — When a new session starts
//! - **OnSessionEnd** — When a session ends
//! - **TransformResponse** — Transform the final response before completing a turn
//!
//! Hooks are executed in priority order (lower number = higher priority).
//! Each hook can pass through, modify content, or reject the event.

pub mod bootstrap;
pub mod bundled;
pub mod coordination;
pub mod coordination_knowledge;
pub mod coordination_task;
pub mod hook;
pub mod registry;

pub use bootstrap::{HookBootstrapSummary, bootstrap_hooks};
pub use bundled::{
    HookBundleConfig, HookRegistrationSummary, register_bundle, register_bundled_hooks,
};
pub use coordination::{
    CoordinationHookConfig, CoordinationPresence, CoordinationPromptPolicy, CoordinationState,
    MAX_COORD_AGENT_ID_LEN, PresenceSource, register_coordination_hooks,
    register_coordination_hooks_with_knowledge, register_coordination_hooks_with_tasks,
    valid_coordination_agent_id,
};
pub use coordination_task::{
    CoordTaskLedger, CoordTaskHook, TaskDiagnostics, TaskRecord, TaskShareLimits, TaskState,
};
pub use hook::{Hook, HookContext, HookError, HookEvent, HookFailureMode, HookOutcome, HookPoint};
pub use registry::HookRegistry;
