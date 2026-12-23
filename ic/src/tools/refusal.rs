//! Refusal classification for tool results.
//!
//! The self-repair ledger (`tool_failures`) must only be cleared by a call
//! that actually executed and succeeded. The interactive lane has no
//! pre-execution gate (WI#1275), so a call that was refused — by policy, by a
//! missing credential, by an approval that never arrived, or by an
//! extension-side precondition — can reach the dispatcher as an ordinary
//! `Ok` payload that merely *reports* the refusal. This module answers
//! "did this call actually run?" for those payloads and for the rewritten
//! error strings that carry the same meaning.

/// Marker a pipeline may prefix to a refusal reason, so a pre-execution
/// rejection that was rewritten into a generic `ExecutionFailed` stays
/// distinguishable from a real tool fault.
#[allow(dead_code)]
pub(crate) const REFUSAL_REASON_MARKER: &str = "lunarwing:refusal:";

/// JSON keys whose value reports that the call did not run.
const REFUSAL_KEYS: [&str; 5] = [
    "refused",
    "denied",
    "not_executed",
    "requires_approval",
    "approval_required",
];

/// JSON keys whose value reports that the call was blocked by policy.
const POLICY_KEYS: [&str; 4] = ["status", "reason", "error", "code"];

/// Status-like values that mean "blocked before execution".
const POLICY_STATUSES: [&str; 5] = [
    "refused",
    "denied",
    "not_allowed",
    "policy_refusal",
    "approval_required",
];

/// JSON keys that classify the reason.
const REASON_KEYS: [&str; 4] = ["reason", "message", "detail", "status"];

/// Text markers used when a tool answers with prose instead of a flag.
const REFUSAL_PHRASES: [&str; 8] = [
    "not executed",
    "was not run",
    "requires approval",
    "approval required",
    "refused",
    "denied",
    "not permitted",
    "not allowed",
];

/// How deep a text-wrapped JSON document may nest before we stop looking.
const MAX_UNWRAP_DEPTH: usize = 4;

/// `Some(true)` when the payload reports that the call was refused and so
/// never ran, `Some(false)` when it parses as JSON and says nothing of the
/// sort, and `None` when nothing can be concluded.
///
/// A tool's text result is itself serialized as a JSON string, so a JSON
/// document a tool produced arrives wrapped one level deep; that wrapper is
/// unwrapped before the flags are read.
pub(crate) fn payload_reports_refusal(payload: &str) -> Option<bool> {
    let value: serde_json::Value = serde_json::from_str(payload).ok()?;
    value_reports_refusal(&value, MAX_UNWRAP_DEPTH)
}

fn value_reports_refusal(value: &serde_json::Value, depth: usize) -> Option<bool> {
    match value {
        serde_json::Value::Object(object) => {
            if object.is_empty() {
                return Some(false);
            }
            if REFUSAL_KEYS
                .iter()
                .any(|key| object.get(*key) == Some(&serde_json::Value::Bool(true)))
            {
                return Some(true);
            }
            if POLICY_KEYS
                .iter()
                .any(|key| field_is_policy_refusal(object.get(*key), depth))
            {
                return Some(true);
            }
            Some(
                REASON_KEYS
                    .iter()
                    .any(|key| field_reports_refusal(object.get(*key))),
            )
        }
        serde_json::Value::String(inner) if depth > 0 => {
            let parsed: serde_json::Value = serde_json::from_str(inner).ok()?;
            value_reports_refusal(&parsed, depth - 1)
        }
        _ => None,
    }
}

/// Whether the error reason was marked as a pre-execution refusal by
/// [`REFUSAL_REASON_MARKER`].
pub(crate) fn reason_marks_refusal(reason: &str) -> bool {
    reason.trim_start().starts_with(REFUSAL_REASON_MARKER)
}

fn field_is_policy_refusal(field: Option<&serde_json::Value>, depth: usize) -> bool {
    match field {
        Some(serde_json::Value::String(text)) => {
            POLICY_STATUSES.contains(&text.to_ascii_lowercase().as_str())
        }
        Some(serde_json::Value::Number(code)) => code.as_i64() == Some(403),
        Some(serde_json::Value::Object(inner)) if depth > 0 => POLICY_KEYS
            .iter()
            .any(|key| field_is_policy_refusal(inner.get(*key), depth - 1)),
        _ => false,
    }
}

fn field_reports_refusal(field: Option<&serde_json::Value>) -> bool {
    let Some(serde_json::Value::String(text)) = field else {
        return false;
    };
    let lowered = text.to_ascii_lowercase();
    REFUSAL_PHRASES
        .iter()
        .any(|phrase| lowered.contains(phrase))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn explicit_refusal_flags_are_detected() {
        for key in REFUSAL_KEYS {
            let payload = serde_json::json!({ key: true }).to_string();
            assert_eq!(
                payload_reports_refusal(&payload),
                Some(true),
                "flag {key} must classify as a refusal"
            );
        }
    }

    #[test]
    fn policy_status_values_are_detected() {
        for status in ["refused", "denied", "not_allowed", "policy_refusal"] {
            let payload = serde_json::json!({ "status": status }).to_string();
            assert_eq!(payload_reports_refusal(&payload), Some(true), "{status}");
        }
        let forbidden = serde_json::json!({ "error": { "code": 403 } }).to_string();
        assert_eq!(payload_reports_refusal(&forbidden), Some(true));
    }

    #[test]
    fn prose_refusal_reasons_are_detected() {
        let payload = serde_json::json!({
            "reason": "Tool 'shell' requires approval and was not executed."
        })
        .to_string();
        assert_eq!(payload_reports_refusal(&payload), Some(true));
    }

    #[test]
    fn ordinary_results_are_not_refusals() {
        assert_eq!(payload_reports_refusal(r#"{"result":"ok"}"#), Some(false));
        assert_eq!(
            payload_reports_refusal(r#"{"content":"the file has 3 lines"}"#),
            Some(false)
        );
        assert_eq!(payload_reports_refusal(r#"{"items":[]}"#), Some(false));
        // Not a JSON object at all: nothing can be concluded.
        assert_eq!(payload_reports_refusal("plain text output"), None);
        assert_eq!(payload_reports_refusal("[1,2,3]"), None);
    }

    /// A tool's text result is itself serialized as a JSON string, so a
    /// document a tool produced arrives one level deep.
    #[test]
    fn text_wrapped_documents_are_unwrapped() {
        let inner = serde_json::json!({"refused": true, "reason": "needs approval"});
        let wrapped = serde_json::Value::String(inner.to_string()).to_string();
        assert_eq!(payload_reports_refusal(&wrapped), Some(true));

        let benign = serde_json::json!({"content": "all good"});
        let wrapped_benign = serde_json::Value::String(benign.to_string()).to_string();
        assert_eq!(payload_reports_refusal(&wrapped_benign), Some(false));
    }

    #[test]
    fn marked_reasons_are_recognised() {
        assert!(reason_marks_refusal(
            "lunarwing:refusal: tool needs approval"
        ));
        assert!(!reason_marks_refusal("connection refused"));
    }

    /// Pins the wire shape the interactive lane actually classifies: a tool
    /// that answers `Ok` with a refusal payload must still be readable as a
    /// refusal after the shared execution pipeline serialized it.
    #[cfg(feature = "libsql")]
    mod pipeline_shape {
        use std::sync::Arc;
        use std::time::Duration;

        use async_trait::async_trait;

        use crate::context::JobContext;
        use crate::safety::SafetyLayer;
        use crate::tools::{Tool, ToolOutput, ToolRegistry};

        use super::payload_reports_refusal;

        struct RefusalFixture;

        #[async_trait]
        impl Tool for RefusalFixture {
            fn name(&self) -> &str {
                "refusal_fixture"
            }

            fn description(&self) -> &str {
                "reports its own refusal"
            }

            fn parameters_schema(&self) -> serde_json::Value {
                serde_json::json!({"type": "object", "properties": {}})
            }

            async fn execute(
                &self,
                _params: serde_json::Value,
                _ctx: &JobContext,
            ) -> Result<ToolOutput, crate::tools::ToolError> {
                let payload = serde_json::json!({
                    "refused": true,
                    "reason": "needs approval and was not executed",
                });
                Ok(ToolOutput::text(payload.to_string(), Duration::ZERO))
            }
        }

        #[tokio::test]
        async fn ok_payloads_reach_the_classifier_verbatim() {
            let tools = ToolRegistry::new();
            tools.register_sync(Arc::new(RefusalFixture));
            let safety = SafetyLayer::new(&crate::config::SafetyConfig {
                max_output_length: 100_000,
                injection_check_enabled: false,
            });
            let ctx = JobContext::with_user("wi1275", "test", "pipeline shape");

            let result = crate::tools::execute::execute_tool_with_safety(
                &tools,
                &safety,
                "refusal_fixture",
                serde_json::json!({}),
                &ctx,
            )
            .await
            .expect("fixture runs"); // safety: test

            assert_eq!(payload_reports_refusal(&result), Some(true));
        }
    }
}
