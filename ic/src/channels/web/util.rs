//! Shared utility functions for the web gateway.

use crate::agent::session::append_preamble;
use crate::channels::StatusUpdate;
use crate::channels::web::types::{ReasoningSummary, ToolCallInfo, ToolDecisionDto, TurnInfo};
use crate::history::roles::{
    ASSISTANT_ROLE, INTERRUPTED_ROLE, TOOL_CALLS_ROLE, TURN_RECOVERY_ROLE, UNASSOCIATED_TOOL_ROLE,
    USER_ROLE, is_notice_role,
};

pub fn reasoning_summary(tool_calls: &[ToolCallInfo]) -> Option<ReasoningSummary> {
    let names: Vec<String> = tool_calls.iter().map(|call| call.name.clone()).collect();
    let StatusUpdate::ReasoningUpdate {
        narrative,
        decisions,
    } = StatusUpdate::reasoning_for_tools(&names)?
    else {
        return None;
    };
    Some(ReasoningSummary {
        narrative,
        decisions: decisions
            .into_iter()
            .map(|decision| ToolDecisionDto {
                tool_name: decision.tool_name,
                rationale: decision.rationale,
            })
            .collect(),
    })
}

/// Truncate a string to at most `max_bytes` bytes at a char boundary, appending "...".
///
/// If the input is wrapped in `<tool_output …>…</tool_output>` and truncation
/// removes the closing tag, the tag is re-appended so downstream XML parsers
/// never see an unclosed element.
pub fn truncate_preview(s: &str, max_bytes: usize) -> String {
    if s.len() <= max_bytes {
        return s.to_string();
    }
    // Walk backwards from max_bytes to find a valid char boundary
    let mut end = max_bytes;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    let mut result = format!("{}...", &s[..end]);

    // Re-close <tool_output> if truncation cut through the closing tag.
    if s.starts_with("<tool_output") && !result.ends_with("</tool_output>") {
        result.push_str("\n</tool_output>");
    }

    result
}

/// Truncate a string to at most `max_bytes` bytes, keeping both the head and
/// the tail and eliding the middle.
///
/// List-tool envelopes serialize pagination/completion metadata
/// (`next_cursor`, `truncated`, `complete`, `resume_page`) at the very end, so
/// a head-only cut (see `truncate_preview`) amputates the cursor and a later
/// "next page" request then has to improvise one (WI#349, WI#351). The marker
/// always separates the halves. Byte-budgeted and char-boundary safe; the
/// result never exceeds `max_bytes`. Input already within budget passes
/// through unchanged.
///
/// Unlike `truncate_preview` this never needs to re-close `<tool_output>`:
/// the preserved tail retains the closing tag whenever the input carried one.
pub fn truncate_preview_middle(s: &str, max_bytes: usize) -> String {
    if s.len() <= max_bytes {
        return s.to_string();
    }
    let marker = format!("\n... [output truncated to {max_bytes} bytes, middle elided] ...\n");
    let Some(keep) = max_bytes
        .checked_sub(marker.len())
        .filter(|keep| *keep >= 2)
    else {
        // The marker is pure ASCII, so char-count == byte-count here.
        return marker.chars().take(max_bytes).collect();
    };
    let head_bytes = keep / 2;
    let tail_bytes = keep - head_bytes;
    let head_end = s.floor_char_boundary(head_bytes);
    let tail_start = s.ceil_char_boundary(s.len() - tail_bytes);
    let mut result = String::with_capacity(max_bytes);
    result.push_str(&s[..head_end]);
    result.push_str(&marker);
    result.push_str(&s[tail_start..]);
    result
}

#[derive(serde::Deserialize)]
struct HistoryRecovery {
    user_message_id: uuid::Uuid,
    state: String,
    completed_at: Option<String>,
    recovery: crate::channels::web::types::TurnRecoveryInfo,
}

/// The first batch introduces the turn. With no named calls, all recoverable
/// prose is the introduction; otherwise leftover prose follows the last call.
fn turn_preambles(
    calls: &mut [ToolCallInfo],
    trailing: Option<String>,
) -> (Option<String>, Option<String>) {
    match calls.first_mut() {
        Some(first) => (first.preamble.take(), trailing),
        None => (trailing, None),
    }
}

/// Both history routes must present restored turns the same way as durable rows.
impl From<&crate::agent::session::Turn> for TurnInfo {
    fn from(turn: &crate::agent::session::Turn) -> Self {
        let mut tool_calls: Vec<_> = turn
            .tool_calls
            .iter()
            .map(|tc| ToolCallInfo {
                name: tc.name.clone(),
                preamble: tc.preamble.clone().filter(|text| !text.is_empty()),
                result_missing: tc.result_missing,
                has_result: tc.result.is_some(),
                has_error: tc.error.is_some(),
                result_preview: tc.result.as_ref().map(|result| match result {
                    serde_json::Value::String(s) => truncate_preview(s, 500),
                    other => truncate_preview(&other.to_string(), 500),
                }),
                error: tc.error.clone(),
            })
            .collect();
        let (preamble, after_tools) =
            turn_preambles(&mut tool_calls, turn.trailing_preamble.clone());
        Self {
            turn_number: turn.turn_number,
            user_input: turn.user_input.clone(),
            response: turn.response.clone(),
            preamble,
            after_tools,
            notice_id: None,
            state: format!("{:?}", turn.state),
            started_at: turn.started_at.to_rfc3339(),
            completed_at: turn.completed_at.map(|dt| dt.to_rfc3339()),
            reasoning: reasoning_summary(&tool_calls),
            tool_calls,
            recovery: None,
        }
    }
}

/// Pair user/tool/assistant rows and overlay recovery markers by user-message id.
///
/// A mission notice (WI#1210) is an independent event: it never completes the
/// pending question it happens to sit next to, never adopts that turn's tool
/// transcript, and is always surfaced as its own entry. Ownership comes from
/// the durable role, never from the message wording.
pub fn build_turns_from_db_messages(
    messages: &[crate::history::ConversationMessage],
) -> Vec<TurnInfo> {
    let recoveries = recovery_markers_by_user_message(messages);
    let mut turns = Vec::new();
    let mut turn_number = 0;
    let mut iter = messages
        .iter()
        // Unassociated Hermes results remain inert `tool` rows for repair.
        // They must not split a question from its transcript or final answer.
        .filter(|msg| {
            !matches!(
                msg.role.as_str(),
                TURN_RECOVERY_ROLE | UNASSOCIATED_TOOL_ROLE
            )
        })
        .peekable();

    while let Some(msg) = iter.next() {
        if msg.role == USER_ROLE {
            let mut turn = new_pending_turn(turn_number, msg);
            let mut notices = Vec::new();
            fill_turn_from_rows(&mut turn, &mut iter, &mut notices);
            if turn.response.is_none() && turn.state == "Completed" {
                turn.state = "Failed".to_string();
            }
            apply_recovery_marker(&mut turn, recoveries.get(&msg.id));
            turn.reasoning = reasoning_summary(&turn.tool_calls);
            turns.push(turn);
            turn_number += 1;
            // Notices this turn stepped over stay visible, in their own
            // entries, and never become its response.
            for notice in notices {
                turns.push(standalone_turn(turn_number, notice));
                turn_number += 1;
            }
        } else if msg.role == ASSISTANT_ROLE || is_notice_role(&msg.role) {
            turns.push(standalone_turn(turn_number, msg));
            turn_number += 1;
        } else if msg.role == TOOL_CALLS_ROLE
            && let Some(turn) = standalone_tool_turn(turn_number, msg)
        {
            // A tool transcript the turn above did not consume — it follows an
            // answer, or opens a fragment with no question of its own. It keeps
            // its calls instead of vanishing or leaking raw call JSON.
            turns.push(turn);
            turn_number += 1;
        }
    }
    turns
}

/// Recovery markers keyed by the user message they describe.
fn recovery_markers_by_user_message(
    messages: &[crate::history::ConversationMessage],
) -> std::collections::HashMap<uuid::Uuid, HistoryRecovery> {
    messages
        .iter()
        .filter(|msg| msg.role == TURN_RECOVERY_ROLE)
        .filter_map(|msg| serde_json::from_str::<HistoryRecovery>(&msg.content).ok())
        .filter(|status| {
            matches!(
                status.state.as_str(),
                "Retrying" | "Processing" | "Completed" | "Failed" | "Interrupted"
            )
        })
        .map(|status| (status.user_message_id, status))
        .collect()
}

fn new_pending_turn(turn_number: usize, msg: &crate::history::ConversationMessage) -> TurnInfo {
    TurnInfo {
        turn_number,
        user_input: msg.content.clone(),
        response: None,
        preamble: None,
        after_tools: None,
        notice_id: None,
        state: "Completed".to_string(),
        started_at: msg.created_at.to_rfc3339(),
        completed_at: None,
        tool_calls: Vec::new(),
        reasoning: None,
        recovery: None,
    }
}

/// A tool transcript that belongs to no user message (WI#1263).
///
/// Routine and imported fragments can start mid-turn, or follow an answer that
/// already closed the question. The row is not a conversation role, so it must
/// never become an assistant answer; when it carries calls or prose it is
/// surfaced as an entry of its own, and when it carries neither it is dropped
/// so an unreadable row never shows up as an empty entry.
fn standalone_tool_turn(
    turn_number: usize,
    msg: &crate::history::ConversationMessage,
) -> Option<TurnInfo> {
    let row = history_tool_calls(msg);
    if row.calls.is_empty() && row.assistant_text.is_none() {
        return None;
    }
    let tool_calls = row.calls;
    Some(TurnInfo {
        turn_number,
        user_input: String::new(),
        response: None,
        preamble: row.assistant_text,
        after_tools: None,
        notice_id: None,
        state: "Completed".to_string(),
        started_at: msg.created_at.to_rfc3339(),
        completed_at: Some(msg.created_at.to_rfc3339()),
        reasoning: reasoning_summary(&tool_calls),
        tool_calls,
        recovery: None,
    })
}

/// An assistant row or mission notice that belongs to no user message.
fn standalone_turn(turn_number: usize, msg: &crate::history::ConversationMessage) -> TurnInfo {
    TurnInfo {
        turn_number,
        user_input: String::new(),
        response: Some(msg.content.clone()),
        preamble: None,
        after_tools: None,
        notice_id: is_notice_role(&msg.role).then_some(msg.id),
        state: "Completed".to_string(),
        started_at: msg.created_at.to_rfc3339(),
        completed_at: Some(msg.created_at.to_rfc3339()),
        tool_calls: Vec::new(),
        reasoning: None,
        recovery: None,
    }
}

/// Peek the next row a turn may own, stepping over notices.
///
/// Stepped-over notices are handed back so the caller can still surface them;
/// a notice is never consumed as a turn's own row (WI#1210).
fn peek_owned_row<'a, I>(
    iter: &mut std::iter::Peekable<I>,
    notices: &mut Vec<&'a crate::history::ConversationMessage>,
) -> Option<&'a crate::history::ConversationMessage>
where
    I: Iterator<Item = &'a crate::history::ConversationMessage>,
{
    loop {
        let is_notice = match iter.peek() {
            Some(next) => is_notice_role(&next.role),
            None => return None,
        };
        if !is_notice {
            return iter.peek().copied();
        }
        if let Some(notice) = iter.next() {
            notices.push(notice);
        }
    }
}

/// Consume the next owned row when it carries `role`.
fn take_owned_row<'a, I>(
    iter: &mut std::iter::Peekable<I>,
    notices: &mut Vec<&'a crate::history::ConversationMessage>,
    role: &str,
) -> Option<&'a crate::history::ConversationMessage>
where
    I: Iterator<Item = &'a crate::history::ConversationMessage>,
{
    let next = peek_owned_row(iter, notices)?;
    (next.role == role).then(|| iter.next()).flatten()
}

fn set_response(turn: &mut TurnInfo, assistant_msg: &crate::history::ConversationMessage) {
    turn.response = Some(assistant_msg.content.clone());
    turn.completed_at = Some(assistant_msg.created_at.to_rfc3339());
}

/// Attach the turn's own rows: tool transcript, answer, interruption marker.
///
/// Adjacency rules are unchanged for ordinary and legacy rows; a notice row is
/// the only thing a turn may see past. Successive `tool_calls` rows are all
/// taken — one assistant turn may call tools more than once before answering,
/// and an imported transcript (WI#1263) carries one row per call sequence.
fn fill_turn_from_rows<'a, I>(
    turn: &mut TurnInfo,
    iter: &mut std::iter::Peekable<I>,
    notices: &mut Vec<&'a crate::history::ConversationMessage>,
) where
    I: Iterator<Item = &'a crate::history::ConversationMessage>,
{
    let mut pending = None;
    while let Some(tc_msg) = take_owned_row(iter, notices, TOOL_CALLS_ROLE) {
        let mut row = history_tool_calls(tc_msg);
        if let Some(text) = row.assistant_text {
            append_preamble(&mut pending, text);
        }
        if let Some(first) = row.calls.first_mut() {
            first.preamble = pending.take();
        }
        turn.tool_calls.extend(row.calls);
    }
    (turn.preamble, turn.after_tools) = turn_preambles(&mut turn.tool_calls, pending);
    if let Some(assistant_msg) = take_owned_row(iter, notices, ASSISTANT_ROLE) {
        set_response(turn, assistant_msg);
    }
    if turn.response.is_some() {
        return;
    }
    if let Some(marker) = take_owned_row(iter, notices, INTERRUPTED_ROLE) {
        turn.state = "Interrupted".to_string();
        turn.completed_at = Some(marker.created_at.to_rfc3339());
        // A late assistant row stays on the interrupted turn.
        if let Some(assistant_msg) = take_owned_row(iter, notices, ASSISTANT_ROLE) {
            set_response(turn, assistant_msg);
        }
    }
}

fn apply_recovery_marker(turn: &mut TurnInfo, status: Option<&HistoryRecovery>) {
    let Some(status) = status else {
        return;
    };
    if turn.state != "Interrupted" {
        turn.state = status.state.clone();
        // An adjacent assistant row may be a notice or another turn's
        // response. Only the owning marker can end recovery (WI#1208).
        turn.completed_at = match status.state.as_str() {
            "Retrying" | "Processing" => None,
            _ => status
                .completed_at
                .clone()
                .or_else(|| turn.completed_at.take()),
        };
    }
    turn.recovery = Some(status.recovery.clone());
}

/// One `tool_calls` row: its call summaries plus any assistant prose.
///
/// The durable row is normally a bare JSON array. An imported transcript
/// (WI#1263) may instead carry `{"calls": [...], "assistant_text": "..."}` so
/// prose written alongside the calls survives without becoming a second answer.
struct HistoryToolCalls {
    calls: Vec<ToolCallInfo>,
    assistant_text: Option<String>,
}

fn history_tool_calls(msg: &crate::history::ConversationMessage) -> HistoryToolCalls {
    let parsed = serde_json::from_str::<serde_json::Value>(&msg.content);
    let (calls, assistant_text) = match parsed {
        Ok(serde_json::Value::Array(calls)) => (calls, None),
        Ok(serde_json::Value::Object(mut envelope)) => {
            let text = envelope
                .remove("assistant_text")
                .and_then(|value| value.as_str().map(String::from));
            match envelope.remove("calls") {
                Some(serde_json::Value::Array(calls)) => (calls, text),
                _ => {
                    tracing::warn!(
                        message_id = %msg.id,
                        "tool_calls envelope in DB has no calls array, skipping"
                    );
                    return HistoryToolCalls {
                        calls: Vec::new(),
                        assistant_text: text,
                    };
                }
            }
        }
        Ok(_) => {
            tracing::warn!(
                message_id = %msg.id,
                "tool_calls row in DB is neither an array nor an envelope, skipping"
            );
            return HistoryToolCalls {
                calls: Vec::new(),
                assistant_text: None,
            };
        }
        Err(error) => {
            tracing::warn!(message_id = %msg.id, "Malformed tool_calls JSON in DB, skipping: {error}");
            return HistoryToolCalls {
                calls: Vec::new(),
                assistant_text: None,
            };
        }
    };

    HistoryToolCalls {
        calls: calls.iter().map(tool_call_info).collect(),
        assistant_text,
    }
}

fn tool_call_info(call: &serde_json::Value) -> ToolCallInfo {
    ToolCallInfo {
        name: call["name"].as_str().unwrap_or("unknown").to_string(),
        preamble: None,
        result_missing: call["result_missing"] == true,
        has_result: call.get("result_preview").is_some(),
        has_error: call.get("error").is_some(),
        result_preview: call["result_preview"].as_str().map(String::from),
        error: call["error"].as_str().map(String::from),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use uuid::Uuid;

    // ---- truncate_preview tests ----

    #[test]
    fn test_truncate_preview_short_string() {
        assert_eq!(truncate_preview("hello", 10), "hello");
    }

    #[test]
    fn test_truncate_preview_exact_boundary() {
        assert_eq!(truncate_preview("hello", 5), "hello");
    }

    #[test]
    fn test_truncate_preview_truncates_ascii() {
        assert_eq!(truncate_preview("hello world", 5), "hello...");
    }

    #[test]
    fn test_truncate_preview_empty_string() {
        assert_eq!(truncate_preview("", 10), "");
    }

    #[test]
    fn test_truncate_preview_multibyte_char_boundary() {
        // '€' is 3 bytes (E2 82 AC). "a€b" = [61, E2, 82, AC, 62] = 5 bytes
        // Truncating at max_bytes=3 should not split the euro sign.
        let s = "a€b";
        let result = truncate_preview(s, 3);
        // max_bytes=3 lands mid-€, so it walks back to byte 1 ("a")
        assert_eq!(result, "a...");
    }

    #[test]
    fn test_truncate_preview_emoji() {
        // '🦀' is 4 bytes. "hi🦀" = 6 bytes
        let s = "hi🦀";
        let result = truncate_preview(s, 4);
        // max_bytes=4 lands mid-🦀, walks back to byte 2 ("hi")
        assert_eq!(result, "hi...");
    }

    #[test]
    fn test_truncate_preview_cjk() {
        // CJK characters are 3 bytes each. "你好世界" = 12 bytes
        let s = "你好世界";
        let result = truncate_preview(s, 7);
        // max_bytes=7 lands mid-character (byte 7 is inside 世), walks back to 6 ("你好")
        assert_eq!(result, "你好...");
    }

    #[test]
    fn test_truncate_preview_zero_max_bytes() {
        assert_eq!(truncate_preview("hello", 0), "...");
    }

    #[test]
    fn test_truncate_preview_closes_tool_output_tag() {
        let s = "<tool_output name=\"search\">\nSome very long content here\n</tool_output>";
        // Truncate so it cuts before the closing tag
        let result = truncate_preview(s, 60);
        assert!(result.ends_with("</tool_output>"));
        assert!(result.contains("..."));
    }

    #[test]
    fn test_truncate_preview_no_extra_close_when_intact() {
        let s = "<tool_output name=\"echo\">\nshort\n</tool_output>";
        // The string is short enough not to be truncated
        let result = truncate_preview(s, 500);
        assert_eq!(result, s);
        // Should not have a duplicate closing tag
        assert_eq!(result.matches("</tool_output>").count(), 1);
    }

    #[test]
    fn test_truncate_preview_non_xml_unaffected() {
        let s = "Just a plain long string that gets truncated";
        let result = truncate_preview(s, 10);
        assert_eq!(result, "Just a pla...");
        assert!(!result.contains("</tool_output>"));
    }

    // ---- truncate_preview_middle tests ----

    #[test]
    fn test_truncate_preview_middle_within_budget_passes_through() {
        assert_eq!(truncate_preview_middle("short", 100), "short");
        assert_eq!(truncate_preview_middle("", 0), "");
    }

    #[test]
    fn test_truncate_preview_middle_preserves_pagination_tail() {
        let tail = r#""truncated": true, "complete": false, "next_cursor": "cursor-abc123"}"#;
        let s = format!("{{\"items\": [{}] , {}", "\"x\", ".repeat(500), tail);
        let out = truncate_preview_middle(&s, 1000);
        assert!(out.len() <= 1000);
        assert!(out.contains("middle elided"));
        assert!(out.contains("cursor-abc123"));
        assert!(out.contains("\"truncated\": true"));
        assert!(out.starts_with("{\"items\": ["));
    }

    #[test]
    fn test_truncate_preview_middle_char_boundary_safe() {
        // 'é' is 2 bytes; a mid-char head cut must floor, a mid-char tail cut
        // must ceil, and the result stays within budget.
        let s = "é".repeat(9000);
        let out = truncate_preview_middle(&s, 8191);
        assert!(out.len() <= 8191);
        assert!(out.contains("middle elided"));
        assert!(out.ends_with('é'));
    }

    #[test]
    fn test_truncate_preview_middle_tiny_budget_falls_back_to_marker() {
        let out = truncate_preview_middle(&"z".repeat(500), 10);
        assert!(out.len() <= 10);
    }

    #[test]
    fn test_truncate_preview_middle_keeps_tool_output_closing_tag() {
        let s = format!(
            "<tool_output name=\"list\">\n{}\n</tool_output>",
            "row\n".repeat(500)
        );
        let out = truncate_preview_middle(&s, 1000);
        assert!(out.len() <= 1000);
        assert!(out.ends_with("</tool_output>"));
    }

    // ---- build_turns_from_db_messages tests ----

    fn make_msg(role: &str, content: &str, offset_ms: i64) -> crate::history::ConversationMessage {
        crate::history::ConversationMessage {
            id: Uuid::new_v4(),
            role: role.to_string(),
            content: content.to_string(),
            created_at: chrono::Utc::now() + chrono::TimeDelta::milliseconds(offset_ms),
        }
    }

    const NOTICE: &str = crate::history::roles::MISSION_NOTICE_ROLE;
    const NOTICE_TEXT: &str = "**[daily-review]** mission complete";

    /// WI#1210: a mission notice landing between a pending question and its
    /// real answer must not complete that question, and the answer's tool
    /// transcript must stay with the question.
    #[test]
    fn a_notice_never_completes_a_pending_question() {
        let tc_json = serde_json::json!([{"name": "list_jobs", "result_preview": "3 jobs"}]);
        let messages = vec![
            make_msg(USER_ROLE, "What is the queue length?", 0),
            make_msg(NOTICE, NOTICE_TEXT, 1),
            make_msg(TOOL_CALLS_ROLE, &tc_json.to_string(), 2),
            make_msg(ASSISTANT_ROLE, "There are three.", 3),
        ];

        let turns = build_turns_from_db_messages(&messages);

        assert_eq!(turns.len(), 2, "notice must be its own entry");
        assert_eq!(turns[0].user_input, "What is the queue length?");
        assert_eq!(turns[0].response.as_deref(), Some("There are three."));
        assert_eq!(turns[0].tool_calls.len(), 1, "question keeps its tools");
        assert_eq!(turns[0].tool_calls[0].name, "list_jobs");
        assert_eq!(turns[0].state, "Completed");
        // The notice is visible exactly once, as an independent event.
        assert_eq!(turns[1].user_input, "");
        assert_eq!(turns[1].response.as_deref(), Some(NOTICE_TEXT));
        assert_eq!(turns[1].notice_id, Some(messages[1].id));
        assert_eq!(turns[0].notice_id, None);
        assert!(turns[1].tool_calls.is_empty());
        assert_eq!(
            turns
                .iter()
                .filter(|turn| turn.response.as_deref() == Some(NOTICE_TEXT))
                .count(),
            1
        );
    }

    /// The pending case: reloading before the real answer lands. The question
    /// must stay unanswered and the notice must stay visible.
    #[test]
    fn a_notice_does_not_answer_a_question_that_is_still_pending() {
        let messages = vec![
            make_msg(USER_ROLE, "What is the queue length?", 0),
            make_msg(NOTICE, NOTICE_TEXT, 1),
        ];

        let turns = build_turns_from_db_messages(&messages);

        assert_eq!(turns.len(), 2);
        assert!(turns[0].response.is_none(), "notice answered a question");
        assert!(turns[0].tool_calls.is_empty());
        assert_eq!(turns[1].response.as_deref(), Some(NOTICE_TEXT));
    }

    /// A live recovery marker keeps the pending turn's own status even when a
    /// notice and the real answer both follow it.
    #[test]
    fn a_notice_between_a_live_marker_and_the_answer_keeps_the_turn_status() {
        let user = make_msg(USER_ROLE, "delegate once", 0);
        let messages = vec![
            user.clone(),
            make_msg("turn_recovery", &live_marker(user.id, "Retrying"), 1),
            make_msg(NOTICE, NOTICE_TEXT, 2),
            make_msg(ASSISTANT_ROLE, "real answer", 3),
        ];

        let turns = build_turns_from_db_messages(&messages);

        assert_eq!(turns.len(), 2);
        assert_eq!(turns[0].state, "Retrying");
        assert!(turns[0].completed_at.is_none());
        assert_eq!(turns[0].response.as_deref(), Some("real answer"));
        assert_eq!(
            turns[0]
                .recovery
                .as_ref()
                .map(|r| r.recovery_state.as_str()),
            Some("retrying")
        );
        assert_eq!(turns[1].response.as_deref(), Some(NOTICE_TEXT));
    }

    /// No tool row at all: the answer still belongs to the question.
    #[test]
    fn a_notice_without_a_tool_row_still_leaves_the_answer_with_the_question() {
        let messages = vec![
            make_msg(USER_ROLE, "question", 0),
            make_msg(NOTICE, NOTICE_TEXT, 1),
            make_msg(ASSISTANT_ROLE, "answer", 2),
        ];

        let turns = build_turns_from_db_messages(&messages);

        assert_eq!(turns.len(), 2);
        assert_eq!(turns[0].response.as_deref(), Some("answer"));
        assert_eq!(turns[1].response.as_deref(), Some(NOTICE_TEXT));
    }

    /// An interrupted turn keeps its marker and its own late response when a
    /// notice intervenes.
    #[test]
    fn a_notice_does_not_break_an_interrupted_turn() {
        let messages = vec![
            make_msg(USER_ROLE, "question", 0),
            make_msg(NOTICE, NOTICE_TEXT, 1),
            make_msg(INTERRUPTED_ROLE, "", 2),
            make_msg(ASSISTANT_ROLE, "partial", 3),
        ];

        let turns = build_turns_from_db_messages(&messages);

        assert_eq!(turns.len(), 2);
        assert_eq!(turns[0].state, "Interrupted");
        assert_eq!(turns[0].response.as_deref(), Some("partial"));
        assert_eq!(turns[1].response.as_deref(), Some(NOTICE_TEXT));
    }

    /// A notice after a completed turn is a plain independent event, and a run
    /// of notices on a page with no user row stays visible.
    #[test]
    fn notices_are_independent_events_in_every_position() {
        let messages = vec![
            make_msg(NOTICE, "first notice", 0),
            make_msg(USER_ROLE, "question", 1),
            make_msg(ASSISTANT_ROLE, "answer", 2),
            make_msg(NOTICE, "second notice", 3),
            make_msg(NOTICE, "third notice", 4),
        ];

        let turns = build_turns_from_db_messages(&messages);

        assert_eq!(turns.len(), 4, "one turn per event, notices standalone");
        assert_eq!(turns[0].user_input, "");
        assert_eq!(turns[0].response.as_deref(), Some("first notice"));
        assert_eq!(turns[1].user_input, "question");
        assert_eq!(turns[1].response.as_deref(), Some("answer"));
        assert_eq!(turns[2].user_input, "");
        assert_eq!(turns[2].response.as_deref(), Some("second notice"));
        assert_eq!(turns[3].user_input, "");
        assert_eq!(turns[3].response.as_deref(), Some("third notice"));
    }

    #[test]
    fn census_bookkeeping_roles_never_become_turns() {
        // WI#518: a bookkeeping row may sit anywhere in the history, but it
        // must never open a turn, become a response, or leak its payload.
        for role in crate::history::roles::BOOKKEEPING_ROLES {
            let payload = format!("{role} payload");
            let messages = vec![
                make_msg(role, &payload, 0),
                make_msg(USER_ROLE, "question", 1),
                make_msg(ASSISTANT_ROLE, "answer", 2),
                make_msg(role, &payload, 3),
            ];

            let turns = build_turns_from_db_messages(&messages);

            assert_eq!(turns.len(), 1, "role {role} created a turn");
            assert_eq!(turns[0].user_input, "question", "role {role}");
            assert_eq!(
                turns[0].response.as_deref(),
                Some("answer"),
                "role {role} replaced the response"
            );
            assert!(
                !format!("{turns:?}").contains(&payload),
                "role {role} leaked its payload into the rendered turn"
            );
        }
    }

    #[test]
    fn test_build_turns_complete() {
        let messages = vec![
            make_msg("user", "Hello", 0),
            make_msg("assistant", "Hi!", 1000),
            make_msg("user", "How?", 2000),
            make_msg("assistant", "Good", 3000),
        ];
        let turns = build_turns_from_db_messages(&messages);
        assert_eq!(turns.len(), 2);
        assert_eq!(turns[0].user_input, "Hello");
        assert_eq!(turns[0].response.as_deref(), Some("Hi!"));
        assert_eq!(turns[0].state, "Completed");
        assert_eq!(turns[1].user_input, "How?");
        assert_eq!(turns[1].response.as_deref(), Some("Good"));
    }

    #[test]
    fn test_build_turns_incomplete() {
        let messages = vec![make_msg("user", "Hello", 0)];
        let turns = build_turns_from_db_messages(&messages);
        assert_eq!(turns.len(), 1);
        assert!(turns[0].response.is_none());
        assert_eq!(turns[0].state, "Failed");
    }

    #[test]
    fn test_build_turns_with_tool_calls() {
        let tc_json = serde_json::json!([
            {"name": "shell", "result_preview": "output"},
            {"name": "http", "error": "timeout"}
        ]);
        let messages = vec![
            make_msg("user", "Run it", 0),
            make_msg("tool_calls", &tc_json.to_string(), 500),
            make_msg("assistant", "Done", 1000),
        ];
        let turns = build_turns_from_db_messages(&messages);
        assert_eq!(turns.len(), 1);
        assert_eq!(turns[0].tool_calls.len(), 2);
        assert_eq!(turns[0].tool_calls[0].name, "shell");
        assert!(turns[0].tool_calls[0].has_result);
        assert_eq!(turns[0].tool_calls[1].name, "http");
        assert!(turns[0].tool_calls[1].has_error);
        assert_eq!(turns[0].response.as_deref(), Some("Done"));
        let reasoning = turns[0].reasoning.as_ref().expect("reasoning summary");
        assert_eq!(reasoning.decisions.len(), 2);
        assert_eq!(reasoning.decisions[0].tool_name, "shell");
        assert!(reasoning.decisions[0].rationale.contains("environment"));
    }

    #[test]
    fn test_build_turns_malformed_tool_calls() {
        let messages = vec![
            make_msg("user", "Hello", 0),
            make_msg("tool_calls", "not json", 500),
            make_msg("assistant", "Done", 1000),
        ];
        let turns = build_turns_from_db_messages(&messages);
        assert_eq!(turns.len(), 1);
        assert!(turns[0].tool_calls.is_empty());
        assert_eq!(turns[0].response.as_deref(), Some("Done"));
    }

    #[test]
    fn test_build_turns_standalone_assistant_messages() {
        // Routine conversations only have assistant messages (no user messages).
        let messages = vec![
            make_msg("assistant", "Routine executed: all checks passed", 0),
            make_msg("assistant", "Routine executed: found 2 issues", 5000),
        ];
        let turns = build_turns_from_db_messages(&messages);
        assert_eq!(turns.len(), 2);
        // Standalone assistant messages should have empty user_input
        assert_eq!(turns[0].user_input, "");
        assert_eq!(
            turns[0].response.as_deref(),
            Some("Routine executed: all checks passed")
        );
        assert_eq!(turns[0].state, "Completed");
        assert_eq!(turns[1].user_input, "");
        assert_eq!(
            turns[1].response.as_deref(),
            Some("Routine executed: found 2 issues")
        );
    }

    /// WI#1263: an imported turn keeps its final answer, its call sequence and
    /// its result association, and never shows raw call JSON as an answer.
    #[test]
    fn imported_tool_call_rows_render_as_calls_not_answers() {
        let calls = serde_json::json!([
            {"name": "memory", "call_id": "abc123456", "result_preview": "stored", "result": "stored"}
        ]);
        let messages = vec![
            make_msg(USER_ROLE, "remember this", 0),
            make_msg(TOOL_CALLS_ROLE, &calls.to_string(), 1),
            make_msg(ASSISTANT_ROLE, "Done.", 2),
        ];

        let turns = build_turns_from_db_messages(&messages);

        assert_eq!(turns.len(), 1, "one question must stay one entry");
        assert_eq!(turns[0].user_input, "remember this");
        assert_eq!(turns[0].response.as_deref(), Some("Done."));
        assert_eq!(turns[0].tool_calls.len(), 1);
        assert_eq!(turns[0].tool_calls[0].name, "memory");
        assert!(turns[0].tool_calls[0].has_result);
        assert_eq!(
            turns[0].tool_calls[0].result_preview.as_deref(),
            Some("stored")
        );
    }

    /// WI#1263: prose written alongside the calls survives without becoming a
    /// second assistant reply.
    #[test]
    fn imported_envelope_keeps_prose_out_of_the_response() {
        let envelope = serde_json::json!({
            "calls": [{"name": "search", "call_id": "abc123456", "result_preview": "found"}],
            "assistant_text": "I will check.",
        });
        let messages = vec![
            make_msg(USER_ROLE, "what is up?", 0),
            make_msg(TOOL_CALLS_ROLE, &envelope.to_string(), 1),
            make_msg(ASSISTANT_ROLE, "All good.", 2),
        ];

        let turns = build_turns_from_db_messages(&messages);

        assert_eq!(turns.len(), 1);
        assert_eq!(turns[0].response.as_deref(), Some("All good."));
        assert_eq!(turns[0].preamble.as_deref(), Some("I will check."));
        assert_eq!(turns[0].tool_calls.len(), 1);
        assert!(
            !format!("{turns:?}").contains("\"calls\""),
            "raw call JSON must not reach the rendered turn"
        );
    }

    /// WI#1263: two successive call sequences stay one turn with both calls.
    #[test]
    fn successive_tool_call_rows_both_join_the_turn() {
        let first = serde_json::json!([
            {"name": "memory", "call_id": "aaa111111", "result": "r1"},
            {"name": "search", "call_id": "aaa111112", "result": "r2"},
        ]);
        let second = serde_json::json!([{"name": "write", "call_id": "bbb222222", "result": "r3"}]);
        let messages = vec![
            make_msg(USER_ROLE, "do it", 0),
            make_msg(TOOL_CALLS_ROLE, &first.to_string(), 1),
            make_msg(TOOL_CALLS_ROLE, &second.to_string(), 2),
            make_msg(ASSISTANT_ROLE, "Finished.", 3),
        ];

        let turns = build_turns_from_db_messages(&messages);

        assert_eq!(turns.len(), 1);
        let names: Vec<&str> = turns[0]
            .tool_calls
            .iter()
            .map(|call| call.name.as_str())
            .collect();
        assert_eq!(names, ["memory", "search", "write"]);
        assert_eq!(turns[0].response.as_deref(), Some("Finished."));
    }

    /// WI#1263: a transcript row no question owns keeps its calls instead of
    /// disappearing, and an unreadable one never becomes an empty entry.
    #[test]
    fn an_unowned_tool_transcript_keeps_its_calls() {
        let calls = serde_json::json!([{"name": "shell", "call_id": "ccc333333", "result": "ok"}]);
        let messages = vec![
            make_msg(USER_ROLE, "question", 0),
            make_msg(ASSISTANT_ROLE, "answer", 1),
            make_msg(TOOL_CALLS_ROLE, &calls.to_string(), 2),
            make_msg(TOOL_CALLS_ROLE, "not json", 3),
        ];

        let turns = build_turns_from_db_messages(&messages);

        assert_eq!(turns.len(), 2, "malformed row must not add an entry");
        assert_eq!(turns[0].response.as_deref(), Some("answer"));
        assert_eq!(turns[1].user_input, "");
        assert!(turns[1].response.is_none());
        assert_eq!(turns[1].tool_calls.len(), 1);
        assert_eq!(turns[1].tool_calls[0].name, "shell");
    }

    /// WI#1263: an envelope without a calls array is reported, not rendered.
    #[test]
    fn an_envelope_without_calls_is_not_rendered() {
        let envelope = serde_json::json!({"assistant_text": "only prose"});
        let messages = vec![
            make_msg(USER_ROLE, "question", 0),
            make_msg(TOOL_CALLS_ROLE, &envelope.to_string(), 1),
        ];

        let turns = build_turns_from_db_messages(&messages);

        assert_eq!(turns.len(), 1);
        assert!(turns[0].tool_calls.is_empty());
        assert_eq!(turns[0].preamble.as_deref(), Some("only prose"));
    }

    #[test]
    fn recovery_markers_are_bound_to_the_original_user_message() {
        let first = make_msg("user", "delegate once", 0);
        let second = make_msg("user", "later unrelated turn", 1000);
        let marker = serde_json::json!({
            "user_message_id": first.id, "state": "Retrying", "completed_at": null,
            "recovery": {"failure_kind": "repl_argument_corruption", "recovery_state": "retrying",
                "recovery_attempt": 1, "error": "Wait for the job id; do not re-dispatch."},
        });
        let turns = build_turns_from_db_messages(&[
            first,
            second,
            make_msg("turn_recovery", &marker.to_string(), 2000),
            make_msg("assistant", "second turn response", 3000),
        ]);
        assert_eq!(turns.len(), 2);
        let first = serde_json::to_value(&turns[0]).unwrap();
        assert_eq!(first["state"], "Retrying");
        assert_eq!(first["failure_kind"], "repl_argument_corruption");
        assert_eq!(first["recovery_state"], "retrying");
        assert!(first["completed_at"].is_null());
        assert_eq!(turns[1].state, "Completed");
        assert!(turns[1].recovery.is_none());
        assert_eq!(turns[1].response.as_deref(), Some("second turn response"));
    }

    #[test]
    fn latest_recovery_marker_wins_without_breaking_tool_history() {
        let user = make_msg("user", "delegate once", 0);
        let mut messages = vec![user.clone()];
        for (index, state, recovery_state) in [
            (1, "Retrying", "retrying"),
            (2, "Processing", "recovered"),
            (3, "Failed", "failed"),
        ] {
            let marker = serde_json::json!({
                "user_message_id": user.id, "state": state, "completed_at": "terminal timestamp",
                "recovery": {"failure_kind": "repl_argument_corruption", "recovery_state": recovery_state,
                    "recovery_attempt": 1, "error": "Safe classification"},
            });
            messages.push(make_msg("turn_recovery", &marker.to_string(), index));
        }
        messages.push(make_msg("turn_recovery", "malformed marker", 4));
        messages.push(make_msg(
            "tool_calls",
            r#"[{"name":"create_job","result_preview":"job id"}]"#,
            5,
        ));
        messages.push(make_msg("assistant", "terminal error", 6));
        let turns = build_turns_from_db_messages(&messages);
        assert_eq!(turns.len(), 1);
        assert_eq!(turns[0].state, "Failed");
        assert_eq!(turns[0].tool_calls.len(), 1);
        assert_eq!(turns[0].response.as_deref(), Some("terminal error"));
        assert_eq!(turns[0].recovery.as_ref().unwrap().recovery_state, "failed");
    }

    #[test]
    fn test_build_turns_backward_compatible() {
        let messages = vec![
            make_msg("user", "Hello", 0),
            make_msg("assistant", "Hi!", 1000),
        ];
        let turns = build_turns_from_db_messages(&messages);
        assert_eq!(turns.len(), 1);
        assert!(turns[0].tool_calls.is_empty());
        assert!(turns[0].reasoning.is_none());
        assert_eq!(turns[0].state, "Completed");
    }

    fn live_marker(user_message_id: uuid::Uuid, state: &str) -> String {
        let recovery_state = if state == "Processing" {
            "recovered"
        } else {
            "retrying"
        };
        serde_json::json!({
            "user_message_id": user_message_id, "state": state, "completed_at": null,
            "recovery": {"failure_kind": "transient", "recovery_state": recovery_state,
                "recovery_attempt": 1, "error": "Recovery attempt 1 is still running."},
        })
        .to_string()
    }

    #[test]
    fn assistant_rows_cannot_end_recovery_without_a_terminal_marker() {
        for (state, recovery_state) in [("Retrying", "retrying"), ("Processing", "recovered")] {
            for text in ["Mission completed.", "Done.", "Reached maximum iterations."] {
                let user = make_msg("user", "delegate once", 0);
                let turns = build_turns_from_db_messages(&[
                    user.clone(),
                    make_msg("turn_recovery", &live_marker(user.id, state), 1),
                    make_msg("assistant", text, 2),
                ]);
                assert_eq!(turns.len(), 1);
                let turn = serde_json::to_value(&turns[0]).unwrap();
                assert_eq!(turn["state"], state);
                assert!(turn["completed_at"].is_null());
                assert_eq!(turn["recovery_state"], recovery_state);
                assert_eq!(turn["recovery_attempt"], 1);
                assert_eq!(turn["failure_kind"], "transient");
                assert_eq!(turn["error"], "Recovery attempt 1 is still running.");
            }
        }
    }

    #[test]
    fn live_recovery_marker_survives_while_the_turn_has_no_response() {
        // The genuine in-flight case: no response yet, so the claim is true and
        // the fix must not touch it.
        let user = make_msg("user", "delegate once", 0);
        let turns = build_turns_from_db_messages(&[
            user.clone(),
            make_msg("turn_recovery", &live_marker(user.id, "Retrying"), 1),
        ]);
        assert_eq!(turns.len(), 1);
        assert_eq!(turns[0].state, "Retrying");
        assert_eq!(turns[0].response, None);
        assert_eq!(
            turns[0].recovery.as_ref().unwrap().recovery_state,
            "retrying"
        );
    }

    #[test]
    fn terminal_recovery_markers_survive_an_assistant_response() {
        for (state, recovery_state) in [
            ("Completed", "recovered"),
            ("Failed", "failed"),
            ("Interrupted", "interrupted"),
        ] {
            let user = make_msg("user", "delegate once", 0);
            let marker = serde_json::json!({
                "user_message_id": user.id, "state": state, "completed_at": null,
                "recovery": {"failure_kind": "transient", "recovery_state": recovery_state,
                    "recovery_attempt": 2, "error": "terminal"},
            });
            let turns = build_turns_from_db_messages(&[
                user.clone(),
                make_msg("turn_recovery", &marker.to_string(), 1),
                make_msg("assistant", "answer", 2),
            ]);
            assert_eq!(turns.len(), 1);
            assert_eq!(turns[0].state, state);
            assert_eq!(
                turns[0].recovery.as_ref().unwrap().recovery_state,
                recovery_state
            );
            assert_eq!(turns[0].recovery.as_ref().unwrap().recovery_attempt, 2);
        }
    }

    #[test]
    fn recovery_marker_for_an_unknown_user_message_is_ignored() {
        let orphan = make_msg("user", "orphan", 0);
        let turns = build_turns_from_db_messages(&[
            orphan.clone(),
            make_msg(
                "turn_recovery",
                &live_marker(uuid::Uuid::new_v4(), "Retrying"),
                1,
            ),
            make_msg("assistant", "orphan response", 2),
        ]);
        assert_eq!(turns.len(), 1);
        assert_eq!(turns[0].state, "Completed");
        assert!(turns[0].recovery.is_none());
    }

    #[test]
    fn interrupted_turn_keeps_its_state_and_marker() {
        // Interrupted is terminal and already wins over any marker state.
        let user = make_msg("user", "delegate once", 0);
        let turns = build_turns_from_db_messages(&[
            user.clone(),
            make_msg("turn_recovery", &live_marker(user.id, "Retrying"), 1),
            make_msg("interrupted", "", 2),
            make_msg("assistant", "partial", 3),
        ]);
        assert_eq!(turns.len(), 1);
        assert_eq!(turns[0].state, "Interrupted");
        assert_eq!(
            turns[0].recovery.as_ref().unwrap().recovery_state,
            "retrying"
        );
    }
}
