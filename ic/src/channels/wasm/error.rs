//! Error types for WASM channels.

use std::path::PathBuf;

/// Error during WASM channel operations.
#[derive(Debug, thiserror::Error)]
pub enum WasmChannelError {
    #[error("Channel {name} failed to start: {reason}")]
    StartupFailed { name: String, reason: String },

    #[error("Channel {name} callback failed: {reason}")]
    CallbackFailed { name: String, reason: String },

    #[error("Channel {name} WASM execution trapped: {reason}")]
    Trapped { name: String, reason: String },

    #[error("Channel {name} callback '{callback}' timed out")]
    Timeout { name: String, callback: String },

    #[error("Channel {name} execution panicked: {reason}")]
    ExecutionPanicked { name: String, reason: String },

    #[error("Channel {name} emit rate limited")]
    EmitRateLimited { name: String },

    #[error("Channel {name} HTTP path not allowed: {path}")]
    PathNotAllowed { name: String, path: String },

    #[error("Channel {name} polling interval too short: {interval_ms}ms (minimum: {min_ms}ms)")]
    PollIntervalTooShort {
        name: String,
        interval_ms: u32,
        min_ms: u32,
    },

    #[error("Channel {name} workspace path escape attempt: {path}")]
    WorkspaceEscape { name: String, path: String },

    #[error("Channel {name} exhausted fuel limit ({limit})")]
    FuelExhausted { name: String, limit: u64 },

    #[error("IO error: {0}")]
    Io(#[from] std::io::Error),

    #[error("WASM file not found: {0}")]
    WasmNotFound(PathBuf),

    #[error("Capabilities file not found: {0}")]
    CapabilitiesNotFound(PathBuf),

    #[error("Invalid capabilities JSON: {0}")]
    InvalidCapabilities(String),

    #[error("WASM compilation error: {0}")]
    Compilation(String),

    #[error("WASM instantiation error: {0}")]
    Instantiation(String),

    #[error("Invalid channel name: {0}")]
    InvalidName(String),

    #[error("Channel {name} not found")]
    NotFound { name: String },

    #[error("Channel module missing export: {0}")]
    MissingExport(String),

    #[error("Invalid response from WASM: {0}")]
    InvalidResponse(String),

    #[error("Runtime not initialized")]
    RuntimeNotInitialized,

    #[error("Configuration error: {0}")]
    Config(String),

    #[error("Webhook registration failed for channel {name}: {reason}")]
    WebhookRegistration { name: String, reason: String },

    #[error("HTTP request error: {0}")]
    HttpRequest(String),

    #[error("WIT version mismatch: {0}")]
    IncompatibleWitVersion(String),
}

impl From<crate::tools::wasm::WasmError> for WasmChannelError {
    fn from(err: crate::tools::wasm::WasmError) -> Self {
        WasmChannelError::Compilation(err.to_string())
    }
}

/// A guest send callback that failed *after* producing host state (WI#1191).
///
/// The guest-returned error rides out wrapped with the extracted
/// [`ChannelHostState`] so the caller can still drain the guest's log buffer
/// (partial- and total-delivery evidence) before reporting the error.
pub struct WasmSendFailure {
    pub(crate) error: WasmChannelError,
    pub(crate) host_state: Option<crate::channels::wasm::host::ChannelHostState>,
}

impl WasmSendFailure {
    pub(crate) fn new(
        error: WasmChannelError,
        host_state: crate::channels::wasm::host::ChannelHostState,
    ) -> Self {
        Self {
            error,
            host_state: Some(host_state),
        }
    }
}

/// Execution error for the send callbacks (on_respond / on_broadcast) whose
/// guest-result errors need to carry a [`WasmSendFailure`] (WI#1191) while
/// the surrounding `?` operators still convert plain [`WasmChannelError`]s.
pub enum WasmExecutionError {
    /// A plain channel error (trap, panic, workspace read failure, ...).
    Plain(WasmChannelError),
    /// A guest-returned error with the extracted host state attached.
    Guest(WasmSendFailure),
}

impl From<WasmChannelError> for WasmExecutionError {
    fn from(error: WasmChannelError) -> Self {
        WasmExecutionError::Plain(error)
    }
}

impl From<WasmSendFailure> for WasmExecutionError {
    fn from(failure: WasmSendFailure) -> Self {
        WasmExecutionError::Guest(failure)
    }
}
