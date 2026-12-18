//! Conversation-related ConversationStore implementation for LibSqlBackend.

use async_trait::async_trait;
use chrono::Utc;
use libsql::params;
use uuid::Uuid;

use super::{LibSqlBackend, fmt_ts, get_i64, get_json, get_opt_text, get_text, get_ts, opt_text};
use crate::db::ConversationStore;
use crate::error::DatabaseError;
use crate::history::{ConversationMessage, ConversationSummary, MessageCursor};

#[async_trait]
impl ConversationStore for LibSqlBackend {
    async fn create_conversation(
        &self,
        channel: &str,
        user_id: &str,
        thread_id: Option<&str>,
    ) -> Result<Uuid, DatabaseError> {
        let conn = self.connect().await?;
        let id = Uuid::new_v4();
        let now = fmt_ts(&Utc::now());
        conn.execute(
            "INSERT INTO conversations (id, channel, user_id, thread_id, started_at, last_activity) VALUES (?1, ?2, ?3, ?4, ?5, ?5)",
            params![id.to_string(), channel, user_id, opt_text(thread_id), now],
        )
        .await
        .map_err(|e| DatabaseError::Query(e.to_string()))?;
        Ok(id)
    }

    async fn touch_conversation(&self, id: Uuid) -> Result<(), DatabaseError> {
        let conn = self.connect().await?;
        let now = fmt_ts(&Utc::now());
        conn.execute(
            "UPDATE conversations SET last_activity = ?2 WHERE id = ?1",
            params![id.to_string(), now],
        )
        .await
        .map_err(|e| DatabaseError::Query(e.to_string()))?;
        Ok(())
    }

    async fn add_conversation_message(
        &self,
        conversation_id: Uuid,
        role: &str,
        content: &str,
    ) -> Result<Uuid, DatabaseError> {
        let conn = self.connect().await?;
        let id = Uuid::new_v4();
        let now = fmt_ts(&Utc::now());
        conn.execute(
                "INSERT INTO conversation_messages (id, conversation_id, role, content, created_at) VALUES (?1, ?2, ?3, ?4, ?5)",
                params![id.to_string(), conversation_id.to_string(), role, content, now],
            )
            .await
            .map_err(|e| DatabaseError::Query(e.to_string()))?;
        self.touch_conversation(conversation_id).await?;
        Ok(id)
    }

    async fn add_conversation_message_if_empty(
        &self,
        conversation_id: Uuid,
        role: &str,
        content: &str,
    ) -> Result<bool, DatabaseError> {
        let conn = self.connect().await?;
        let id = Uuid::new_v4();
        let now = fmt_ts(&Utc::now());
        let conv_str = conversation_id.to_string();
        let result = conn
            .execute(
                "INSERT INTO conversation_messages (id, conversation_id, role, content, created_at) \
                 SELECT ?1, ?2, ?3, ?4, ?5 \
                 WHERE NOT EXISTS ( \
                     SELECT 1 FROM conversation_messages WHERE conversation_id = ?2 \
                 )",
                params![id.to_string(), conv_str, role, content, now],
            )
            .await
            .map_err(|e| DatabaseError::Query(e.to_string()))?;
        if result > 0 {
            self.touch_conversation(conversation_id).await?;
        }
        Ok(result > 0)
    }

    async fn ensure_conversation(
        &self,
        id: Uuid,
        channel: &str,
        user_id: &str,
        thread_id: Option<&str>,
        source_channel: Option<&str>,
    ) -> Result<bool, DatabaseError> {
        let conn = self.connect().await?;
        let now = fmt_ts(&Utc::now());
        let affected = conn
            .execute(
            r#"
                INSERT INTO conversations (id, channel, user_id, thread_id, source_channel, started_at, last_activity)
                VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?6)
                ON CONFLICT (id) DO UPDATE SET last_activity = excluded.last_activity
                WHERE conversations.user_id = excluded.user_id
                  AND conversations.channel = excluded.channel
                "#,
            params![id.to_string(), channel, user_id, opt_text(thread_id), opt_text(source_channel), now],
        )
            .await
            .map_err(|e| DatabaseError::Query(e.to_string()))?;
        Ok(affected > 0)
    }

    async fn list_conversations_with_preview(
        &self,
        user_id: &str,
        channel: &str,
        limit: i64,
    ) -> Result<Vec<ConversationSummary>, DatabaseError> {
        let conn = self.connect().await?;
        let mut rows = conn
            .query(
                r#"
                SELECT
                    c.id,
                    c.started_at,
                    c.last_activity,
                    c.metadata,
                    c.channel,
                    (SELECT COUNT(*) FROM conversation_messages m WHERE m.conversation_id = c.id AND m.role = 'user') AS message_count,
                    (SELECT substr(m2.content, 1, 100)
                     FROM conversation_messages m2
                     WHERE m2.conversation_id = c.id AND m2.role = 'user'
                     ORDER BY m2.created_at ASC, m2.rowid ASC
                     LIMIT 1
                    ) AS title
                FROM conversations c
                WHERE c.user_id = ?1 AND c.channel = ?2
                ORDER BY datetime(c.last_activity) DESC
                LIMIT ?3
                "#,
                params![user_id, channel, limit],
            )
            .await
            .map_err(|e| DatabaseError::Query(e.to_string()))?;

        let mut results = Vec::new();
        while let Some(row) = rows
            .next()
            .await
            .map_err(|e| DatabaseError::Query(e.to_string()))?
        {
            let metadata = get_json(&row, 3);
            let thread_type = metadata
                .get("thread_type")
                .and_then(|v| v.as_str())
                .map(String::from);
            let sql_title = get_opt_text(&row, 6);
            let title = sql_title.or_else(|| {
                metadata
                    .get("routine_name")
                    .and_then(|v| v.as_str())
                    .map(String::from)
            });
            results.push(ConversationSummary {
                id: row
                    .get::<String>(0)
                    .unwrap_or_default()
                    .parse()
                    .unwrap_or_default(),
                started_at: get_ts(&row, 1),
                last_activity: get_ts(&row, 2),
                message_count: get_i64(&row, 5),
                title,
                thread_type,
                channel: get_text(&row, 4),
            });
        }
        Ok(results)
    }

    async fn list_conversations_all_channels(
        &self,
        user_id: &str,
        limit: i64,
    ) -> Result<Vec<ConversationSummary>, DatabaseError> {
        let conn = self.connect().await?;
        let mut rows = conn
            .query(
                r#"
                SELECT
                    c.id,
                    c.started_at,
                    c.last_activity,
                    c.metadata,
                    c.channel,
                    (SELECT COUNT(*) FROM conversation_messages m WHERE m.conversation_id = c.id AND m.role = 'user') AS message_count,
                    (SELECT substr(m2.content, 1, 100)
                     FROM conversation_messages m2
                     WHERE m2.conversation_id = c.id AND m2.role = 'user'
                     ORDER BY m2.created_at ASC, m2.rowid ASC
                     LIMIT 1
                    ) AS title
                FROM conversations c
                WHERE c.user_id = ?1
                ORDER BY datetime(c.last_activity) DESC
                LIMIT ?2
                "#,
                params![user_id, limit],
            )
            .await
            .map_err(|e| DatabaseError::Query(e.to_string()))?;

        let mut results = Vec::new();
        while let Some(row) = rows
            .next()
            .await
            .map_err(|e| DatabaseError::Query(e.to_string()))?
        {
            let metadata = get_json(&row, 3);
            let thread_type = metadata
                .get("thread_type")
                .and_then(|v| v.as_str())
                .map(String::from);
            let sql_title = get_opt_text(&row, 6);
            let title = sql_title.or_else(|| {
                metadata
                    .get("routine_name")
                    .and_then(|v| v.as_str())
                    .map(String::from)
            });
            results.push(ConversationSummary {
                id: row
                    .get::<String>(0)
                    .unwrap_or_default()
                    .parse()
                    .unwrap_or_default(),
                started_at: get_ts(&row, 1),
                last_activity: get_ts(&row, 2),
                message_count: get_i64(&row, 5),
                title,
                thread_type,
                channel: get_text(&row, 4),
            });
        }
        Ok(results)
    }

    /// Uses BEGIN IMMEDIATE to serialize concurrent writers and prevent
    /// duplicate routine conversations (TOCTOU race).
    async fn get_or_create_routine_conversation(
        &self,
        routine_id: Uuid,
        routine_name: &str,
        user_id: &str,
    ) -> Result<Uuid, DatabaseError> {
        let conn = self.connect().await?;
        let rid = routine_id.to_string();

        conn.execute("BEGIN IMMEDIATE", params![])
            .await
            .map_err(|e| DatabaseError::Query(e.to_string()))?;

        let result: Result<Uuid, DatabaseError> = async {
            let mut rows = conn
                .query(
                    r#"
                    SELECT id FROM conversations
                    WHERE user_id = ?1 AND json_extract(metadata, '$.routine_id') = ?2
                    LIMIT 1
                    "#,
                    params![user_id, rid],
                )
                .await
                .map_err(|e| DatabaseError::Query(e.to_string()))?;

            if let Some(row) = rows
                .next()
                .await
                .map_err(|e| DatabaseError::Query(e.to_string()))?
            {
                let id_str: String = row.get(0).unwrap_or_default();
                return id_str
                    .parse()
                    .map_err(|_| DatabaseError::Serialization("Invalid UUID".to_string()));
            }

            let id = Uuid::new_v4();
            let now = fmt_ts(&Utc::now());
            let metadata = serde_json::json!({
                "thread_type": "routine",
                "routine_id": routine_id.to_string(),
                "routine_name": routine_name,
            });
            conn.execute(
                "INSERT INTO conversations (id, channel, user_id, metadata, started_at, last_activity) VALUES (?1, ?2, ?3, ?4, ?5, ?5)",
                params![id.to_string(), "routine", user_id, metadata.to_string(), now],
            )
            .await
            .map_err(|e| DatabaseError::Query(e.to_string()))?;
            Ok(id)
        }
        .await;

        match &result {
            Ok(_) => {
                conn.execute("COMMIT", params![])
                    .await
                    .map_err(|e| DatabaseError::Query(e.to_string()))?;
            }
            Err(_) => {
                let _ = conn.execute("ROLLBACK", params![]).await;
            }
        }
        result
    }

    async fn find_routine_conversation(
        &self,
        routine_id: Uuid,
        user_id: &str,
    ) -> Result<Option<Uuid>, DatabaseError> {
        let conn = self.connect().await?;
        let rid = routine_id.to_string();
        let mut rows = conn
            .query(
                r#"
                SELECT id FROM conversations
                WHERE user_id = ?1 AND json_extract(metadata, '$.routine_id') = ?2
                LIMIT 1
                "#,
                params![user_id, rid],
            )
            .await
            .map_err(|e| DatabaseError::Query(e.to_string()))?;

        if let Some(row) = rows
            .next()
            .await
            .map_err(|e| DatabaseError::Query(e.to_string()))?
        {
            let id_str: String = row.get(0).map_err(|e| {
                DatabaseError::Query(format!("Failed to read conversation id: {e}"))
            })?;
            let id = id_str
                .parse()
                .map_err(|_| DatabaseError::Serialization("Invalid UUID".to_string()))?;
            return Ok(Some(id));
        }
        Ok(None)
    }

    /// Uses BEGIN IMMEDIATE to serialize concurrent writers and prevent
    /// duplicate heartbeat conversations (TOCTOU race).
    async fn get_or_create_heartbeat_conversation(
        &self,
        user_id: &str,
    ) -> Result<Uuid, DatabaseError> {
        let conn = self.connect().await?;

        conn.execute("BEGIN IMMEDIATE", params![])
            .await
            .map_err(|e| DatabaseError::Query(e.to_string()))?;

        let result: Result<Uuid, DatabaseError> = async {
            let mut rows = conn
                .query(
                    r#"
                    SELECT id FROM conversations
                    WHERE user_id = ?1 AND json_extract(metadata, '$.thread_type') = 'heartbeat'
                    LIMIT 1
                    "#,
                    params![user_id],
                )
                .await
                .map_err(|e| DatabaseError::Query(e.to_string()))?;

            if let Some(row) = rows
                .next()
                .await
                .map_err(|e| DatabaseError::Query(e.to_string()))?
            {
                let id_str: String = row.get(0).unwrap_or_default();
                return id_str
                    .parse()
                    .map_err(|_| DatabaseError::Serialization("Invalid UUID".to_string()));
            }

            let id = Uuid::new_v4();
            let now = fmt_ts(&Utc::now());
            let metadata = serde_json::json!({ "thread_type": "heartbeat" });
            conn.execute(
                "INSERT INTO conversations (id, channel, user_id, metadata, started_at, last_activity) VALUES (?1, ?2, ?3, ?4, ?5, ?5)",
                params![id.to_string(), "heartbeat", user_id, metadata.to_string(), now],
            )
            .await
            .map_err(|e| DatabaseError::Query(e.to_string()))?;
            Ok(id)
        }
        .await;

        match &result {
            Ok(_) => {
                conn.execute("COMMIT", params![])
                    .await
                    .map_err(|e| DatabaseError::Query(e.to_string()))?;
            }
            Err(_) => {
                let _ = conn.execute("ROLLBACK", params![]).await;
            }
        }
        result
    }

    async fn get_or_create_assistant_conversation(
        &self,
        user_id: &str,
        channel: &str,
    ) -> Result<Uuid, DatabaseError> {
        let conn = self.connect().await?;
        // Try to find existing
        let mut rows = conn
            .query(
                r#"
                SELECT id FROM conversations
                WHERE user_id = ?1 AND channel = ?2
                  AND json_extract(metadata, '$.thread_type') = 'assistant'
                LIMIT 1
                "#,
                params![user_id, channel],
            )
            .await
            .map_err(|e| DatabaseError::Query(e.to_string()))?;

        if let Some(row) = rows
            .next()
            .await
            .map_err(|e| DatabaseError::Query(e.to_string()))?
        {
            let id_str: String = row.get(0).unwrap_or_default();
            return id_str
                .parse()
                .map_err(|_| DatabaseError::Serialization("Invalid UUID".to_string()));
        }

        // Create new
        let id = Uuid::new_v4();
        let now = fmt_ts(&Utc::now());
        let metadata = serde_json::json!({"thread_type": "assistant", "title": "Assistant"});
        conn.execute(
            "INSERT INTO conversations (id, channel, user_id, metadata, started_at, last_activity) VALUES (?1, ?2, ?3, ?4, ?5, ?5)",
            params![id.to_string(), channel, user_id, metadata.to_string(), now],
        )
        .await
        .map_err(|e| DatabaseError::Query(e.to_string()))?;
        Ok(id)
    }

    async fn create_conversation_with_metadata(
        &self,
        channel: &str,
        user_id: &str,
        metadata: &serde_json::Value,
    ) -> Result<Uuid, DatabaseError> {
        let conn = self.connect().await?;
        let id = Uuid::new_v4();
        let now = fmt_ts(&Utc::now());
        conn.execute(
            "INSERT INTO conversations (id, channel, user_id, metadata, started_at, last_activity) VALUES (?1, ?2, ?3, ?4, ?5, ?5)",
            params![id.to_string(), channel, user_id, metadata.to_string(), now],
        )
        .await
        .map_err(|e| DatabaseError::Query(e.to_string()))?;
        Ok(id)
    }

    async fn list_conversation_messages_paginated(
        &self,
        conversation_id: Uuid,
        before: Option<MessageCursor>,
        limit: i64,
    ) -> Result<(Vec<ConversationMessage>, bool), DatabaseError> {
        let conn = self.connect().await?;
        // A persisted turn can span user/tool_calls/interrupted/assistant rows.
        // Walk back to the turn's user row so a page never starts mid-turn.
        // Bounded on purpose: a longer run of marker rows stops at the scan
        // limit, and `has_more` then reports the older rows that remain.
        const TURN_LOOKBEHIND: i64 = 32;
        let scan_limit = limit.max(0) + TURN_LOOKBEHIND;
        let cid = conversation_id.to_string();

        // Keyset window on (created_at, id): a timestamp alone skips rows that
        // share it, because the stored precision is milliseconds (WI#1211).
        let mut rows = match before {
            Some(cursor) => {
                conn.query(
                    r#"
                    SELECT id, role, content, created_at
                    FROM conversation_messages
                    WHERE conversation_id = ?1
                      AND (created_at < ?2 OR (created_at = ?2 AND id < ?3))
                    ORDER BY created_at DESC, id DESC
                    LIMIT ?4
                    "#,
                    params![
                        cid,
                        fmt_ts(&cursor.created_at),
                        cursor.id.to_string(),
                        scan_limit
                    ],
                )
                .await
            }
            None => {
                conn.query(
                    r#"
                    SELECT id, role, content, created_at
                    FROM conversation_messages
                    WHERE conversation_id = ?1
                    ORDER BY created_at DESC, id DESC
                    LIMIT ?2
                    "#,
                    params![cid, scan_limit],
                )
                .await
            }
        }
        .map_err(|e| DatabaseError::Query(e.to_string()))?;

        let mut all = Vec::new();
        while let Some(row) = rows
            .next()
            .await
            .map_err(|e| DatabaseError::Query(e.to_string()))?
        {
            all.push(ConversationMessage {
                id: get_text(&row, 0).parse().unwrap_or_default(),
                role: get_text(&row, 1),
                content: get_text(&row, 2),
                created_at: get_ts(&row, 3),
            });
        }

        // Rows are newest-first: extend the page past `limit` only while its
        // oldest row is a continuation of a turn whose user row is older.
        let mut take_count = (all.len() as i64).min(limit.max(0)) as usize;
        while take_count > 0 && take_count < all.len() {
            if all[take_count - 1].role == crate::history::roles::USER_ROLE {
                break;
            }
            take_count += 1;
        }

        // Only an exhausted scan proves nothing older exists; a batch that ran
        // out mid-turn still has older rows behind it.
        let scan_exhausted = (all.len() as i64) < scan_limit;
        let has_more = if scan_exhausted {
            all.len() > take_count
        } else {
            match all.get(take_count.saturating_sub(1)) {
                Some(boundary) => {
                    let mut older = conn
                        .query(
                            r#"
                            SELECT 1
                            FROM conversation_messages
                            WHERE conversation_id = ?1
                              AND (created_at < ?2 OR (created_at = ?2 AND id < ?3))
                            LIMIT 1
                            "#,
                            params![
                                conversation_id.to_string(),
                                fmt_ts(&boundary.created_at),
                                boundary.id.to_string(),
                            ],
                        )
                        .await
                        .map_err(|e| DatabaseError::Query(e.to_string()))?;
                    older
                        .next()
                        .await
                        .map_err(|e| DatabaseError::Query(e.to_string()))?
                        .is_some()
                }
                None => false,
            }
        };

        all.truncate(take_count);
        all.reverse(); // oldest first
        Ok((all, has_more))
    }

    async fn update_conversation_metadata_field(
        &self,
        id: Uuid,
        key: &str,
        value: &serde_json::Value,
    ) -> Result<(), DatabaseError> {
        let conn = self.connect().await?;
        // SQLite: use json_patch to merge the key
        let patch = serde_json::json!({ key: value });
        conn.execute(
            "UPDATE conversations SET metadata = json_patch(metadata, ?2) WHERE id = ?1",
            params![id.to_string(), patch.to_string()],
        )
        .await
        .map_err(|e| DatabaseError::Query(e.to_string()))?;
        Ok(())
    }

    async fn get_conversation_metadata(
        &self,
        id: Uuid,
    ) -> Result<Option<serde_json::Value>, DatabaseError> {
        let conn = self.connect().await?;
        let mut rows = conn
            .query(
                "SELECT metadata FROM conversations WHERE id = ?1",
                params![id.to_string()],
            )
            .await
            .map_err(|e| DatabaseError::Query(e.to_string()))?;

        match rows
            .next()
            .await
            .map_err(|e| DatabaseError::Query(e.to_string()))?
        {
            Some(row) => Ok(Some(get_json(&row, 0))),
            None => Ok(None),
        }
    }

    async fn list_conversation_messages(
        &self,
        conversation_id: Uuid,
    ) -> Result<Vec<ConversationMessage>, DatabaseError> {
        let conn = self.connect().await?;
        let mut rows = conn
            .query(
                r#"
                SELECT id, role, content, created_at
                FROM conversation_messages
                WHERE conversation_id = ?1
                ORDER BY created_at ASC, rowid ASC
                "#,
                params![conversation_id.to_string()],
            )
            .await
            .map_err(|e| DatabaseError::Query(e.to_string()))?;

        let mut messages = Vec::new();
        while let Some(row) = rows
            .next()
            .await
            .map_err(|e| DatabaseError::Query(e.to_string()))?
        {
            messages.push(ConversationMessage {
                id: get_text(&row, 0).parse().unwrap_or_default(),
                role: get_text(&row, 1),
                content: get_text(&row, 2),
                created_at: get_ts(&row, 3),
            });
        }
        Ok(messages)
    }

    async fn conversation_belongs_to_user(
        &self,
        conversation_id: Uuid,
        user_id: &str,
    ) -> Result<bool, DatabaseError> {
        let conn = self.connect().await?;
        let mut rows = conn
            .query(
                "SELECT 1 FROM conversations WHERE id = ?1 AND user_id = ?2",
                libsql::params![conversation_id.to_string(), user_id],
            )
            .await
            .map_err(|e| DatabaseError::Query(e.to_string()))?;
        let found = rows
            .next()
            .await
            .map_err(|e| DatabaseError::Query(e.to_string()))?;
        Ok(found.is_some())
    }

    async fn get_conversation_source_channel(
        &self,
        conversation_id: Uuid,
    ) -> Result<Option<String>, DatabaseError> {
        let conn = self.connect().await?;
        let mut rows = conn
            .query(
                "SELECT source_channel FROM conversations WHERE id = ?1",
                params![conversation_id.to_string()],
            )
            .await
            .map_err(|e| DatabaseError::Query(e.to_string()))?;
        match rows
            .next()
            .await
            .map_err(|e| DatabaseError::Query(e.to_string()))?
        {
            Some(row) => Ok(get_opt_text(&row, 0)),
            None => Ok(None),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::Database;


    /// Isolated file-backed backend.
    ///
    /// `new_memory()` opens a fresh `:memory:` database on every connection,
    /// so the migrations run on one connection are invisible to the next.
    async fn pagination_backend(name: &str) -> LibSqlBackend {
        let dir = tempfile::tempdir().unwrap();
        let backend = LibSqlBackend::new_local(&dir.path().join(format!("{name}.db")))
            .await
            .unwrap();
        backend.run_migrations().await.unwrap();
        // The temp dir must outlive the backend; leak it for the test process.
        std::mem::forget(dir);
        backend
    }

    #[tokio::test]
    async fn test_get_or_create_routine_conversation_is_idempotent() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("test_routine_conv.db");
        let backend = LibSqlBackend::new_local(&db_path).await.unwrap();
        backend.run_migrations().await.unwrap();

        let routine_id = Uuid::new_v4();
        let user_id = "test_user";

        // First call — creates the conversation
        let id1 = backend
            .get_or_create_routine_conversation(routine_id, "my-routine", user_id)
            .await
            .unwrap();

        // Second call — should return the SAME conversation
        let id2 = backend
            .get_or_create_routine_conversation(routine_id, "my-routine", user_id)
            .await
            .unwrap();

        assert_eq!(id1, id2, "Expected same conversation ID on repeated calls");

        // Third call — still the same
        let id3 = backend
            .get_or_create_routine_conversation(routine_id, "my-routine", user_id)
            .await
            .unwrap();

        assert_eq!(id1, id3);

        // Different routine_id should get a different conversation
        let other_routine_id = Uuid::new_v4();
        let id4 = backend
            .get_or_create_routine_conversation(other_routine_id, "other-routine", user_id)
            .await
            .unwrap();

        assert_ne!(
            id1, id4,
            "Different routines should get different conversations"
        );
    }

    #[tokio::test]
    async fn test_routine_conversation_persists_across_messages() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("test_routine_persist.db");
        let backend = LibSqlBackend::new_local(&db_path).await.unwrap();
        backend.run_migrations().await.unwrap();

        let routine_id = Uuid::new_v4();
        let user_id = "test_user";

        // First invocation: create conversation and add a message
        let id1 = backend
            .get_or_create_routine_conversation(routine_id, "my-routine", user_id)
            .await
            .unwrap();

        backend
            .add_conversation_message(id1, "assistant", "[cron] Completed: all good")
            .await
            .unwrap();

        // Second invocation: should find existing conversation
        let id2 = backend
            .get_or_create_routine_conversation(routine_id, "my-routine", user_id)
            .await
            .unwrap();

        assert_eq!(id1, id2, "Second invocation should reuse same conversation");

        backend
            .add_conversation_message(id2, "assistant", "[cron] Completed: still good")
            .await
            .unwrap();

        // Verify only one routine conversation exists (not two)
        let convs = backend
            .list_conversations_all_channels(user_id, 50)
            .await
            .unwrap();

        let routine_convs: Vec<_> = convs.iter().filter(|c| c.channel == "routine").collect();
        assert_eq!(
            routine_convs.len(),
            1,
            "Should have exactly 1 routine conversation, found {}",
            routine_convs.len()
        );
    }

    #[tokio::test]
    async fn test_get_or_create_heartbeat_conversation_is_idempotent() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("test_heartbeat_conv.db");
        let backend = LibSqlBackend::new_local(&db_path).await.unwrap();
        backend.run_migrations().await.unwrap();

        let user_id = "test_user";

        let id1 = backend
            .get_or_create_heartbeat_conversation(user_id)
            .await
            .unwrap();

        let id2 = backend
            .get_or_create_heartbeat_conversation(user_id)
            .await
            .unwrap();

        assert_eq!(
            id1, id2,
            "Expected same heartbeat conversation on repeated calls"
        );
    }

    #[tokio::test]
    async fn bookkeeping_roles_never_surface_as_titles_or_counts() {
        use crate::history::roles::{
            ASSISTANT_ROLE, BOOKKEEPING_ROLES, USER_ROLE, classify_conversation_role,
        };

        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("test_role_census.db");
        let backend = LibSqlBackend::new_local(&db_path).await.unwrap();
        backend.run_migrations().await.unwrap();

        let user_id = "census_user";
        let channel = "cli";
        let conv = backend
            .create_conversation(channel, user_id, None)
            .await
            .unwrap();

        // Bookkeeping rows land first: none may become the title.
        for role in BOOKKEEPING_ROLES {
            assert!(!matches!(
                classify_conversation_role(role),
                crate::history::roles::ConversationRole::User
                    | crate::history::roles::ConversationRole::Assistant
            ));
            backend
                .add_conversation_message(conv, role, &format!("{role} payload"))
                .await
                .unwrap();
        }
        backend
            .add_conversation_message(conv, USER_ROLE, "real question")
            .await
            .unwrap();
        backend
            .add_conversation_message(conv, ASSISTANT_ROLE, "real answer")
            .await
            .unwrap();

        for summaries in [
            backend
                .list_conversations_with_preview(user_id, channel, 10)
                .await
                .unwrap(),
            backend
                .list_conversations_all_channels(user_id, 10)
                .await
                .unwrap(),
        ] {
            let summary = summaries
                .iter()
                .find(|s| s.id == conv)
                .expect("conversation listed");
            assert_eq!(
                summary.message_count, 1,
                "only the user row counts as a message"
            );
            assert_eq!(summary.title.as_deref(), Some("real question"));
        }
    }

    /// WI#1211: page with `limit=50` over a recovered turn that the page
    /// boundary would otherwise split, and prove the cursor still reaches the
    /// oldest rows.
    ///
    /// Layout (oldest first): one plain pair, a six-row recovered turn
    /// (`user`, three `turn_recovery` markers, `tool_calls`, `assistant`), then
    /// `newer` plain pairs. `newer` is swept across the 45..=51 window the
    /// report found lossy; every value must round-trip through the cursors.
    #[tokio::test]
    async fn test_paginated_messages_reaches_older_turns_across_boundary() {
        use crate::history::roles::{
            ASSISTANT_ROLE, TOOL_CALLS_ROLE, TURN_RECOVERY_ROLE, USER_ROLE,
        };

        for newer in 45..=51 {
            let backend = pagination_backend("boundary").await;
            let conv = backend
                .create_conversation("gateway", "alice", None)
                .await
                .unwrap();

            let mut expected = Vec::new();
            let mut push = |role: &str, content: String| {
                expected.push((role.to_string(), content));
            };
            push(USER_ROLE, "oldest question".to_string());
            push(ASSISTANT_ROLE, "oldest answer".to_string());
            push(USER_ROLE, "recovered question".to_string());
            for marker in ["Retrying", "Processing", "Completed"] {
                push(
                    TURN_RECOVERY_ROLE,
                    format!(r#"{{"state":"{marker}"}}"#),
                );
            }
            push(TOOL_CALLS_ROLE, "[]".to_string());
            push(ASSISTANT_ROLE, "Complete.".to_string());
            for i in 0..newer {
                push(USER_ROLE, format!("q{i}"));
                push(ASSISTANT_ROLE, format!("a{i}"));
            }

            let conn = backend.connect().await.unwrap();
            let base = chrono::Utc::now() - chrono::Duration::seconds(expected.len() as i64);
            for (idx, (role, content)) in expected.iter().enumerate() {
                let ts = fmt_ts(&(base + chrono::Duration::seconds(idx as i64)));
                conn.execute(
                    "INSERT INTO conversation_messages (id, conversation_id, role, content, created_at) \
                     VALUES (?1, ?2, ?3, ?4, ?5)",
                    params![
                        Uuid::new_v4().to_string(),
                        conv.to_string(),
                        role.as_str(),
                        content.as_str(),
                        ts
                    ],
                )
                .await
                .unwrap();
            }

            let total = expected.len();
            let (first, mut has_more) = backend
                .list_conversation_messages_paginated(conv, None, 50)
                .await
                .unwrap();
            let mut collected: Vec<(String, String)> = first
                .iter()
                .map(|m| (m.role.clone(), m.content.clone()))
                .collect();
            let mut cursor = MessageCursor::oldest(&first);
            let mut pages = 1;
            let mut page_of_recovered: Option<Vec<(String, String)>> = None;
            if first.iter().any(|m| m.content == "recovered question") {
                page_of_recovered = Some(collected.clone());
            }

            while has_more {
                let cursor_value = cursor.expect("a page with has_more must expose a cursor");
                let (page, more) = backend
                    .list_conversation_messages_paginated(conv, Some(cursor_value), 50)
                    .await
                    .unwrap();
                assert!(
                    !page.is_empty(),
                    "newer={newer}: a page with has_more must not be empty"
                );
                // A page that still has older rows behind it must end on a turn
                // boundary, or the turn it splits loses its question.
                assert_eq!(
                    page.first().map(|m| m.role.as_str()),
                    Some(USER_ROLE),
                    "newer={newer}: a page with older rows must start at a user row"
                );
                let next = MessageCursor::oldest(&page);
                assert_ne!(
                    next,
                    Some(cursor_value),
                    "newer={newer}: the cursor must advance"
                );
                cursor = next;
                has_more = more;
                pages += 1;
                assert!(pages <= 8, "newer={newer}: pagination did not terminate");
                let older: Vec<(String, String)> = page
                    .iter()
                    .map(|m| (m.role.clone(), m.content.clone()))
                    .collect();
                if older.iter().any(|(_, c)| c == "recovered question") {
                    page_of_recovered = Some(older.clone());
                }
                collected.splice(0..0, older);
            }

            let recovered_page = page_of_recovered.expect("the recovered turn must be reachable");
            for content in [
                "recovered question",
                r#"{"state":"Retrying"}"#,
                r#"{"state":"Processing"}"#,
                r#"{"state":"Completed"}"#,
                "[]",
                "Complete.",
            ] {
                assert!(
                    recovered_page.iter().any(|(_, c)| c == content),
                    "newer={newer}: {content:?} must stay on the recovered turn's page"
                );
            }

            assert_eq!(
                collected, expected,
                "newer={newer}: paging must reach every row exactly once"
            );
            assert_eq!(collected.len(), total);
        }
    }

    /// WI#1211: two rows sharing a timestamp must both be reachable, and the
    /// cursor must not skip the tied row that is still older than the page.
    #[tokio::test]
    async fn test_paginated_messages_does_not_skip_equal_timestamp_rows() {
        use crate::history::roles::{ASSISTANT_ROLE, USER_ROLE};

        let backend = pagination_backend("equal_timestamp").await;
        let conv = backend
            .create_conversation("gateway", "alice", None)
            .await
            .unwrap();
        let conn = backend.connect().await.unwrap();

        let base = chrono::Utc::now() - chrono::Duration::seconds(100);
        let mut expected: Vec<(String, String)> = vec![
            (USER_ROLE.to_string(), "oldest question".to_string()),
            (ASSISTANT_ROLE.to_string(), "oldest answer".to_string()),
            (USER_ROLE.to_string(), "tied first".to_string()),
            (USER_ROLE.to_string(), "tied second".to_string()),
            (ASSISTANT_ROLE.to_string(), "answer".to_string()),
        ];
        for i in 0..24 {
            expected.push((USER_ROLE.to_string(), format!("q{i}")));
            expected.push((ASSISTANT_ROLE.to_string(), format!("a{i}")));
        }

        for (idx, (role, content)) in expected.iter().enumerate() {
            // Rows 2 and 3 deliberately share one timestamp.
            let offset = if idx <= 2 { idx } else { idx - 1 } as i64;
            let ts = fmt_ts(&(base + chrono::Duration::seconds(offset)));
            conn.execute(
                "INSERT INTO conversation_messages (id, conversation_id, role, content, created_at) \
                 VALUES (?1, ?2, ?3, ?4, ?5)",
                params![
                    Uuid::new_v4().to_string(),
                    conv.to_string(),
                    role.as_str(),
                    content.as_str(),
                    ts
                ],
            )
            .await
            .unwrap();
        }

        let (first, mut has_more) = backend
            .list_conversation_messages_paginated(conv, None, 50)
            .await
            .unwrap();
        let mut collected: Vec<(String, String)> = first
            .iter()
            .map(|m| (m.role.clone(), m.content.clone()))
            .collect();
        let mut cursor = MessageCursor::oldest(&first);
        while has_more {
            let (page, more) = backend
                .list_conversation_messages_paginated(
                    conv,
                    Some(cursor.expect("cursor must exist")),
                    50,
                )
                .await
                .unwrap();
            cursor = MessageCursor::oldest(&page);
            has_more = more;
            let older: Vec<(String, String)> = page
                .iter()
                .map(|m| (m.role.clone(), m.content.clone()))
                .collect();
            collected.splice(0..0, older);
        }

        // Rows sharing a timestamp are ordered by id, so the page boundary can
        // land between them; what must hold is that nothing is lost or repeated.
        let mut sorted_collected = collected.clone();
        sorted_collected.sort();
        let mut sorted_expected = expected.clone();
        sorted_expected.sort();
        assert_eq!(
            sorted_collected, sorted_expected,
            "tied rows must appear exactly once and older history must stay reachable"
        );
    }

    /// WI#1211: a run of standalone assistant rows has no owning user row, so
    /// the page boundary must still report older rows and keep them reachable.
    #[tokio::test]
    async fn test_paginated_messages_reaches_below_standalone_rows() {
        use crate::history::roles::{ASSISTANT_ROLE, USER_ROLE};

        let backend = pagination_backend("standalone").await;
        let conv = backend
            .create_conversation("gateway", "alice", None)
            .await
            .unwrap();
        let conn = backend.connect().await.unwrap();

        let base = chrono::Utc::now() - chrono::Duration::seconds(200);
        let mut expected: Vec<(String, String)> = Vec::new();
        expected.push((USER_ROLE.to_string(), "oldest question".to_string()));
        expected.push((ASSISTANT_ROLE.to_string(), "oldest answer".to_string()));
        for i in 0..55 {
            expected.push((ASSISTANT_ROLE.to_string(), format!("notice {i}")));
        }

        for (idx, (role, content)) in expected.iter().enumerate() {
            let ts = fmt_ts(&(base + chrono::Duration::seconds(idx as i64)));
            conn.execute(
                "INSERT INTO conversation_messages (id, conversation_id, role, content, created_at) \
                 VALUES (?1, ?2, ?3, ?4, ?5)",
                params![
                    Uuid::new_v4().to_string(),
                    conv.to_string(),
                    role.as_str(),
                    content.as_str(),
                    ts
                ],
            )
            .await
            .unwrap();
        }

        let (first, mut has_more) = backend
            .list_conversation_messages_paginated(conv, None, 50)
            .await
            .unwrap();
        let mut collected: Vec<(String, String)> = first
            .iter()
            .map(|m| (m.role.clone(), m.content.clone()))
            .collect();
        let mut cursor = MessageCursor::oldest(&first);
        while has_more {
            let (page, more) = backend
                .list_conversation_messages_paginated(
                    conv,
                    Some(cursor.expect("cursor must exist")),
                    50,
                )
                .await
                .unwrap();
            assert_eq!(
                page.first().map(|m| m.role.as_str()),
                Some(USER_ROLE),
                "a page with older rows must start at a user row"
            );
            cursor = MessageCursor::oldest(&page);
            has_more = more;
            let older: Vec<(String, String)> = page
                .iter()
                .map(|m| (m.role.clone(), m.content.clone()))
                .collect();
            collected.splice(0..0, older);
        }

        assert_eq!(
            collected, expected,
            "standalone rows must not exhaust the page and hide older history"
        );
    }

    /// WI#1211: pagination stays scoped to its own conversation.
    #[tokio::test]
    async fn test_paginated_messages_keeps_conversation_isolation() {
        use crate::history::roles::USER_ROLE;

        let backend = pagination_backend("isolation").await;
        let mine = backend
            .create_conversation("gateway", "alice", None)
            .await
            .unwrap();
        let theirs = backend
            .create_conversation("gateway", "mallory", None)
            .await
            .unwrap();

        for i in 0..3 {
            backend
                .add_conversation_message(mine, USER_ROLE, &format!("mine {i}"))
                .await
                .unwrap();
            backend
                .add_conversation_message(theirs, USER_ROLE, &format!("theirs {i}"))
                .await
                .unwrap();
        }

        let (rows, has_more) = backend
            .list_conversation_messages_paginated(mine, None, 50)
            .await
            .unwrap();
        assert!(!has_more);
        assert_eq!(rows.len(), 3);
        assert!(rows.iter().all(|m| m.content.starts_with("mine")));
    }
}
