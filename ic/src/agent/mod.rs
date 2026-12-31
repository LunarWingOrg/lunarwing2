//! Core agent logic.
//!
//! The agent orchestrates:
//! - Message routing from channels
//! - Job scheduling and execution
//! - Tool invocation with safety
//! - Self-repair for stuck jobs
//! - Proactive heartbeat execution
//! - Routine-based scheduled and reactive jobs
//! - Turn-based session management with undo
//! - Context compaction for long conversations

mod agent_loop;
pub mod agentic_loop;
pub(crate) mod attachment_store;
pub(crate) mod attachments;
mod commands;
pub mod compaction;
pub mod context_monitor;
pub mod cost_guard;
mod dispatch;
mod dispatcher;
mod heartbeat;
mod interrupt;
pub mod job_monitor;
pub mod reflex;
pub(crate) mod response_delivery;
mod router;
pub mod routine;
pub mod routine_engine;
pub(crate) mod scheduler;
mod self_repair;
pub mod session;
mod session_manager;
pub mod submission;
pub mod task;
mod thread_ops;
mod tool_images;
pub mod undo;

#[cfg(all(test, feature = "libsql"))]
#[path = "wi1275_tests.rs"]
mod wi1275_tests;

pub use agent_loop::{Agent, AgentDeps};
pub(crate) use agent_loop::{HARD_KILL_GRACE_SECS, truncate_for_preview};
#[cfg(test)]
pub(crate) use agent_loop::{chat_tool_execution_metadata, forward_routine_notification};
pub use compaction::{CompactionResult, ContextCompactor};
pub use context_monitor::{CompactionStrategy, ContextBreakdown, ContextMonitor};
pub(crate) use dispatcher::wrap_steer_note;
pub use heartbeat::{
    HeartbeatConfig, HeartbeatResult, HeartbeatRunner, spawn_heartbeat, spawn_heartbeat_with_sweep,
};
pub use reflex::{
    EvictionConfig, FuzzyConfig, ReflexCompiler, ReflexRouter, normalize_pattern,
    spawn_reflex_compiler, spawn_reflex_evictor,
};
pub use router::{MessageIntent, Router};
pub use routine::{Routine, RoutineAction, RoutineRun, Trigger};
pub use routine_engine::{RoutineEngine, SandboxReadiness, SandboxReadinessProbe};
pub(crate) use scheduler::dispatch_fingerprint;
pub use scheduler::{
    DISPATCH_FINGERPRINT_METADATA, DISPATCH_KEY_METADATA, DispatchOutcome, Scheduler, SchedulerDeps,
};
#[cfg(test)]
pub(crate) use self_repair::DefaultSelfRepair;
pub use self_repair::{BrokenTool, RepairResult, RepairTask, SelfRepair, StuckJob};
pub use session::{PendingApproval, PendingAuth, Session, Thread, ThreadState, Turn, TurnState};
pub use session_manager::SessionManager;
pub use submission::{Submission, SubmissionParser, SubmissionResult};
pub use task::{Task, TaskContext, TaskHandler, TaskOutput};
pub use undo::{Checkpoint, UndoManager};
