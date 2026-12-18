//! Shared turn boundaries for the two durable history readers (WI#1211).

use std::collections::HashSet;

use uuid::Uuid;

use crate::error::DatabaseError;
use crate::history::roles::{
    ASSISTANT_ROLE, INTERRUPTED_ROLE, TOOL_CALLS_ROLE, TURN_RECOVERY_ROLE, USER_ROLE,
};
use crate::history::{ConversationMessage, MessageCursor};

#[derive(serde::Deserialize)]
struct RecoveryOwner {
    user_message_id: Uuid,
}

/// Walk backwards. Tools, interruptions and the first answer belong to the
/// preceding question; a second answer is standalone. Recovery markers name
/// their owner explicitly and can arrive after a different user message.
#[derive(Default)]
struct TurnBoundary {
    needs_question: bool,
    recovery_owners: HashSet<Uuid>,
}

impl TurnBoundary {
    fn can_stop_before(&self, older: &ConversationMessage) -> bool {
        self.recovery_owners.is_empty() && (!self.needs_question || older.role == ASSISTANT_ROLE)
    }

    fn include(&mut self, row: &ConversationMessage) {
        match row.role.as_str() {
            USER_ROLE => {
                self.needs_question = false;
                self.recovery_owners.remove(&row.id);
            }
            ASSISTANT_ROLE | TOOL_CALLS_ROLE | INTERRUPTED_ROLE => self.needs_question = true,
            TURN_RECOVERY_ROLE => {
                if let Ok(owner) = serde_json::from_str::<RecoveryOwner>(&row.content) {
                    self.recovery_owners.insert(owner.user_message_id);
                }
            }
            // Independent notices neither own a response nor end a turn.
            _ => {}
        }
    }
}

/// Fetch bounded, newest-first batches until the requested row count and a
/// safe turn boundary have both been reached. Only an actual unconsumed row
/// proves `has_more`; exhausting a batch proves nothing about the next one.
pub(crate) async fn message_page<F>(
    mut before: Option<MessageCursor>,
    limit: i64,
    mut fetch: impl FnMut(Option<MessageCursor>, i64) -> F,
) -> Result<(Vec<ConversationMessage>, bool), DatabaseError>
where
    F: Future<Output = Result<Vec<ConversationMessage>, DatabaseError>>,
{
    let limit = limit.max(1) as usize;
    // Include room for a typical turn and a lookahead row on the first read.
    let mut batch_size = limit.saturating_add(8).min(256);
    let mut page = Vec::new();
    let mut boundary = TurnBoundary::default();
    loop {
        let batch = fetch(before, batch_size as i64).await?;
        let exhausted = batch.len() < batch_size;
        for row in batch {
            if page.len() >= limit && boundary.can_stop_before(&row) {
                page.reverse();
                return Ok((page, true));
            }
            boundary.include(&row);
            page.push(row);
        }
        if exhausted {
            page.reverse();
            return Ok((page, false));
        }
        let next = page
            .last()
            .map(|row| MessageCursor::new(row.created_at, row.id));
        if next == before {
            return Err(DatabaseError::Query(
                "History cursor did not advance".into(),
            ));
        }
        before = next;
        if page.len() >= limit {
            batch_size = 32;
        }
    }
}
