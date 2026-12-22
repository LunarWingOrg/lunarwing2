//! Tool failure-related ToolFailureStore implementation for LibSqlBackend.

use async_trait::async_trait;
use libsql::params;
use uuid::Uuid;

use super::{LibSqlBackend, fmt_ts, get_i64, get_opt_text, get_text, get_ts};
use crate::agent::BrokenTool;
use crate::db::ToolFailureStore;
use crate::error::DatabaseError;

use chrono::Utc;

#[async_trait]
impl ToolFailureStore for LibSqlBackend {
    async fn record_tool_failure(
        &self,
        tool_name: &str,
        error_message: &str,
    ) -> Result<(), DatabaseError> {
        let conn = self.connect().await?;
        let now = fmt_ts(&Utc::now());
        conn.execute(
            r#"
                INSERT INTO tool_failures (id, tool_name, error_message, error_count, last_failure)
                VALUES (?1, ?2, ?3, 1, ?4)
                ON CONFLICT (tool_name) DO UPDATE SET
                    error_message = ?3,
                    error_count = tool_failures.error_count + 1,
                    last_failure = ?4
                "#,
            params![Uuid::new_v4().to_string(), tool_name, error_message, now],
        )
        .await
        .map_err(|e| DatabaseError::Query(e.to_string()))?;
        Ok(())
    }

    async fn get_broken_tools(&self, threshold: i32) -> Result<Vec<BrokenTool>, DatabaseError> {
        let conn = self.connect().await?;
        let mut rows = conn
            .query(
                r#"
                SELECT tool_name, error_message, error_count, first_failure, last_failure,
                       last_build_result, repair_attempts
                FROM tool_failures
                WHERE error_count >= ?1
                ORDER BY error_count DESC
                "#,
                params![threshold as i64],
            )
            .await
            .map_err(|e| DatabaseError::Query(e.to_string()))?;

        let mut tools = Vec::new();
        while let Some(row) = rows
            .next()
            .await
            .map_err(|e| DatabaseError::Query(e.to_string()))?
        {
            tools.push(BrokenTool {
                name: get_text(&row, 0),
                last_error: get_opt_text(&row, 1),
                failure_count: get_i64(&row, 2) as u32,
                first_failure: get_ts(&row, 3),
                last_failure: get_ts(&row, 4),
                last_build_result: get_opt_text(&row, 5)
                    .and_then(|s| serde_json::from_str(&s).ok()),
                repair_attempts: get_i64(&row, 6) as u32,
            });
        }
        Ok(tools)
    }

    async fn mark_tool_repaired(&self, tool_name: &str) -> Result<(), DatabaseError> {
        let conn = self.connect().await?;
        let now = fmt_ts(&Utc::now());
        conn.execute(
            "UPDATE tool_failures SET repaired_at = ?2, error_count = 0, repair_attempts = 0 \
             WHERE tool_name = ?1",
            params![tool_name, now],
        )
        .await
        .map_err(|e| DatabaseError::Query(e.to_string()))?;
        Ok(())
    }

    async fn increment_repair_attempts(&self, tool_name: &str) -> Result<(), DatabaseError> {
        let conn = self.connect().await?;
        conn.execute(
            "UPDATE tool_failures SET repair_attempts = repair_attempts + 1 WHERE tool_name = ?1",
            params![tool_name],
        )
        .await
        .map_err(|e| DatabaseError::Query(e.to_string()))?;
        Ok(())
    }

    async fn record_tool_success(&self, tool_name: &str) -> Result<(), DatabaseError> {
        let conn = self.connect().await?;
        conn.execute(
            "UPDATE tool_failures SET error_count = 0, repair_attempts = 0 WHERE tool_name = ?1",
            params![tool_name],
        )
        .await
        .map_err(|e| DatabaseError::Query(e.to_string()))?;
        Ok(())
    }

    async fn reset_tool_repair_attempts(&self) -> Result<u64, DatabaseError> {
        let conn = self.connect().await?;
        let rows = conn
            .execute(
                "UPDATE tool_failures SET repair_attempts = 0 WHERE repair_attempts > 0",
                (),
            )
            .await
            .map_err(|e| DatabaseError::Query(e.to_string()))?;
        Ok(rows)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::Database;

    /// A tool repaired by a rebuild must stay detectable: four new failures
    /// stay below the threshold and the fifth opens a new incident. Before
    /// WI#1267 `get_broken_tools` also required `repaired_at IS NULL`, so
    /// every later incident for a repaired tool was invisible.
    #[tokio::test]
    async fn repaired_tool_is_detected_again_by_new_failures() {
        let dir = tempfile::tempdir().unwrap();
        let backend = LibSqlBackend::new_local(&dir.path().join("test.db"))
            .await
            .unwrap();
        backend.run_migrations().await.unwrap();

        for _ in 0..5 {
            backend
                .record_tool_failure("wasm-tool", "boom")
                .await
                .unwrap();
        }
        assert_eq!(backend.get_broken_tools(5).await.unwrap().len(), 1);

        backend.mark_tool_repaired("wasm-tool").await.unwrap();
        assert!(
            backend.get_broken_tools(5).await.unwrap().is_empty(),
            "a repaired tool is not broken"
        );

        for _ in 0..4 {
            backend
                .record_tool_failure("wasm-tool", "boom again")
                .await
                .unwrap();
        }
        assert!(
            backend.get_broken_tools(5).await.unwrap().is_empty(),
            "four new failures must stay below the threshold"
        );

        backend
            .record_tool_failure("wasm-tool", "boom again")
            .await
            .unwrap();
        let rows = backend.get_broken_tools(5).await.unwrap();
        assert_eq!(rows.len(), 1, "the fifth failure must be visible");
        assert_eq!(
            rows[0].repair_attempts, 0,
            "the new incident starts with its own repair budget"
        );
    }

    /// A row written by the pre-WI#1267 code — repair marker set, failures
    /// accumulated behind it, a spent attempt — must be visible on the first
    /// sweep after upgrade, without waiting for another failure.
    #[tokio::test]
    async fn legacy_repaired_row_is_visible_on_the_first_sweep() {
        let dir = tempfile::tempdir().unwrap();
        let backend = LibSqlBackend::new_local(&dir.path().join("test.db"))
            .await
            .unwrap();
        backend.run_migrations().await.unwrap();
        let conn = backend.connect().await.unwrap();

        for (name, failures) in [("at-four", 4), ("at-five", 5), ("at-nine", 9)] {
            conn.execute(
                "INSERT INTO tool_failures \
                 (id, tool_name, error_message, error_count, first_failure, last_failure, \
                  repaired_at, repair_attempts) \
                 VALUES (?1, ?2, 'boom', ?3, ?4, ?4, ?4, 2)",
                params![
                    Uuid::new_v4().to_string(),
                    name,
                    failures,
                    fmt_ts(&Utc::now())
                ],
            )
            .await
            .unwrap();
        }

        // The startup reset runs first, exactly as the engine does.
        assert_eq!(backend.reset_tool_repair_attempts().await.unwrap(), 3);

        let rows = backend.get_broken_tools(5).await.unwrap();
        let names: Vec<&str> = rows.iter().map(|tool| tool.name.as_str()).collect();
        assert_eq!(
            names,
            vec!["at-nine", "at-five"],
            "the already-threshold rows must be visible on the first sweep"
        );
        assert_eq!(rows[0].failure_count, 9);
        assert_eq!(rows[0].repair_attempts, 0);
        assert_eq!(rows[1].failure_count, 5);
        assert_eq!(rows[1].repair_attempts, 0);
        assert!(
            !rows.iter().any(|tool| tool.name == "at-four"),
            "four post-repair failures must stay below the threshold"
        );
    }

    /// The repair timestamp is history, not an eligibility filter: recording
    /// new failures must never erase the time of the last repair.
    #[tokio::test]
    async fn repair_history_survives_new_failures() {
        let dir = tempfile::tempdir().unwrap();
        let backend = LibSqlBackend::new_local(&dir.path().join("test.db"))
            .await
            .unwrap();
        backend.run_migrations().await.unwrap();
        let conn = backend.connect().await.unwrap();

        for _ in 0..5 {
            backend
                .record_tool_failure("wasm-tool", "boom")
                .await
                .unwrap();
        }
        backend.mark_tool_repaired("wasm-tool").await.unwrap();

        let read_repaired_at = |conn: libsql::Connection| async move {
            let mut rows = conn
                .query(
                    "SELECT repaired_at FROM tool_failures WHERE tool_name = ?1",
                    params!["wasm-tool"],
                )
                .await
                .unwrap();
            rows.next()
                .await
                .unwrap()
                .unwrap()
                .get::<String>(0)
                .unwrap()
        };
        let repaired_at = read_repaired_at(conn).await;
        assert!(!repaired_at.is_empty(), "the repair must be timestamped");

        for _ in 0..5 {
            backend
                .record_tool_failure("wasm-tool", "boom again")
                .await
                .unwrap();
        }

        let conn = backend.connect().await.unwrap();
        assert_eq!(
            read_repaired_at(conn).await,
            repaired_at,
            "new failures must not retire the last repair time"
        );
        assert_eq!(backend.get_broken_tools(5).await.unwrap().len(), 1);
    }

    /// An unresolved incident carries no repair marker, so it keeps its
    /// accumulated count and its spent attempts: no per-failure budget reset.
    #[tokio::test]
    async fn unresolved_incident_keeps_its_attempt_cap() {
        let dir = tempfile::tempdir().unwrap();
        let backend = LibSqlBackend::new_local(&dir.path().join("test.db"))
            .await
            .unwrap();
        backend.run_migrations().await.unwrap();

        for _ in 0..5 {
            backend
                .record_tool_failure("wedged-tool", "boom")
                .await
                .unwrap();
        }
        for _ in 0..3 {
            backend
                .increment_repair_attempts("wedged-tool")
                .await
                .unwrap();
        }

        for _ in 0..5 {
            backend
                .record_tool_failure("wedged-tool", "boom")
                .await
                .unwrap();
        }

        let rows = backend.get_broken_tools(5).await.unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].failure_count, 10, "genuine failures accumulate");
        assert_eq!(
            rows[0].repair_attempts, 3,
            "an unresolved incident keeps its attempt cap"
        );
    }
}
