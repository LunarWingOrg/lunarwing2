//! Capture harness for the WI#1170 pairing-code regression.
//!
//! Builds a subscriber wired like the daemon's [`init_tracing`]: stderr
//! through [`TruncatingStderr`], the sandbox-visible on-disk copy through
//! [`SandboxLogWriter`], and the web [`WebLogLayer`], so a test can read back
//! what an operator reading the journal, a log reader opening the on-disk
//! copy, and an SSE client (live or late-joining) would each see.
//!
//! Assertions go through [`assert_present`] / [`assert_absent`] /
//! [`assert_count`], which never print a captured value: a failing regression
//! must not copy a pairing code into CI output.
//!
//! [`init_tracing`]: crate::channels::web::log_layer::init_tracing
//! [`TruncatingStderr`]: crate::tracing_fmt::TruncatingStderr
//! [`SandboxLogWriter`]: crate::tracing_fmt::SandboxLogWriter
//! [`WebLogLayer`]: crate::channels::web::log_layer::WebLogLayer

use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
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

/// The filter for a producer that emits at DEBUG — the daemon's
/// `RUST_LOG=lunarwing=debug` / runtime log-level switch, with
/// `SANDBOX_TENANT_LOGS=debug` for the sandbox-visible copy.
const DEBUG_FILTER: &str = "lunarwing=debug";

/// Marker of the positive-control event.
pub(crate) const CONTROL_MARKER: &str = "wi1170-scrubber-positive-control";

/// Name of each sink in assertion messages (never a captured value).
pub(crate) const SINK_STDERR: &str = "stderr";
pub(crate) const SINK_SANDBOX_LOG: &str = "sandbox-visible log copy";
pub(crate) const SINK_WEB_LIVE: &str = "web live stream";
pub(crate) const SINK_WEB_HISTORY: &str = "web recent history";

/// Makes every capture's positive-control value distinct.
///
/// The daemon scrubber is process-wide and removes by value, so two captures
/// sharing one control value would unregister each other's: the later
/// capture's control would reach every sink unmasked. A per-instance value
/// cannot be removed by another capture, and a test that needs the overlap
/// case can hold two captures open at once.
static CONTROL_SERIAL: AtomicU64 = AtomicU64::new(0);

/// Every daemon log sink, captured for one test.
pub(crate) struct DiagnosticCapture {
    stderr_writer: TruncatingStderr,
    stderr: Arc<Mutex<Vec<u8>>>,
    sandbox_writer: SandboxLogWriter,
    sandbox_dir: PathBuf,
    broadcaster: Arc<LogBroadcaster>,
    live: tokio::sync::broadcast::Receiver<LogEntry>,
    /// Everything the live stream delivered so far, so a second pass over the
    /// sinks still sees earlier entries.
    live_seen: String,
    /// This capture's own long-secret control; see [`DiagnosticCapture::new`].
    control: String,
    _dir: TempDir,
}

impl Drop for DiagnosticCapture {
    /// Leave the process-wide daemon scrubber as this capture found it, even
    /// when an assertion unwinds.
    fn drop(&mut self) {
        daemon_log_scrubber().remove_secret(&self.control);
    }
}

impl DiagnosticCapture {
    /// Open every sink against a temporary directory and the process-wide
    /// daemon scrubber. Subscribe to the web stream before anything is
    /// emitted so live entries are not missed.
    pub(crate) fn new() -> Self {
        let dir = TempDir::new().expect("temp dir"); // safety: test-only harness
        let control = control_secret(CONTROL_SERIAL.fetch_add(1, Ordering::Relaxed));
        let scrubber = daemon_log_scrubber();
        // A value under the scrubber's 12-byte literal floor is ignored, so a
        // control that was not registered would silently prove nothing.
        assert!(scrubber.add_secret(&control), "control must be registered"); // safety: test-only harness
        let (stderr_writer, stderr) = TruncatingStderr::scrubbed_into(Arc::clone(&scrubber));
        let sandbox_writer = SandboxLogWriter::open(dir.path(), Arc::clone(&scrubber))
            .expect("open sandbox-visible log"); // safety: test-only harness
        let broadcaster = Arc::new(LogBroadcaster::new());
        let live = broadcaster.subscribe();

        Self {
            stderr_writer,
            stderr,
            sandbox_writer,
            sandbox_dir: dir.path().to_path_buf(),
            broadcaster,
            live,
            live_seen: String::new(),
            control,
            _dir: dir,
        }
    }

    /// Install a default subscriber carrying every sink. The returned guard
    /// must stay alive while the producers emit.
    pub(crate) fn install(&self) -> tracing::subscriber::DefaultGuard {
        self.install_with(DEFAULT_FILTER, LevelFilter::INFO)
    }

    /// The same sinks with the daemon's debug filter and the sandbox-visible
    /// copy capped at debug, for a producer that emits at DEBUG.
    pub(crate) fn install_debug(&self) -> tracing::subscriber::DefaultGuard {
        self.install_with(DEBUG_FILTER, LevelFilter::DEBUG)
    }

    fn install_with(
        &self,
        filter: &str,
        tenant_logs_cap: LevelFilter,
    ) -> tracing::subscriber::DefaultGuard {
        let subscriber = tracing_subscriber::registry()
            .with(EnvFilter::new(filter))
            .with(
                tracing_subscriber::fmt::layer()
                    .with_target(false)
                    .with_writer(self.stderr_writer.clone()),
            )
            .with(sandbox_log_layer(
                self.sandbox_writer.clone(),
                tenant_logs_cap,
            ))
            .with(WebLogLayer::new(Arc::clone(&self.broadcaster)));
        tracing::subscriber::set_default(subscriber)
    }

    /// Emit this capture's long-secret positive control through the same
    /// sinks: a value registered with the daemon scrubber must still be
    /// redacted everywhere, proving each sink is live and scrubbing rather
    /// than dropping records.
    pub(crate) fn emit_scrubber_control(&self) {
        tracing::info!(control = %self.control, marker = CONTROL_MARKER, "WI#1170 scrubber control");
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

    /// Wait until the on-disk copy shows `marker`, so a test that depends on a
    /// spawned producer does not race the capture. Returns whether it did.
    pub(crate) async fn wait_for_sandbox_marker(&self, marker: &str) -> bool {
        for _ in 0..200 {
            if self.sandbox_log_text().contains(marker) {
                return true;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        false
    }

    fn stderr_text(&self) -> String {
        let bytes = self
            .stderr
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        // The captured bytes are exactly what the daemon writes; the terminal
        // formatter colours a field name, which would split `name=value` in
        // a text assertion. Colour is a display concern, so it is dropped
        // here rather than in the sink.
        strip_ansi(&String::from_utf8_lossy(&bytes))
    }

    fn sandbox_log_text(&self) -> String {
        std::fs::read_to_string(self.sandbox_dir.join(SANDBOX_LOG_FILE)).unwrap_or_default()
    }

    fn live_text(&mut self) -> String {
        while let Ok(entry) = self.live.try_recv() {
            self.live_seen.push_str(&entry.message);
            self.live_seen.push('\n');
        }
        self.live_seen.clone()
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

/// Synthetic long secret (above the scrubber's 12-byte literal floor) used as
/// the positive control for capture `serial`. Built at runtime so the CI
/// secret scan does not read the source as a credential (WI#287 review S1).
fn control_secret(serial: u64) -> String {
    format!("wi1170-ctl-{serial:04}-{}", "Cq7".repeat(4))
}

/// Drop SGR colour escapes from `text`.
fn strip_ansi(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some((before, after)) = rest.split_once('\u{1b}') {
        out.push_str(before);
        match after.strip_prefix('[') {
            Some(params) => {
                let tail = params.trim_start_matches(|c: char| c.is_ascii_digit() || c == ';');
                rest = tail.strip_prefix('m').unwrap_or(tail);
            }
            None => {
                out.push('\u{1b}');
                rest = after;
            }
        }
    }
    out.push_str(rest);
    out
}

/// Assert `needle` is in `text`, naming only the sink and what was expected.
pub(crate) fn assert_present(sink: &str, text: &str, needle: &str, what: &str) {
    assert!(text.contains(needle), "{sink} sink is missing the {what}"); // safety: test-only harness
}

/// Assert `needle` occurs exactly `expected` times in `text`, naming only the
/// sink, the count and what was expected — never the needle itself.
pub(crate) fn assert_count(sink: &str, text: &str, needle: &str, expected: usize, what: &str) {
    let found = text.matches(needle).count();
    let expected_text = format!("{sink} sink carries {found} of the {what}, expected {expected}");
    assert!(found == expected, "{expected_text}"); // safety: test-only harness
}

/// Assert `field=value` is in `text`, naming only the sink and what was
/// expected. The web stream renders a field value bare and the fmt sinks
/// render it quoted, so both spellings pass.
pub(crate) fn assert_present_field(sink: &str, text: &str, field: &str, value: &str, what: &str) {
    let bare = format!("{field}={value}");
    let quoted = format!("{field}=\"{value}\"");
    assert!(
        text.contains(&bare) || text.contains(&quoted),
        "{sink} sink is missing the {what}"
    ); // safety: test-only harness
}

/// Assert `needle` is not in `text`, naming only the sink and what leaked.
/// The value itself is never formatted into the message.
pub(crate) fn assert_absent(sink: &str, text: &str, needle: &str, what: &str) {
    assert!(!text.contains(needle), "{sink} sink carried the {what}"); // safety: test-only harness
}

/// Assert the long-secret positive control reached every sink and was redacted
/// there. It proves each sink is live and scrubbing, so an absent pairing code
/// cannot be a sink that silently dropped the record — the scrubber's 12-byte
/// literal floor is unchanged, which is why the producers must not log short
/// secrets in the first place.
pub(crate) fn assert_positive_control(capture: &mut DiagnosticCapture) {
    let secret = capture.control.clone();
    for (sink, text) in capture.sink_texts() {
        assert_present(sink, &text, CONTROL_MARKER, "scrubber positive control");
        assert_absent(sink, &text, &secret, "registered long secret");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::channels::wasm::WasmChannel;
    use crate::tools::wasm::{LogEntry, LogLevel};

    /// BAI-2: one capture must not be able to unregister another's control.
    /// Two captures stay open at once, the first is dropped, and the second
    /// emits its control: the shared scrubber removes by value, so a shared
    /// control value would leave the second one unmasked in every sink.
    #[test]
    fn dropping_one_capture_leaves_an_overlapping_control_redacted() {
        let first = DiagnosticCapture::new();
        let second = DiagnosticCapture::new();
        let second_control = second.control.clone();
        assert_ne!(
            first.control, second_control,
            "overlapping captures must not share a control value"
        );

        drop(first);

        let guard = second.install();
        second.emit_scrubber_control();
        drop(guard);

        let mut second = second;
        for (sink, text) in second.sink_texts() {
            assert_present(sink, &text, CONTROL_MARKER, "scrubber positive control");
            assert_absent(sink, &text, &second_control, "registered long secret");
        }
    }
    /// Synthetic eight-byte code, shaped like the ones the pairing store
    /// mints. Built at runtime so the CI secret scan does not read the source
    /// as a credential; never printed by an assertion.
    fn synthetic_code() -> String {
        format!("{}{}", "AB2", "CD3EF")
    }

    // Compile both shipped producers with the WIT upsert/log imports replaced
    // by a thread-local host. Only the outbound transport is a closure.
    mod darkirc {
        include!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../darkirc_channel_for_lunarwing/darkirc/src/pairing.rs"
        ));
    }

    mod weechat {
        include!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../lunarwing_weechat_wss/weechat_relay/src/pairing.rs"
        ));
    }

    mod channel_host {
        use std::cell::RefCell;

        use super::{LogEntry, synthetic_code};
        pub(super) use crate::tools::wasm::LogLevel;

        pub(super) struct PairingUpsertResult {
            pub code: String,
            pub created: bool,
        }

        thread_local! {
            pub(super) static LOGS: RefCell<Vec<LogEntry>> = const { RefCell::new(Vec::new()) };
            pub(super) static UPSERT: RefCell<Option<(&'static str, Option<bool>)>> = const { RefCell::new(None) };
        }

        pub(super) fn pairing_upsert_request(
            channel: &str,
            principal: &str,
            meta_json: &str,
        ) -> Result<PairingUpsertResult, String> {
            let (expected, created) = UPSERT.take().expect("unexpected upsert");
            assert_eq!(channel, expected);
            assert_eq!(principal, "principal");
            let meta: serde_json::Value = serde_json::from_str(meta_json).expect("guest metadata");
            assert_eq!(meta["principal"], principal);
            assert_eq!(meta["nick"], "eve");
            if channel == "weechat" {
                assert_eq!(meta["buffer"], "irc.net.eve");
            }
            let created = created.ok_or_else(|| format!("upsert echo: {}", synthetic_code()))?;
            Ok(PairingUpsertResult {
                code: if created {
                    synthetic_code()
                } else {
                    repeat_code()
                },
                created,
            })
        }

        pub(super) fn repeat_code() -> String {
            format!("{}{}", "XY2", "CD3EF")
        }

        pub(super) fn log(level: LogLevel, message: &str) {
            LOGS.with_borrow_mut(|logs| {
                logs.push(LogEntry {
                    level,
                    message: message.to_owned(),
                    timestamp_millis: 0,
                });
            });
        }
    }

    fn check_guest(channel: &'static str, fail_send: bool) {
        let code = synthetic_code();
        let mut capture = DiagnosticCapture::new();
        let guard = capture.install();
        for created in [Some(true), Some(false), None] {
            channel_host::UPSERT.set(Some((channel, created)));
            let mut sent = false;
            let send = |reply: &str| {
                sent = true;
                assert!(reply.contains(&format!("lunarwing pairing approve {channel} {code}")));
                if fail_send {
                    return Err(format!("upstream echo: {reply}"));
                }
                Ok(())
            };
            match channel {
                "darkirc" => darkirc::request("eve", "principal", send),
                "weechat" => weechat::request("irc.net.eve", "eve", "principal", send),
                _ => unreachable!(),
            }
            assert!(channel_host::UPSERT.take().is_none());
            assert_eq!(sent, created == Some(true));
            let entries = channel_host::LOGS.take();
            for entry in &entries {
                assert_absent(channel, &entry.message, &code, "guest log before filtering");
                assert_absent(
                    channel,
                    &entry.message,
                    &channel_host::repeat_code(),
                    "repeat code",
                );
                assert_absent(channel, &entry.message, "echo:", "upstream error text");
            }
            WasmChannel::drain_guest_logs_for_test(channel, entries);
        }
        capture.emit_scrubber_control();
        drop(guard);

        for (sink, text) in capture.sink_texts() {
            assert_count(sink, &text, "Pairing request for 'eve'", 2, "guest record");
            assert_count(sink, &text, "created=true", 1, "first-request state");
            assert_count(sink, &text, "created=false", 1, "repeat-request state");
            assert_count(sink, &text, "Pairing upsert failed", 1, "upsert failure");
            assert_count(
                sink,
                &text,
                "Failed to send pairing reply",
                usize::from(fail_send),
                "send failure",
            );
            assert_present(sink, &text, channel, "channel name");
            assert_absent(sink, &text, &code, "pairing code");
            assert_absent(sink, &text, &channel_host::repeat_code(), "repeat code");
            assert_absent(sink, &text, "lunarwing pairing approve", "pairing reply");
        }
        assert_positive_control(&mut capture);
    }

    #[test]
    fn darkirc_pairing_producer_and_drain_keep_the_code_private() {
        check_guest("darkirc", false);
        check_guest("darkirc", true);
    }

    #[test]
    fn weechat_pairing_producer_and_drain_keep_the_code_private() {
        check_guest("weechat", false);
        check_guest("weechat", true);
    }

    /// A guest that regressed to logging the code must be caught by the same
    /// assertions, which is what makes the check above meaningful.
    #[test]
    fn a_guest_record_carrying_the_code_is_detected() {
        let code = synthetic_code();
        let leaked = format!("Pairing request for 'eve': code {code}");
        let mut capture = DiagnosticCapture::new();
        let guard = capture.install();
        channel_host::log(LogLevel::Info, &leaked);
        WasmChannel::drain_guest_logs_for_test("darkirc", channel_host::LOGS.take());
        drop(guard);

        for (sink, text) in capture.sink_texts() {
            assert_present(sink, &text, "Pairing request for 'eve'", "guest record");
            assert!(
                text.contains(&code),
                "{sink} sink should show the leaked value in this control"
            );
        }
    }
}
