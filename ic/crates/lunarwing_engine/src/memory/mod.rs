//! Memory document system.
//!
//! - [`MemoryStore`] — project-scoped document CRUD
//! - [`RetrievalEngine`] — context building from project docs via keyword search

pub mod insights;
pub mod retrieval;
pub mod skill_tracker;
pub mod store;

pub use retrieval::{ConversationScope, RetrievalEngine};
pub use skill_tracker::SkillTracker;
pub use store::MemoryStore;
