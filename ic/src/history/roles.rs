//! Durable conversation-role census (WI#518).
//!
//! `conversation_messages.role` is a free-text column shared by several
//! writers: the classic agent loop, the Engine V2 bridge dual-write, and the
//! turn-recovery train. Each reader used to carry its own copy of "which roles
//! are conversation", so a new bookkeeping role had to be remembered at every
//! site or it leaked into a user-visible surface. This module is the one place
//! that names and classifies those roles.
//!
//! Engine `EventKind::MessageAdded` events carry the separate wire namespace
//! (`MessageRole::wire_name()`), classified by [`classify_engine_role`].
//! Durable rows are always written lowercase, so the two namespaces never
//! collide.

/// Human-authored conversation text.
pub const USER_ROLE: &str = "user";
/// Assistant-authored conversation text.
pub const ASSISTANT_ROLE: &str = "assistant";
/// Tool-call transcript captured as JSON.
pub const TOOL_CALLS_ROLE: &str = "tool_calls";
/// A Hermes result without a safe association. Retained for re-import only;
/// never use the raw output as conversation text or a model tool result.
pub const UNASSOCIATED_TOOL_ROLE: &str = "tool";
/// Marker row written when a turn is stopped by `/interrupt`.
///
/// The classic loop (`agent/thread_ops.rs`) and the Engine V2 bridge
/// (`bridge/router.rs`) append one row with this role after the interrupted
/// turn's user message. Without it, an interrupted turn has its user message
/// persisted but no assistant response, and is rendered as `Failed` —
/// operator-misleading, since no error occurred.
pub const INTERRUPTED_ROLE: &str = "interrupted";
/// Marker row written by the turn-recovery train (WI#478).
pub const TURN_RECOVERY_ROLE: &str = "turn_recovery";
/// Row written when a channel accepts a mission outcome notification (WI#1210).
///
/// The notice is assistant-authored text and is still replayed into model
/// context, but it is *not* the response to any question: a mission can report
/// while a foreground turn is still pending on the same conversation. Its own
/// role keeps that structural fact in the row, so readers never have to guess
/// ownership from the message wording.
pub const MISSION_NOTICE_ROLE: &str = "mission_notice";

/// Roles that carry conversation text and are replayed into LLM context.
pub const CONVERSATION_ROLES: [&str; 2] = [USER_ROLE, ASSISTANT_ROLE];

/// Roles whose rows are reconstructed into tool messages by the v1 hydration
/// path; their content is JSON, never conversation text.
pub const TOOL_CALL_ROLES: [&str; 1] = [TOOL_CALLS_ROLE];

/// Rows used for display state or import reconciliation, never replayed.
pub const MARKER_ROLES: [&str; 3] = [INTERRUPTED_ROLE, TURN_RECOVERY_ROLE, UNASSOCIATED_TOOL_ROLE];

/// Every machine-written row: tool transcripts plus markers.
pub const BOOKKEEPING_ROLES: [&str; 4] = [
    TOOL_CALLS_ROLE,
    INTERRUPTED_ROLE,
    TURN_RECOVERY_ROLE,
    UNASSOCIATED_TOOL_ROLE,
];

/// Assistant-authored rows that are independent events rather than answers.
///
/// A notice belongs to no turn: it never completes a pending question and
/// never adopts that turn's tool transcript (WI#1210).
pub const NOTICE_ROLES: [&str; 1] = [MISSION_NOTICE_ROLE];

/// Every durable role currently written to `conversation_messages`.
///
/// Add new roles here *and* to [`classify_conversation_role`]; the census
/// tests fail until both agree.
pub const ALL_ROLES: [&str; 7] = [
    USER_ROLE,
    ASSISTANT_ROLE,
    TOOL_CALLS_ROLE,
    INTERRUPTED_ROLE,
    TURN_RECOVERY_ROLE,
    MISSION_NOTICE_ROLE,
    UNASSOCIATED_TOOL_ROLE,
];

/// Classification of a durable `conversation_messages.role` value.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConversationRole {
    /// Human-authored text.
    User,
    /// Assistant-authored text.
    Assistant,
    /// Tool-call transcript reconstructed into tool messages.
    ToolCalls,
    /// Bookkeeping marker; never replayed and never used as content.
    Marker,
    /// Assistant-authored independent event (WI#1210). Replayed as assistant
    /// text, but it answers no question and owns no turn's tools.
    Notice,
    /// Not in the census: an older writer's role, or one added without
    /// registering it. Readers treat it exactly like a marker.
    Unknown,
}

/// Classify a durable `conversation_messages.role` value.
///
/// Matching is byte-exact: rows are written by this daemon in lowercase, and a
/// case-folding match would silently start replaying legacy rows that the
/// existing filters skip.
pub fn classify_conversation_role(role: &str) -> ConversationRole {
    match role {
        USER_ROLE => ConversationRole::User,
        ASSISTANT_ROLE => ConversationRole::Assistant,
        TOOL_CALLS_ROLE => ConversationRole::ToolCalls,
        INTERRUPTED_ROLE | TURN_RECOVERY_ROLE | UNASSOCIATED_TOOL_ROLE => ConversationRole::Marker,
        MISSION_NOTICE_ROLE => ConversationRole::Notice,
        _ => ConversationRole::Unknown,
    }
}

/// Whether `role` is an independent assistant-authored event rather than an
/// answer to a user row (WI#1210).
pub fn is_notice_role(role: &str) -> bool {
    NOTICE_ROLES.contains(&role)
}

/// Whether `role` is a machine-written row rather than conversation text.
pub fn is_bookkeeping_role(role: &str) -> bool {
    BOOKKEEPING_ROLES.contains(&role)
}

/// Wire role on an engine `EventKind::MessageAdded`, derived from
/// `MessageRole::wire_name()` so the census cannot drift from the engine's own
/// vocabulary.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EngineRole {
    /// A human turn, or a legacy (pre-WI#227) interpreter step output.
    User,
    /// Assistant text.
    Assistant,
    /// Sealed interpreter step record (WI#227).
    StepRecord,
    /// `System`, `ActionResult`, or a spelling this census does not know.
    Other,
}

const WIRE_USER: &str = lunarwing_engine::MessageRole::User.wire_name();
const WIRE_ASSISTANT: &str = lunarwing_engine::MessageRole::Assistant.wire_name();
const WIRE_STEP_RECORD: &str = lunarwing_engine::MessageRole::SealedStepRecord.wire_name();

/// Classify an engine `EventKind::MessageAdded` wire role.
pub fn classify_engine_role(role: &str) -> EngineRole {
    match role {
        WIRE_USER => EngineRole::User,
        WIRE_ASSISTANT => EngineRole::Assistant,
        WIRE_STEP_RECORD => EngineRole::StepRecord,
        _ => EngineRole::Other,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_census_role_classifies_without_falling_through() {
        for role in ALL_ROLES {
            assert!(
                !matches!(classify_conversation_role(role), ConversationRole::Unknown),
                "role {role:?} is in the census but classify_conversation_role does not know it"
            );
        }
        assert_eq!(
            ALL_ROLES.len(),
            CONVERSATION_ROLES.len() + BOOKKEEPING_ROLES.len() + NOTICE_ROLES.len()
        );
    }

    #[test]
    fn conversation_bookkeeping_and_notice_partition_the_census() {
        for role in ALL_ROLES {
            let conversation = CONVERSATION_ROLES.contains(&role);
            let bookkeeping = BOOKKEEPING_ROLES.contains(&role);
            let notice = NOTICE_ROLES.contains(&role);
            assert!(
                [conversation, bookkeeping, notice]
                    .iter()
                    .filter(|member| **member)
                    .count()
                    == 1,
                "role {role:?} must be exactly one of conversation, bookkeeping or notice"
            );
            assert_eq!(is_bookkeeping_role(role), bookkeeping);
            assert_eq!(is_notice_role(role), notice);
        }
    }

    #[test]
    fn tool_calls_and_markers_partition_bookkeeping_roles() {
        for role in BOOKKEEPING_ROLES {
            let tool_call = TOOL_CALL_ROLES.contains(&role);
            let marker = MARKER_ROLES.contains(&role);
            assert!(
                tool_call ^ marker,
                "bookkeeping role {role:?} must be exactly one of tool transcript or marker"
            );
        }
    }

    #[test]
    fn conversation_roles_classify_to_their_own_variant() {
        assert_eq!(
            classify_conversation_role(USER_ROLE),
            ConversationRole::User
        );
        assert_eq!(
            classify_conversation_role(ASSISTANT_ROLE),
            ConversationRole::Assistant
        );
        assert_eq!(
            classify_conversation_role(TOOL_CALLS_ROLE),
            ConversationRole::ToolCalls
        );
        for role in MARKER_ROLES {
            assert_eq!(classify_conversation_role(role), ConversationRole::Marker);
        }
        for role in NOTICE_ROLES {
            assert_eq!(classify_conversation_role(role), ConversationRole::Notice);
        }
    }

    #[test]
    fn a_notice_is_neither_a_turn_response_nor_bookkeeping() {
        // WI#1210: the notice carries assistant text but answers no question,
        // so it is deliberately outside both the response role and the
        // bookkeeping set.
        for role in NOTICE_ROLES {
            assert!(!CONVERSATION_ROLES.contains(&role));
            assert!(!BOOKKEEPING_ROLES.contains(&role));
            assert!(!is_bookkeeping_role(role));
            assert!(is_notice_role(role));
        }
        assert!(!is_notice_role(ASSISTANT_ROLE));
        assert!(!is_notice_role(USER_ROLE));
    }

    #[test]
    fn unknown_roles_are_not_conversation() {
        for role in [
            "",
            "system",
            "User",
            "assistant ",
            "tool_call",
            "future_role",
        ] {
            assert_eq!(
                classify_conversation_role(role),
                ConversationRole::Unknown,
                "role {role:?} must stay out of the conversation census"
            );
            assert!(!is_bookkeeping_role(role));
            assert!(!is_notice_role(role));
        }
    }

    #[test]
    fn engine_wire_roles_match_the_engine_vocabulary() {
        assert_eq!(classify_engine_role("User"), EngineRole::User);
        assert_eq!(classify_engine_role("Assistant"), EngineRole::Assistant);
        assert_eq!(classify_engine_role("StepRecord"), EngineRole::StepRecord);
        for role in ["System", "ActionResult", "TurnRecovery", "", "user"] {
            assert_eq!(
                classify_engine_role(role),
                EngineRole::Other,
                "wire role {role:?} must not be surfaced as a step record"
            );
        }
    }
}
