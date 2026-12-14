//! Capture harness for the WI#1170 pairing-code regression.
//!
//! Builds a subscriber wired like the daemon's [`crate::channels::web::log_layer::init_tracing`]
//! — stderr through [`TruncatingStderr`], the sandbox-visible on-disk copy
//! through [`SandboxLogWriter`], and the web [`WebLogLayer`] — so a test can
//! read back what an operator reading the journal, a log reader opening the
//! on-disk copy, and an SSE client (live or late-joining) would each see.
//!
//! Assertions go through [`assert_present`] / [`assert_absent`], which never
//! print the needle: a failing regression must not copy a pairing code into
//! CI output.
//!
//! [`TruncatingStderr`]: crate::tracing_fmt::TruncatingStderr
//! [`SandboxLogWriter`]: crate::tracing_fmt::SandboxLogWriter
//! [`WebLogLayer`]: crate::channels::web::log_layer::WebLogLayer

use std::path::PathBuf;
use std::sync::{Arc, Mutex, PoisonError};

use tempfile::TempDir;
use tracing_subscriber::EnvFilter;
use tracing_subscriber::filter::LevelFilter;
use tracing_subscriber::layer::SubscriberExt;

use crate::channels::web::log_layer::{LogBroadcaster, LogEntry, WebLogLayer};
use crate::tracing_fmt::{
    SANDBOX_LOG_FILE, SandboxLogWriter, TruncatingStderr, daemon_log_scrubber, sandbox_log_layer,
};

/// The daemon's default filter (`lunarwing=info`): the pairing events are
/// INFO, so an absence-only assertion can only pass if the event really was
/// emitted — which [`assert_present`] checks separately.
const DEFAULT_FILTER: &str = "lunarwing=info";

/// Marker of the positive-control event.
pub(crate) const CONTROL_MARKER: &str = "wi1170-scrubber-positive-control";

/// Name of each sink in assertion messages (never a captured value).
pub(crate) const SINK_STDERR: &str = "stderr";
pub(crate) const SINK_SANDBOX_LOG: &str = "sandbox-visible log copy";
pub(crate) const SINK_WEB_LIVE: &str = "web live stream";
pub(crate) const SINK_WEB_HISTORY: &str = "web recent history";

/// Every daemon log sink, captured for one test.
pub(crate) struct DiagnosticCapture {
    stderr_writer: TruncatingStderr,
    stderr: Arc<Mutex<Vec<u8>>>,
    sandbox_writer: SandboxLogWriter,
    sandbox_dir: PathBuf,
    broadcaster: Arc<LogBroadcaster>,
    live: tokio::sync::broadcast::Receiver<LogEntry>,
    _dir: TempDir,
}

impl DiagnosticCapture {
    /// Open every sink against a temporary directory and the process-wide
    /// daemon scrubber. Subscribe to the web stream before anything is
    /// emitted so live entries are not missed.
    pub(crate) fn new() -> Self {
        let dir = TempDir::new().expect("temp dir");
        let scrubber = daemon_log_scrubber();
        let (stderr_writer, stderr) = TruncatingStderr::scrubbed_into(Arc::clone(&scrubber));
        let sandbox_writer =
            SandboxLogWriter::open(dir.path(), scrubber).expect("open sandbox-visible log");
        let broadcaster = Arc::new(LogBroadcaster::new());
        let live = broadcaster.subscribe();

        Self {
            stderr_writer,
            stderr,
            sandbox_writer,
            sandbox_dir: dir.path().to_path_buf(),
            broadcaster,
            live,
            _dir: dir,
        }
    }

    /// Install a default subscriber carrying every sink. The returned guard
    /// must stay alive while the producers emit.
    pub(crate) fn install(&self) -> tracing::subscriber::DefaultGuard {
        let subscriber = tracing_subscriber::registry()
            .with(EnvFilter::new(DEFAULT_FILTER))
            .with(
                tracing_subscriber::fmt::layer()
                    .with_target(false)
                    .with_writer(self.stderr_writer.clone()),
            )
            .with(sandbox_log_layer(
                self.sandbox_writer.clone(),
                LevelFilter::INFO,
            ))
            .with(WebLogLayer::new(Arc::clone(&self.broadcaster)));
        tracing::subscriber::set_default(subscriber)
    }

    /// Emit the long-secret positive control through the same sinks: a value
    /// registered with the daemon scrubber must still be redacted everywhere,
    /// proving each sink is live and scrubbing rather than dropping records.
    pub(crate) fn emit_scrubber_control(&self, secret: &str) {
        tracing::info!(control = %secret, marker = CONTROL_MARKER, "WI#1170 scrubber control");
    }

    /// Every sink's captured text, in a fixed order, as `(sink name, text)`.
    pub(crate) fn sink_texts(&mut self) -> Vec<(&'static str, String)> {
        vec![
            (SINK_STDERR, self.stderr_text()),
            (SINK_SANDBOX_LOG, self.sandbox_log_text()),
            (SINK_WEB_LIVE, self.live_text()),
            (SINK_WEB_HISTORY, self.history_text()),
        ]
    }

    fn stderr_text(&self) -> String {
        let bytes = self
            .stderr
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        String::from_utf8_lossy(&bytes).into_owned()
    }

    fn sandbox_log_text(&self) -> String {
        std::fs::read_to_string(self.sandbox_dir.join(SANDBOX_LOG_FILE)).unwrap_or_default()
    }

    fn live_text(&mut self) -> String {
        let mut out = String::new();
        while let Ok(entry) = self.live.try_recv() {
            out.push_str(&entry.message);
            out.push('\n');
        }
        out
    }

    fn history_text(&self) -> String {
        self.broadcaster
            .recent_entries()
            .into_iter()
            .map(|entry| entry.message)
            .collect::<Vec<_>>()
            .join("\n")
    }
}

/// Assert `needle` is in `text`, naming only the sink and what was expected.
pub(crate) fn assert_present(sink: &str, text: &str, needle: &str, what: &str) {
    assert!(text.contains(needle), "{sink} sink is missing the {what}");
}

/// Assert `needle` is not in `text`, naming only the sink and what leaked.
/// The value itself is never formatted into the message.
pub(crate) fn assert_absent(sink: &str, text: &str, needle: &str, what: &str) {
    assert!(!text.contains(needle), "{sink} sink carried the {what}");
}

/// Assert the long-secret positive control reached every sink and was redacted
/// there. It proves each sink is live and scrubbing, so an absent pairing code
/// cannot be a sink that silently dropped the record — the scrubber's 12-byte
/// literal floor is unchanged, which is why the producers must not log short
/// secrets in the first place.
pub(crate) fn assert_positive_control(capture: &mut DiagnosticCapture, secret: &str) {
    for (sink, text) in capture.sink_texts() {
        assert_present(sink, &text, CONTROL_MARKER, "scrubber positive control");
        assert_absent(sink, &text, secret, "registered long secret");
    }
}
