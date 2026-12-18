//! History and persistence layer.
//!
//! Stores job history, conversations, and actions in PostgreSQL for:
//! - Audit trail
//! - Learning from past executions
//! - Analytics and metrics

mod activity;
#[cfg(feature = "postgres")]
mod analytics;
#[cfg(any(feature = "postgres", feature = "libsql"))]
pub(crate) mod pagination;
/// Durable conversation-role census shared by every history reader and writer.
pub mod roles;
mod store;

pub use activity::ActivityId;
#[cfg(feature = "postgres")]
pub use analytics::{JobStats, ToolStats};
#[cfg(feature = "postgres")]
pub use store::Store;
pub use store::{
    AgentJobRecord, AgentJobSummary, ConversationMessage, ConversationSummary, JobEventRecord,
    LlmCallRecord, MessageCursor, SandboxJobRecord, SandboxJobSummary, SettingRow,
};
