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

/// Marker prefixed to a refusal reason by the shared execution pipeline, so
/// the outer `ExecutionFailed` wrapper stays distinguishable from a real
/// tool fault.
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

/// `Some(true)` when the payload reports that the call was refused and so
/// never ran, `Some(false)` when it parses as JSON and says nothing of the
/// sort, and `None` when the payload is not a JSON object at all.
pub(crate) fn payload_reports_refusal(payload: &str) -> Option<bool> {
    let value: serde_json::Value = serde_json::from_str(payload).ok()?;
    let object = value.as_object()?;
    if object.is_empty() {
        return Some(false);
    }
    if REFUSAL_KEYS
        .iter()
        .any(|key| object.get(*key) == Some(&true.into()))
    {
        return Some(true);
    }
    if POLICY_KEYS
        .iter()
        .any(|key| field_is_policy_refusal(object.get(*key)))
    {
        return Some(true);
    }
    Some(
        REASON_KEYS
            .iter()
            .any(|key| field_reports_refusal(object.get(*key))),
    )
}

/// `Some(true)` when the error reason was marked as a pre-execution refusal
/// by [`REFUSAL_REASON_MARKER`], `Some(false)` otherwise.
pub(crate) fn reason_marks_refusal(reason: &str) -> bool {
    reason.trim_start().starts_with(REFUSAL_REASON_MARKER)
}

fn field_is_policy_refusal(field: Option<&serde_json::Value>) -> bool {
    match field {
        Some(serde_json::Value::String(text)) => {
            let lowered = text.to_ascii_lowercase();
            matches!(
                lowered.as_str(),
                "refused" | "denied" | "not_allowed" | "policy_refusal" | "approval_required"
            )
        }
        Some(serde_json::Value::Number(code)) => code.as_i64() == Some(403),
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
