//! Thread-to-thread messaging via channels.

use crate::types::error::ModelFailureKind;
use crate::types::message::ThreadMessage;
use crate::types::thread::ThreadId;

/// Signal sent to a running thread via its mailbox.
#[derive(Debug)]
pub enum ThreadSignal {
    /// Stop the thread gracefully.
    Stop,
    /// Pause execution (can be resumed later).
    Suspend,
    /// Resume a suspended thread.
    Resume,
    /// Inject a user message into the thread's context.
    InjectMessage(ThreadMessage),
    /// Notification that a child thread completed.
    ChildCompleted {
        child_id: ThreadId,
        outcome: ThreadOutcome,
    },
}

/// Final outcome of a thread's execution.
#[derive(Debug, Clone)]
pub enum ThreadOutcome {
    /// Completed with an optional text response.
    Completed { response: Option<String> },
    /// Thread was stopped by a signal.
    Stopped,
    /// Max iterations reached without completing.
    MaxIterations,
    /// Terminal failure.
    Failed {
        kind: ThreadFailureKind,
        error: String,
    },
    /// A unified execution gate paused the thread.
    GatePaused {
        gate_name: String,
        action_name: String,
        call_id: String,
        parameters: serde_json::Value,
        resume_kind: crate::gate::ResumeKind,
        /// Completed action output that should be injected on resume instead
        /// of re-running the action.
        resume_output: Option<serde_json::Value>,
    },
}

/// Stable internal classification for terminal thread failures.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ThreadFailureKind {
    Model(ModelFailureKind),
    NoProgress,
    ConsecutiveErrors,
    /// Token/time/cost budget exhausted before the task completed (WI#302).
    /// Treated like `MaxIterations` by retry policies: notify, never
    /// auto-retry — each retried fire would spend a fresh budget.
    BudgetExhausted,
    /// A restart or persistence failure left the run's progress uncertain
    /// (WI#1215). Never retry automatically: doing so could duplicate work.
    Interrupted,
    Orchestrator,
    Unknown,
}

/// A mailbox for sending signals to a running thread.
///
/// Each thread gets a `(sender, receiver)` pair. The `ThreadManager` holds
/// the sender; the `ExecutionLoop` holds the receiver.
pub type SignalSender = tokio::sync::mpsc::Sender<ThreadSignal>;
pub type SignalReceiver = tokio::sync::mpsc::Receiver<ThreadSignal>;

/// Create a new signal channel with the given buffer size.
pub fn signal_channel(buffer: usize) -> (SignalSender, SignalReceiver) {
    tokio::sync::mpsc::channel(buffer)
}
