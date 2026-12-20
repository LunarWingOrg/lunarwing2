//! Workspace-related WorkspaceStore implementation for LibSqlBackend.

use std::collections::HashMap;

use async_trait::async_trait;
use libsql::params;
use uuid::Uuid;

use super::{
    LibSqlBackend, fmt_ts, get_i64, get_json, get_opt_text, get_opt_ts, get_text, get_ts,
    row_to_memory_document,
};
use crate::db::WorkspaceStore;
use crate::error::{DatabaseError, WorkspaceError};
use crate::workspace::{
    DocumentVersion, MemoryChunk, MemoryDocument, RankedResult, SearchConfig, SearchResult,
    VersionSummary, WorkspaceEntry, WorkspaceFileContent, fuse_results,
};

use chrono::{DateTime, Utc};

/// Whether a libSQL statement error is lock contention, by result code.
///
/// WI#1186: the result code is read from the driver's own error value, never
/// from message text, a filename, or call arguments.
fn libsql_lock_cause(error: &libsql::Error) -> Option<&'static str> {
    match error {
        // `code` is the primary result code; the extended code carries the
        // specific busy/locked sub-reason (recovery, snapshot, shared cache).
        libsql::Error::SqliteFailure(code, _) => match code & 0xff {
            libsql::ffi::SQLITE_BUSY => Some("database busy"),
            libsql::ffi::SQLITE_LOCKED => Some("database locked"),
            _ => None,
        },
        libsql::Error::RemoteSqliteFailure(code, _, _) => match code & 0xff {
            libsql::ffi::SQLITE_BUSY => Some("database busy"),
            libsql::ffi::SQLITE_LOCKED => Some("database locked"),
            _ => None,
        },
        _ => None,
    }
}

/// Classify a libSQL statement error, keeping a lock cause typed.
///
/// Anything that is not lock contention keeps the existing `SearchFailed`
/// shape, so only the previously-invisible lock class changes.
fn statement_error(context: &str, error: libsql::Error) -> WorkspaceError {
    match libsql_lock_cause(&error) {
        Some(reason) => WorkspaceError::DatabaseLocked {
            reason: reason.to_string(),
        },
        None => WorkspaceError::SearchFailed {
            reason: format!("{context}: {error}"),
        },
    }
}

/// The chunk-projection arm of [`statement_error`]: a lock cause still wins
/// over the `ChunkingFailed` catch-all.
fn chunk_statement_error(context: &str, error: libsql::Error) -> WorkspaceError {
    match statement_error(context, error) {
        WorkspaceError::SearchFailed { reason } => WorkspaceError::ChunkingFailed { reason },
        typed => typed,
    }
}

/// Resolve the embedding dimension from environment variables.
///
/// Reads `EMBEDDING_ENABLED`, `EMBEDDING_DIMENSION`, and `EMBEDDING_MODEL`
/// from env vars. Returns `None` if embeddings are disabled.
///
/// Note: this only reads env vars, not persisted `Settings`, because it runs
/// during `run_migrations()` before the full config stack is available. Users
/// who configure embeddings via the settings UI must also set
/// `EMBEDDING_ENABLED=true` in their environment for the vector index to be
/// created. The model→dimension mapping is shared with `EmbeddingsConfig` via
/// `default_dimension_for_model()`.
pub(crate) fn resolve_embedding_dimension() -> Option<usize> {
    let enabled = std::env::var("EMBEDDING_ENABLED")
        .map(|v| v.eq_ignore_ascii_case("true") || v == "1")
        .unwrap_or(false);

    if !enabled {
        tracing::debug!("Vector index setup skipped (EMBEDDING_ENABLED not set in env)");
        return None;
    }

    if let Ok(dim_str) = std::env::var("EMBEDDING_DIMENSION")
        && let Ok(dim) = dim_str.parse::<usize>()
        && dim > 0
    {
        return Some(dim);
    }

    let model =
        std::env::var("EMBEDDING_MODEL").unwrap_or_else(|_| "text-embedding-3-small".to_string());

    Some(crate::config::embeddings::default_dimension_for_model(
        &model,
    ))
}

impl LibSqlBackend {
    /// Ensure the `libsql_vector_idx` on `memory_chunks.embedding` matches the
    /// configured embedding dimension.
    ///
    /// The V9 migration dropped the vector index (and changed `F32_BLOB(1536)`
    /// to `BLOB`) to support flexible dimensions. This method restores a
    /// properly-typed `F32_BLOB(N)` column and creates the vector index.
    ///
    /// Tracks the active dimension in `_migrations` version `0` — a reserved
    /// metadata row where `name` stores the dimension as a string. Version 0
    /// is never used by incremental migrations (which start at 9), so there
    /// is no collision. If the stored dimension matches, this is a no-op.
    ///
    /// **Precondition:** `run_migrations()` must have been called first so that
    /// the `_migrations` table exists. This is guaranteed when called from
    /// `Database::run_migrations()`, but callers using this directly must
    /// ensure migrations have run.
    pub async fn ensure_vector_index(&self, dimension: usize) -> Result<(), DatabaseError> {
        if dimension == 0 || dimension > 65536 {
            return Err(DatabaseError::Migration(format!(
                "ensure_vector_index: dimension {dimension} out of valid range (1..=65536)"
            )));
        }

        let conn = self.connect().await?;

        // Check current dimension from _migrations version=0 (reserved metadata row).
        // The block scope ensures `rows` is dropped before `conn.transaction()` —
        // holding a result set open would cause "database table is locked" errors.
        let current_dim = {
            let mut rows = conn
                .query("SELECT name FROM _migrations WHERE version = 0", ())
                .await
                .map_err(|e| {
                    DatabaseError::Migration(format!("Failed to check vector index metadata: {e}"))
                })?;

            rows.next().await.ok().flatten().and_then(|row| {
                row.get::<String>(0)
                    .ok()
                    .and_then(|s| s.parse::<usize>().ok())
            })
        };

        if current_dim == Some(dimension) {
            tracing::debug!(
                dimension,
                "Vector index already matches configured dimension"
            );
            return Ok(());
        }

        tracing::info!(
            old_dimension = ?current_dim,
            new_dimension = dimension,
            "Rebuilding memory_chunks table for vector index"
        );

        let tx = conn.transaction().await.map_err(|e| {
            DatabaseError::Migration(format!(
                "ensure_vector_index: failed to start transaction: {e}"
            ))
        })?;

        // 1. Drop FTS triggers that reference the old table
        tx.execute_batch(
            "DROP TRIGGER IF EXISTS memory_chunks_fts_insert;
             DROP TRIGGER IF EXISTS memory_chunks_fts_delete;
             DROP TRIGGER IF EXISTS memory_chunks_fts_update;",
        )
        .await
        .map_err(|e| DatabaseError::Migration(format!("Failed to drop FTS triggers: {e}")))?;

        // 2. Drop old vector index
        tx.execute_batch("DROP INDEX IF EXISTS idx_memory_chunks_embedding;")
            .await
            .map_err(|e| {
                DatabaseError::Migration(format!("Failed to drop old vector index: {e}"))
            })?;

        // 3. Drop stale temp table (if a previous attempt crashed) and create fresh
        tx.execute_batch("DROP TABLE IF EXISTS memory_chunks_new;")
            .await
            .map_err(|e| {
                DatabaseError::Migration(format!("Failed to drop stale memory_chunks_new: {e}"))
            })?;

        let create_sql = format!(
            "CREATE TABLE memory_chunks_new (
                _rowid INTEGER PRIMARY KEY AUTOINCREMENT,
                id TEXT NOT NULL UNIQUE,
                document_id TEXT NOT NULL REFERENCES memory_documents(id) ON DELETE CASCADE,
                chunk_index INTEGER NOT NULL,
                content TEXT NOT NULL,
                embedding F32_BLOB({dimension}),
                created_at TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ', 'now')),
                UNIQUE (document_id, chunk_index)
            )"
        );
        tx.execute_batch(&create_sql).await.map_err(|e| {
            DatabaseError::Migration(format!(
                "Failed to create memory_chunks_new with F32_BLOB({dimension}): {e}"
            ))
        })?;

        // 4. Copy data — embeddings with wrong byte length get NULLed
        //    (they will be re-embedded on next background pass).
        //    _rowid is explicitly preserved so the FTS5 content table
        //    (memory_chunks_fts, content_rowid='_rowid') stays in sync.
        let expected_bytes = dimension * 4;
        let copy_sql = format!(
            "INSERT INTO memory_chunks_new
                (_rowid, id, document_id, chunk_index, content, embedding, created_at)
             SELECT _rowid, id, document_id, chunk_index, content,
                    CASE WHEN length(embedding) = {expected_bytes} THEN embedding ELSE NULL END,
                    created_at
             FROM memory_chunks"
        );
        tx.execute_batch(&copy_sql).await.map_err(|e| {
            DatabaseError::Migration(format!("Failed to copy data to memory_chunks_new: {e}"))
        })?;

        // 5. Swap tables
        tx.execute_batch(
            "DROP TABLE memory_chunks;
             ALTER TABLE memory_chunks_new RENAME TO memory_chunks;",
        )
        .await
        .map_err(|e| {
            DatabaseError::Migration(format!("Failed to swap memory_chunks tables: {e}"))
        })?;

        // 6. Recreate document index + vector index
        tx.execute_batch(
            "CREATE INDEX IF NOT EXISTS idx_memory_chunks_document ON memory_chunks(document_id);
             CREATE INDEX IF NOT EXISTS idx_memory_chunks_embedding ON memory_chunks(libsql_vector_idx(embedding));",
        )
        .await
        .map_err(|e| {
            DatabaseError::Migration(format!("Failed to create indexes: {e}"))
        })?;

        // 7. Recreate FTS triggers
        tx.execute_batch(
            "CREATE TRIGGER IF NOT EXISTS memory_chunks_fts_insert AFTER INSERT ON memory_chunks BEGIN
                INSERT INTO memory_chunks_fts(rowid, content) VALUES (new._rowid, new.content);
            END;

            CREATE TRIGGER IF NOT EXISTS memory_chunks_fts_delete AFTER DELETE ON memory_chunks BEGIN
                INSERT INTO memory_chunks_fts(memory_chunks_fts, rowid, content)
                    VALUES ('delete', old._rowid, old.content);
            END;

            CREATE TRIGGER IF NOT EXISTS memory_chunks_fts_update AFTER UPDATE ON memory_chunks BEGIN
                INSERT INTO memory_chunks_fts(memory_chunks_fts, rowid, content)
                    VALUES ('delete', old._rowid, old.content);
                INSERT INTO memory_chunks_fts(rowid, content) VALUES (new._rowid, new.content);
            END;",
        )
        .await
        .map_err(|e| {
            DatabaseError::Migration(format!("Failed to recreate FTS triggers: {e}"))
        })?;

        // 8. Upsert dimension into _migrations(version=0)
        tx.execute(
            "INSERT INTO _migrations (version, name) VALUES (0, ?1)
             ON CONFLICT(version) DO UPDATE SET name = ?1,
                applied_at = strftime('%Y-%m-%dT%H:%M:%fZ', 'now')",
            params![dimension.to_string()],
        )
        .await
        .map_err(|e| {
            DatabaseError::Migration(format!("Failed to record vector index dimension: {e}"))
        })?;

        tx.commit().await.map_err(|e| {
            DatabaseError::Migration(format!("ensure_vector_index: commit failed: {e}"))
        })?;

        tracing::info!(dimension, "Vector index created successfully");
        Ok(())
    }
}

#[async_trait]
impl WorkspaceStore for LibSqlBackend {
    async fn get_document_by_path(
        &self,
        user_id: &str,
        agent_id: Option<Uuid>,
        path: &str,
    ) -> Result<MemoryDocument, WorkspaceError> {
        let conn = self
            .connect()
            .await
            .map_err(|e| WorkspaceError::SearchFailed {
                reason: e.to_string(),
            })?;
        let agent_id_str = agent_id.map(|id| id.to_string());
        let mut rows = conn
            .query(
                r#"
                SELECT id, user_id, agent_id, path, content,
                       created_at, updated_at, metadata
                FROM memory_documents
                WHERE user_id = ?1 AND agent_id IS ?2 AND path = ?3
                "#,
                params![user_id, agent_id_str.as_deref(), path],
            )
            .await
            .map_err(|e| WorkspaceError::SearchFailed {
                reason: format!("Query failed: {}", e),
            })?;

        match rows
            .next()
            .await
            .map_err(|e| WorkspaceError::SearchFailed {
                reason: format!("Query failed: {}", e),
            })? {
            Some(row) => Ok(row_to_memory_document(&row)),
            None => Err(WorkspaceError::DocumentNotFound {
                doc_type: path.to_string(),
                user_id: user_id.to_string(),
            }),
        }
    }

    async fn get_document_by_id(&self, id: Uuid) -> Result<MemoryDocument, WorkspaceError> {
        let conn = self
            .connect()
            .await
            .map_err(|e| WorkspaceError::SearchFailed {
                reason: e.to_string(),
            })?;
        let mut rows = conn
            .query(
                r#"
                SELECT id, user_id, agent_id, path, content,
                       created_at, updated_at, metadata
                FROM memory_documents WHERE id = ?1
                "#,
                params![id.to_string()],
            )
            .await
            .map_err(|e| WorkspaceError::SearchFailed {
                reason: format!("Query failed: {}", e),
            })?;

        match rows
            .next()
            .await
            .map_err(|e| WorkspaceError::SearchFailed {
                reason: format!("Query failed: {}", e),
            })? {
            Some(row) => Ok(row_to_memory_document(&row)),
            None => Err(WorkspaceError::DocumentNotFound {
                doc_type: "unknown".to_string(),
                user_id: "unknown".to_string(),
            }),
        }
    }

    async fn get_or_create_document_by_path(
        &self,
        user_id: &str,
        agent_id: Option<Uuid>,
        path: &str,
    ) -> Result<MemoryDocument, WorkspaceError> {
        let conn = self
            .connect()
            .await
            .map_err(|e| WorkspaceError::SearchFailed {
                reason: e.to_string(),
            })?;
        let id = Uuid::new_v4();
        let agent_id_str = agent_id.map(|id| id.to_string());

        // Single transaction: insert-if-absent then select. Uses one
        // connection and is immune to TOCTOU races between concurrent writers.
        let tx = conn
            .transaction()
            .await
            .map_err(|e| statement_error("Failed to start transaction", e))?;

        // Use the expression index (user_id, COALESCE(agent_id, ''), path)
        // as the conflict target because the column-list form does not match
        // when agent_id is NULL (SQLite treats NULLs as distinct).
        tx.execute(
            r#"
            INSERT INTO memory_documents (id, user_id, agent_id, path, content, metadata)
            VALUES (?1, ?2, ?3, ?4, '', '{}')
            ON CONFLICT (user_id, COALESCE(agent_id, ''), path) DO NOTHING
            "#,
            params![id.to_string(), user_id, agent_id_str.as_deref(), path],
        )
        .await
        .map_err(|e| statement_error("Insert failed", e))?;

        let mut rows = tx
            .query(
                r#"
                SELECT id, user_id, agent_id, path, content,
                       created_at, updated_at, metadata
                FROM memory_documents
                WHERE user_id = ?1 AND agent_id IS ?2 AND path = ?3
                "#,
                params![user_id, agent_id_str.as_deref(), path],
            )
            .await
            .map_err(|e| statement_error("Query failed", e))?;

        let doc = match rows
            .next()
            .await
            .map_err(|e| statement_error("Row fetch failed", e))?
        {
            Some(row) => row_to_memory_document(&row),
            None => {
                return Err(WorkspaceError::DocumentNotFound {
                    doc_type: path.to_string(),
                    user_id: user_id.to_string(),
                });
            }
        };
        drop(rows);

        tx.commit()
            .await
            .map_err(|e| statement_error("Commit failed", e))?;

        Ok(doc)
    }

    async fn update_document(&self, id: Uuid, content: &str) -> Result<(), WorkspaceError> {
        let conn = self
            .connect()
            .await
            .map_err(|e| WorkspaceError::SearchFailed {
                reason: e.to_string(),
            })?;
        let now = fmt_ts(&Utc::now());
        conn.execute(
            // Content-only update: mark the chunk projection stale so the
            // repair sweep re-chunks even if the follow-up reindex never runs.
            "UPDATE memory_documents SET content = ?2, updated_at = ?3, indexed_at = NULL WHERE id = ?1",
            params![id.to_string(), content, now],
        )
        .await
        .map_err(|e| statement_error("Update failed", e))?;
        Ok(())
    }

    async fn append_document(
        &self,
        id: Uuid,
        content: &str,
        separator: &str,
    ) -> Result<String, WorkspaceError> {
        let conn = self
            .connect()
            .await
            .map_err(|e| WorkspaceError::SearchFailed {
                reason: e.to_string(),
            })?;
        let now = fmt_ts(&Utc::now());

        let tx = conn
            .transaction()
            .await
            .map_err(|e| statement_error("Failed to start transaction", e))?;

        tx.execute(
            r#"
            UPDATE memory_documents
            SET content = CASE WHEN content = '' THEN ?2
                          ELSE content || ?3 || ?2 END,
                updated_at = ?4,
                indexed_at = NULL
            WHERE id = ?1
            "#,
            params![id.to_string(), content, separator, now],
        )
        .await
        .map_err(|e| statement_error("Append failed", e))?;

        let mut rows = tx
            .query(
                "SELECT content FROM memory_documents WHERE id = ?1",
                params![id.to_string()],
            )
            .await
            .map_err(|e| statement_error("Read-back failed", e))?;

        let new_content: String = match rows
            .next()
            .await
            .map_err(|e| statement_error("Row fetch failed", e))?
        {
            Some(row) => row
                .get::<String>(0)
                .map_err(|e| statement_error("Column read failed", e))?,
            None => {
                return Err(WorkspaceError::DocumentNotFound {
                    doc_type: "unknown".to_string(),
                    user_id: "unknown".to_string(),
                });
            }
        };
        drop(rows);

        tx.commit()
            .await
            .map_err(|e| statement_error("Commit failed", e))?;

        Ok(new_content)
    }

    async fn delete_document_by_path(
        &self,
        user_id: &str,
        agent_id: Option<Uuid>,
        path: &str,
    ) -> Result<(), WorkspaceError> {
        // Chunk delete and document-row delete run in ONE transaction on ONE
        // connection: a crash mid-delete must not strand chunkless content
        // rows (feeds the "0-byte index" symptom) or orphan chunk rows
        // (feeds ghost rows). WI#132 hardening items 2/3.
        let conn = self
            .connect()
            .await
            .map_err(|e| WorkspaceError::SearchFailed {
                reason: e.to_string(),
            })?;
        let tx = conn
            .transaction()
            .await
            .map_err(|e| WorkspaceError::SearchFailed {
                reason: format!("Failed to start transaction: {e}"),
            })?;

        // Resolve the document id INSIDE the transaction: a lookup on a
        // separate connection could race a concurrent delete, making both
        // DELETEs below no-ops while this call still reports success for a
        // document that no longer exists (MR !899 review finding).
        let agent_id_str = agent_id.map(|id| id.to_string());
        let doc_id = {
            let mut rows = tx
                .query(
                    "SELECT id FROM memory_documents WHERE user_id = ?1 AND agent_id IS ?2 AND path = ?3",
                    params![user_id, agent_id_str.as_deref(), path],
                )
                .await
                .map_err(|e| WorkspaceError::SearchFailed {
                    reason: format!("Document lookup failed: {e}"),
                })?;
            match rows
                .next()
                .await
                .map_err(|e| WorkspaceError::SearchFailed {
                    reason: format!("Document lookup failed: {e}"),
                })? {
                Some(row) => {
                    get_text(&row, 0)
                        .parse::<Uuid>()
                        .map_err(|e| WorkspaceError::SearchFailed {
                            reason: format!("Malformed document id in memory_documents: {e}"),
                        })?
                }
                None => {
                    return Err(WorkspaceError::DocumentNotFound {
                        doc_type: path.to_string(),
                        user_id: user_id.to_string(),
                    });
                }
            }
        };

        tx.execute(
            "DELETE FROM memory_chunks WHERE document_id = ?1",
            params![doc_id.to_string()],
        )
        .await
        .map_err(|e| WorkspaceError::SearchFailed {
            reason: format!("Delete chunks failed: {e}"),
        })?;

        tx.execute(
            "DELETE FROM memory_documents WHERE user_id = ?1 AND agent_id IS ?2 AND path = ?3",
            params![user_id, agent_id_str.as_deref(), path],
        )
        .await
        .map_err(|e| WorkspaceError::SearchFailed {
            reason: format!("Delete failed: {}", e),
        })?;

        tx.commit()
            .await
            .map_err(|e| WorkspaceError::SearchFailed {
                reason: format!("Commit failed: {}", e),
            })?;

        Ok(())
    }

    async fn list_directory(
        &self,
        user_id: &str,
        agent_id: Option<Uuid>,
        directory: &str,
    ) -> Result<Vec<WorkspaceEntry>, WorkspaceError> {
        let conn = self
            .connect()
            .await
            .map_err(|e| WorkspaceError::SearchFailed {
                reason: e.to_string(),
            })?;
        let dir = if !directory.is_empty() && !directory.ends_with('/') {
            format!("{}/", directory)
        } else {
            directory.to_string()
        };

        let agent_id_str = agent_id.map(|id| id.to_string());
        let pattern = if dir.is_empty() {
            "%".to_string()
        } else {
            format!("{}%", dir)
        };

        let mut rows = conn
            .query(
                r#"
                SELECT path, updated_at, substr(content, 1, 200) as content_preview
                FROM memory_documents
                WHERE user_id = ?1 AND agent_id IS ?2
                  AND (?3 = '%' OR path LIKE ?3)
                ORDER BY path
                "#,
                params![user_id, agent_id_str.as_deref(), pattern],
            )
            .await
            .map_err(|e| WorkspaceError::SearchFailed {
                reason: format!("List directory failed: {}", e),
            })?;

        let mut entries_map: HashMap<String, WorkspaceEntry> = HashMap::new();

        while let Some(row) = rows
            .next()
            .await
            .map_err(|e| WorkspaceError::SearchFailed {
                reason: format!("Query failed: {}", e),
            })?
        {
            let full_path = get_text(&row, 0);
            let updated_at = get_opt_ts(&row, 1);
            let content_preview = get_opt_text(&row, 2);

            let relative = if dir.is_empty() {
                &full_path
            } else if let Some(stripped) = full_path.strip_prefix(&dir) {
                stripped
            } else {
                continue;
            };

            let child_name = if let Some(slash_pos) = relative.find('/') {
                &relative[..slash_pos]
            } else {
                relative
            };

            if child_name.is_empty() {
                continue;
            }

            let is_dir = relative.contains('/');
            let entry_path = if dir.is_empty() {
                child_name.to_string()
            } else {
                format!("{}{}", dir, child_name)
            };

            entries_map
                .entry(child_name.to_string())
                .and_modify(|e| {
                    if is_dir {
                        e.is_directory = true;
                        e.content_preview = None;
                    }
                    if let (Some(existing), Some(new)) = (&e.updated_at, &updated_at)
                        && new > existing
                    {
                        e.updated_at = Some(*new);
                    }
                })
                .or_insert(WorkspaceEntry {
                    path: entry_path,
                    is_directory: is_dir,
                    updated_at,
                    content_preview: if is_dir { None } else { content_preview },
                });
        }

        let mut entries: Vec<WorkspaceEntry> = entries_map.into_values().collect();
        entries.sort_by(|a, b| a.path.cmp(&b.path));
        Ok(entries)
    }

    async fn list_files_limited(
        &self,
        user_id: &str,
        agent_id: Option<Uuid>,
        directory: &str,
        suffix: &str,
        limit: usize,
    ) -> Result<Vec<WorkspaceEntry>, WorkspaceError> {
        let conn = self
            .connect()
            .await
            .map_err(|e| WorkspaceError::SearchFailed {
                reason: e.to_string(),
            })?;
        let agent_id = agent_id.map(|id| id.to_string());
        let directory = directory.trim_end_matches('/');
        let prefix = if directory.is_empty() {
            String::new()
        } else {
            format!("{directory}/")
        };
        let limit = i64::try_from(limit).unwrap_or(i64::MAX);
        let mut rows = conn
            .query(
                r#"
                SELECT path, updated_at, substr(content, 1, 200) AS content_preview
                FROM memory_documents
                WHERE user_id = ?1 AND agent_id IS ?2
                  AND (?3 = '' OR substr(path, 1, length(?3)) = ?3)
                  AND instr(substr(path, length(?3) + 1), '/') = 0
                  AND (?4 = '' OR lower(substr(path, -length(?4))) = lower(?4))
                ORDER BY path
                LIMIT ?5
                "#,
                params![user_id, agent_id.as_deref(), prefix, suffix, limit],
            )
            .await
            .map_err(|e| WorkspaceError::SearchFailed {
                reason: format!("Limited file listing failed: {e}"),
            })?;

        let mut entries = Vec::new();
        while let Some(row) = rows
            .next()
            .await
            .map_err(|e| WorkspaceError::SearchFailed {
                reason: format!("Limited file listing query failed: {e}"),
            })?
        {
            entries.push(WorkspaceEntry {
                path: get_text(&row, 0),
                is_directory: false,
                updated_at: get_opt_ts(&row, 1),
                content_preview: get_opt_text(&row, 2),
            });
        }
        Ok(entries)
    }

    async fn get_files_limited(
        &self,
        user_id: &str,
        agent_id: Option<Uuid>,
        directory: &str,
        suffix: &str,
        limit: usize,
        max_file_bytes: usize,
    ) -> Result<Vec<WorkspaceFileContent>, WorkspaceError> {
        let conn = self
            .connect()
            .await
            .map_err(|e| WorkspaceError::SearchFailed {
                reason: e.to_string(),
            })?;
        let agent_id = agent_id.map(|id| id.to_string());
        let directory = directory.trim_end_matches('/');
        let prefix = if directory.is_empty() {
            String::new()
        } else {
            format!("{directory}/")
        };
        let limit = i64::try_from(limit).unwrap_or(i64::MAX);
        let max_file_bytes = i64::try_from(max_file_bytes).unwrap_or(i64::MAX);
        let mut rows = conn
            .query(
                r#"
                WITH limited AS (
                SELECT path, content, updated_at
                FROM memory_documents
                WHERE user_id = ?1 AND agent_id IS ?2
                  AND (?3 = '' OR substr(path, 1, length(?3)) = ?3)
                  AND instr(substr(path, length(?3) + 1), '/') = 0
                  AND (?4 = '' OR lower(substr(path, -length(?4))) = lower(?4))
                ORDER BY path
                LIMIT ?5
                )
                SELECT path, content, updated_at
                FROM limited
                WHERE length(CAST(content AS BLOB)) <= ?6
                ORDER BY path
                "#,
                params![
                    user_id,
                    agent_id.as_deref(),
                    prefix,
                    suffix,
                    limit,
                    max_file_bytes
                ],
            )
            .await
            .map_err(|e| WorkspaceError::SearchFailed {
                reason: format!("Bounded file fetch failed: {e}"),
            })?;

        let mut documents = Vec::new();
        while let Some(row) = rows
            .next()
            .await
            .map_err(|e| WorkspaceError::SearchFailed {
                reason: format!("Bounded file fetch query failed: {e}"),
            })?
        {
            documents.push(WorkspaceFileContent {
                path: get_text(&row, 0),
                content: get_text(&row, 1),
                updated_at: get_ts(&row, 2),
            });
        }
        Ok(documents)
    }

    async fn list_all_paths(
        &self,
        user_id: &str,
        agent_id: Option<Uuid>,
    ) -> Result<Vec<String>, WorkspaceError> {
        let conn = self
            .connect()
            .await
            .map_err(|e| WorkspaceError::SearchFailed {
                reason: e.to_string(),
            })?;
        let agent_id_str = agent_id.map(|id| id.to_string());
        let mut rows = conn
            .query(
                "SELECT path FROM memory_documents WHERE user_id = ?1 AND agent_id IS ?2 ORDER BY path",
                params![user_id, agent_id_str.as_deref()],
            )
            .await
            .map_err(|e| WorkspaceError::SearchFailed {
                reason: format!("List paths failed: {}", e),
            })?;

        let mut paths = Vec::new();
        while let Some(row) = rows
            .next()
            .await
            .map_err(|e| WorkspaceError::SearchFailed {
                reason: format!("Query failed: {}", e),
            })?
        {
            paths.push(get_text(&row, 0));
        }
        Ok(paths)
    }

    async fn list_documents(
        &self,
        user_id: &str,
        agent_id: Option<Uuid>,
    ) -> Result<Vec<MemoryDocument>, WorkspaceError> {
        let conn = self
            .connect()
            .await
            .map_err(|e| WorkspaceError::SearchFailed {
                reason: e.to_string(),
            })?;
        let agent_id_str = agent_id.map(|id| id.to_string());
        let mut rows = conn
            .query(
                r#"
                SELECT id, user_id, agent_id, path, content,
                       created_at, updated_at, metadata
                FROM memory_documents
                WHERE user_id = ?1 AND agent_id IS ?2
                ORDER BY updated_at DESC
                "#,
                params![user_id, agent_id_str.as_deref()],
            )
            .await
            .map_err(|e| WorkspaceError::SearchFailed {
                reason: format!("Query failed: {}", e),
            })?;

        let mut docs = Vec::new();
        while let Some(row) = rows
            .next()
            .await
            .map_err(|e| WorkspaceError::SearchFailed {
                reason: format!("Query failed: {}", e),
            })?
        {
            docs.push(row_to_memory_document(&row));
        }
        Ok(docs)
    }

    async fn delete_chunks(&self, document_id: Uuid) -> Result<(), WorkspaceError> {
        let conn = self
            .connect()
            .await
            .map_err(|e| WorkspaceError::ChunkingFailed {
                reason: e.to_string(),
            })?;
        conn.execute(
            "DELETE FROM memory_chunks WHERE document_id = ?1",
            params![document_id.to_string()],
        )
        .await
        .map_err(|e| WorkspaceError::ChunkingFailed {
            reason: format!("Delete failed: {}", e),
        })?;
        Ok(())
    }

    async fn insert_chunk(
        &self,
        document_id: Uuid,
        chunk_index: i32,
        content: &str,
        embedding: Option<&[f32]>,
    ) -> Result<Uuid, WorkspaceError> {
        let conn = self
            .connect()
            .await
            .map_err(|e| WorkspaceError::ChunkingFailed {
                reason: e.to_string(),
            })?;
        let id = Uuid::new_v4();
        // Note: embedding dimension is not validated here — the F32_BLOB(N)
        // column type created by ensure_vector_index() enforces byte length at
        // the libSQL level and will reject mismatched dimensions.
        let embedding_blob = embedding.map(|e| {
            let bytes: Vec<u8> = e.iter().flat_map(|f| f.to_le_bytes()).collect();
            bytes
        });

        conn.execute(
            r#"
                INSERT INTO memory_chunks (id, document_id, chunk_index, content, embedding)
                VALUES (?1, ?2, ?3, ?4, ?5)
                "#,
            params![
                id.to_string(),
                document_id.to_string(),
                chunk_index as i64,
                content,
                embedding_blob.map(libsql::Value::Blob),
            ],
        )
        .await
        .map_err(|e| WorkspaceError::ChunkingFailed {
            reason: format!("Insert failed: {}", e),
        })?;
        Ok(id)
    }

    async fn update_document_and_replace_chunks(
        &self,
        id: Uuid,
        content: &str,
        chunks: &[(i32, String, Option<Vec<f32>>)],
    ) -> Result<(), WorkspaceError> {
        let conn = self
            .connect()
            .await
            .map_err(|e| WorkspaceError::SearchFailed {
                reason: e.to_string(),
            })?;
        let now = fmt_ts(&Utc::now());

        let tx = conn
            .transaction()
            .await
            .map_err(|e| statement_error("Failed to start transaction", e))?;

        tx.execute(
            "UPDATE memory_documents SET content = ?2, updated_at = ?3, indexed_at = ?3 WHERE id = ?1",
            params![id.to_string(), content, now],
        )
        .await
        .map_err(|e| statement_error("Update failed", e))?;

        tx.execute(
            "DELETE FROM memory_chunks WHERE document_id = ?1",
            params![id.to_string()],
        )
        .await
        .map_err(|e| chunk_statement_error("Delete chunks failed", e))?;

        for (chunk_index, chunk_content, embedding) in chunks {
            let chunk_id = Uuid::new_v4();
            let embedding_blob = embedding.as_ref().map(|e| {
                let bytes: Vec<u8> = e.iter().flat_map(|f| f.to_le_bytes()).collect();
                bytes
            });

            tx.execute(
                r#"
                INSERT INTO memory_chunks (id, document_id, chunk_index, content, embedding)
                VALUES (?1, ?2, ?3, ?4, ?5)
                "#,
                params![
                    chunk_id.to_string(),
                    id.to_string(),
                    *chunk_index as i64,
                    chunk_content.as_str(),
                    embedding_blob.map(libsql::Value::Blob),
                ],
            )
            .await
            .map_err(|e| chunk_statement_error("Insert chunk failed", e))?;
        }

        tx.commit()
            .await
            .map_err(|e| statement_error("Commit failed", e))?;

        Ok(())
    }

    async fn replace_chunks(
        &self,
        document_id: Uuid,
        chunks: &[(i32, String, Option<Vec<f32>>)],
    ) -> Result<Vec<Uuid>, WorkspaceError> {
        let conn = self
            .connect()
            .await
            .map_err(|e| WorkspaceError::ChunkingFailed {
                reason: e.to_string(),
            })?;

        let tx = conn
            .transaction()
            .await
            .map_err(|e| WorkspaceError::ChunkingFailed {
                reason: format!("Failed to start transaction: {e}"),
            })?;

        tx.execute(
            // Chunk projection rebuilt: stamp the outbox marker in the same
            // transaction so the repair sweep stops tracking this document.
            "UPDATE memory_documents SET indexed_at = ?2 WHERE id = ?1",
            params![document_id.to_string(), fmt_ts(&Utc::now())],
        )
        .await
        .map_err(|e| WorkspaceError::ChunkingFailed {
            reason: format!("Stamp indexed_at failed: {e}"),
        })?;

        tx.execute(
            "DELETE FROM memory_chunks WHERE document_id = ?1",
            params![document_id.to_string()],
        )
        .await
        .map_err(|e| WorkspaceError::ChunkingFailed {
            reason: format!("Delete failed: {e}"),
        })?;

        let mut ids = Vec::with_capacity(chunks.len());
        for (chunk_index, content, embedding) in chunks {
            let id = Uuid::new_v4();
            let embedding_blob = embedding.as_ref().map(|e| {
                let bytes: Vec<u8> = e.iter().flat_map(|f| f.to_le_bytes()).collect();
                bytes
            });

            tx.execute(
                r#"
                INSERT INTO memory_chunks (id, document_id, chunk_index, content, embedding)
                VALUES (?1, ?2, ?3, ?4, ?5)
                "#,
                params![
                    id.to_string(),
                    document_id.to_string(),
                    *chunk_index as i64,
                    content.as_str(),
                    embedding_blob.map(libsql::Value::Blob),
                ],
            )
            .await
            .map_err(|e| WorkspaceError::ChunkingFailed {
                reason: format!("Insert failed: {e}"),
            })?;
            ids.push(id);
        }

        tx.commit()
            .await
            .map_err(|e| WorkspaceError::ChunkingFailed {
                reason: format!("Commit failed: {e}"),
            })?;

        Ok(ids)
    }

    async fn update_chunk_embedding(
        &self,
        chunk_id: Uuid,
        embedding: &[f32],
    ) -> Result<(), WorkspaceError> {
        let conn = self
            .connect()
            .await
            .map_err(|e| WorkspaceError::EmbeddingFailed {
                reason: e.to_string(),
            })?;
        let bytes: Vec<u8> = embedding.iter().flat_map(|f| f.to_le_bytes()).collect();

        conn.execute(
            "UPDATE memory_chunks SET embedding = ?2 WHERE id = ?1",
            params![chunk_id.to_string(), libsql::Value::Blob(bytes)],
        )
        .await
        .map_err(|e| WorkspaceError::EmbeddingFailed {
            reason: format!("Update failed: {}", e),
        })?;
        Ok(())
    }

    async fn get_chunks_without_embeddings(
        &self,
        user_id: &str,
        agent_id: Option<Uuid>,
        limit: usize,
    ) -> Result<Vec<MemoryChunk>, WorkspaceError> {
        let conn = self
            .connect()
            .await
            .map_err(|e| WorkspaceError::SearchFailed {
                reason: e.to_string(),
            })?;
        let agent_id_str = agent_id.map(|id| id.to_string());
        let mut rows = conn
            .query(
                r#"
                SELECT c.id, c.document_id, c.chunk_index, c.content, c.created_at
                FROM memory_chunks c
                JOIN memory_documents d ON d.id = c.document_id
                WHERE d.user_id = ?1 AND d.agent_id IS ?2
                  AND c.embedding IS NULL
                LIMIT ?3
                "#,
                params![user_id, agent_id_str.as_deref(), limit as i64],
            )
            .await
            .map_err(|e| WorkspaceError::SearchFailed {
                reason: format!("Query failed: {}", e),
            })?;

        let mut chunks = Vec::new();
        while let Some(row) = rows
            .next()
            .await
            .map_err(|e| WorkspaceError::SearchFailed {
                reason: format!("Query failed: {}", e),
            })?
        {
            chunks.push(MemoryChunk {
                id: get_text(&row, 0).parse().unwrap_or_default(),
                document_id: get_text(&row, 1).parse().unwrap_or_default(),
                chunk_index: get_i64(&row, 2) as i32,
                content: get_text(&row, 3),
                embedding: None,
                created_at: get_ts(&row, 4),
            });
        }
        Ok(chunks)
    }

    async fn stale_index_page(
        &self,
        user_id: &str,
        agent_id: Option<Uuid>,
        limit: usize,
        scan: crate::db::StaleIndexScan,
    ) -> Result<Vec<Uuid>, WorkspaceError> {
        let (newest, after) = scan.parameters();
        let mut after = after.map(|id| id.to_string());
        let conn = self
            .connect()
            .await
            .map_err(|e| WorkspaceError::SearchFailed {
                reason: e.to_string(),
            })?;
        let agent_id_str = agent_id.map(|id| id.to_string());
        let mut ids = Vec::new();
        // A skipped malformed text ID must not look like the last boot page.
        // Refill from the last raw key, still bounding every query by limit.
        while ids.len() < limit {
            let remaining = limit - ids.len();
            let mut rows = conn
                .query(
                    // WI#1251: an empty replacement is repairable while it still
                    // owns chunks, so `replace_chunks` retires the old searchable
                    // text instead of leaving it behind. Empty documents that
                    // never held chunks stay out of the sweep.
                    r#"
                SELECT d.id
                FROM memory_documents d
                WHERE d.user_id = ?1 AND d.agent_id IS ?2
                  AND d.indexed_at IS NULL
                  AND NOT (d.path = 'engine/.runtime' OR d.path LIKE 'engine/.runtime/%')
                  AND (
                        d.content <> ''
                        OR EXISTS (
                            SELECT 1 FROM memory_chunks c WHERE c.document_id = d.id
                        )
                  )
                  AND (?4 IS NULL OR d.id > ?4)
                ORDER BY CASE WHEN ?5 THEN d.updated_at END DESC, d.id
                LIMIT ?3
                "#,
                    params![
                        user_id,
                        agent_id_str.as_deref(),
                        remaining as i64,
                        after.as_deref(),
                        newest as i64
                    ],
                )
                .await
                .map_err(|e| WorkspaceError::SearchFailed {
                    reason: format!("Stale index query failed: {}", e),
                })?;

            let mut fetched = 0;
            while let Some(row) = rows
                .next()
                .await
                .map_err(|e| WorkspaceError::SearchFailed {
                    reason: format!("Stale index query failed: {}", e),
                })?
            {
                // Loud skip: a malformed id must not silently map to Uuid::nil
                // (reindex would then fail per-pass forever while the doc stays
                // stranded). Skip + warn so the sweep keeps healing the rest
                // (MR !899 review finding).
                let raw = get_text(&row, 0);
                fetched += 1;
                match raw.parse::<Uuid>() {
                    Ok(id) => ids.push(id),
                    Err(e) => {
                        tracing::warn!(
                            error = %e,
                            "list_stale_index_documents: skipping document with malformed id"
                        );
                    }
                }
                after = Some(raw);
            }
            if newest || fetched < remaining {
                break;
            }
        }
        Ok(ids)
    }

    async fn purge_chunks_for_path_pattern(
        &self,
        user_id: &str,
        agent_id: Option<Uuid>,
        path_pattern: &str,
    ) -> Result<u64, WorkspaceError> {
        let conn = self
            .connect()
            .await
            .map_err(|e| WorkspaceError::SearchFailed {
                reason: e.to_string(),
            })?;
        let agent_id_str = agent_id.map(|id| id.to_string());
        conn.execute(
            r#"
            DELETE FROM memory_chunks
            WHERE document_id IN (
                SELECT id FROM memory_documents
                WHERE user_id = ?1 AND agent_id IS ?2 AND path LIKE ?3
            )
            "#,
            params![user_id, agent_id_str.as_deref(), path_pattern],
        )
        .await
        .map_err(|e| WorkspaceError::SearchFailed {
            reason: format!("Purge chunks for path pattern failed: {e}"),
        })
    }

    async fn hybrid_search(
        &self,
        user_id: &str,
        agent_id: Option<Uuid>,
        query: &str,
        embedding: Option<&[f32]>,
        config: &SearchConfig,
    ) -> Result<Vec<SearchResult>, WorkspaceError> {
        let conn = self
            .connect()
            .await
            .map_err(|e| WorkspaceError::SearchFailed {
                reason: e.to_string(),
            })?;
        let agent_id_str = agent_id.map(|id| id.to_string());
        let pre_limit = config.pre_fusion_limit as i64;

        let fts_results = if config.use_fts {
            let mut rows = conn
                .query(
                    r#"
                    SELECT c.id, c.document_id, d.path, c.content
                    FROM memory_chunks_fts fts
                    JOIN memory_chunks c ON c._rowid = fts.rowid
                    JOIN memory_documents d ON d.id = c.document_id
                    WHERE d.user_id = ?1 AND d.agent_id IS ?2
                      AND memory_chunks_fts MATCH ?3
                    ORDER BY rank
                    LIMIT ?4
                    "#,
                    params![user_id, agent_id_str.as_deref(), query, pre_limit],
                )
                .await
                .map_err(|e| WorkspaceError::SearchFailed {
                    reason: format!("FTS query failed: {}", e),
                })?;

            let mut results = Vec::new();
            while let Some(row) = rows
                .next()
                .await
                .map_err(|e| WorkspaceError::SearchFailed {
                    reason: format!("FTS row fetch failed: {}", e),
                })?
            {
                results.push(RankedResult {
                    chunk_id: get_text(&row, 0).parse().unwrap_or_default(),
                    document_id: get_text(&row, 1).parse().unwrap_or_default(),
                    document_path: get_text(&row, 2),
                    content: get_text(&row, 3),
                    rank: results.len() as u32 + 1,
                });
            }
            results
        } else {
            Vec::new()
        };

        let vector_results = if let (true, Some(emb)) = (config.use_vector, embedding) {
            let vector_json = format!(
                "[{}]",
                emb.iter()
                    .map(|f| f.to_string())
                    .collect::<Vec<_>>()
                    .join(",")
            );

            // vector_top_k requires a libsql_vector_idx index created by
            // ensure_vector_index(). If the index is missing (embeddings not
            // configured or dimension mismatch), fall back to FTS-only.
            match conn
                .query(
                    r#"
                    SELECT c.id, c.document_id, d.path, c.content
                    FROM vector_top_k('idx_memory_chunks_embedding', vector(?1), ?2) AS top_k
                    JOIN memory_chunks c ON c._rowid = top_k.id
                    JOIN memory_documents d ON d.id = c.document_id
                    WHERE d.user_id = ?3 AND d.agent_id IS ?4
                    "#,
                    params![vector_json, pre_limit, user_id, agent_id_str.as_deref()],
                )
                .await
            {
                Ok(mut rows) => {
                    let mut results = Vec::new();
                    while let Some(row) =
                        rows.next()
                            .await
                            .map_err(|e| WorkspaceError::SearchFailed {
                                reason: format!("Vector row fetch failed: {}", e),
                            })?
                    {
                        results.push(RankedResult {
                            chunk_id: get_text(&row, 0).parse().unwrap_or_default(),
                            document_id: get_text(&row, 1).parse().unwrap_or_default(),
                            document_path: get_text(&row, 2),
                            content: get_text(&row, 3),
                            rank: results.len() as u32 + 1,
                        });
                    }
                    results
                }
                Err(e) => {
                    tracing::warn!(
                        "Vector index query failed (ensure_vector_index may not have run \
                         or dimension mismatch), falling back to FTS-only: {e}"
                    );
                    Vec::new()
                }
            }
        } else {
            Vec::new()
        };

        if embedding.is_some() && !config.use_vector {
            tracing::warn!(
                "Embedding provided but vector search is disabled in config; using FTS-only results"
            );
        }

        Ok(fuse_results(fts_results, vector_results, config))
    }

    // ==================== Metadata ====================

    async fn update_document_metadata(
        &self,
        id: Uuid,
        metadata: &serde_json::Value,
    ) -> Result<(), WorkspaceError> {
        let conn = self
            .connect()
            .await
            .map_err(|e| WorkspaceError::SearchFailed {
                reason: e.to_string(),
            })?;
        let now = fmt_ts(&Utc::now());
        let meta_str =
            serde_json::to_string(metadata).map_err(|e| WorkspaceError::SearchFailed {
                reason: format!("Failed to serialize metadata: {e}"),
            })?;
        conn.execute(
            "UPDATE memory_documents SET metadata = ?2, updated_at = ?3 WHERE id = ?1",
            params![id.to_string(), meta_str, now],
        )
        .await
        .map_err(|e| WorkspaceError::SearchFailed {
            reason: format!("Failed to update metadata: {e}"),
        })?;
        Ok(())
    }

    async fn find_config_documents(
        &self,
        user_id: &str,
        agent_id: Option<Uuid>,
    ) -> Result<Vec<MemoryDocument>, WorkspaceError> {
        let conn = self
            .connect()
            .await
            .map_err(|e| WorkspaceError::SearchFailed {
                reason: e.to_string(),
            })?;
        let agent_str = agent_id.map(|a| a.to_string());
        let mut rows = conn
            .query(
                r#"
                SELECT id, user_id, agent_id, path, content,
                       created_at, updated_at, metadata
                FROM memory_documents
                WHERE user_id = ?1 AND agent_id IS ?2
                  AND (path LIKE '%/.config' OR path = '.config')
                ORDER BY path
                "#,
                params![user_id, agent_str],
            )
            .await
            .map_err(|e| WorkspaceError::SearchFailed {
                reason: format!("Failed to find config documents: {e}"),
            })?;

        let mut docs = Vec::new();
        while let Some(row) = rows
            .next()
            .await
            .map_err(|e| WorkspaceError::SearchFailed {
                reason: format!("Failed to read config document row: {e}"),
            })?
        {
            docs.push(row_to_memory_document(&row));
        }
        Ok(docs)
    }

    // ==================== Study-Notes knowledge store ====================

    async fn knowledge_search(
        &self,
        user_ids: &[String],
        agent_id: Option<Uuid>,
        query: &str,
        filter: &crate::workspace::KnowledgeFilter,
        limit: usize,
    ) -> Result<Vec<crate::workspace::KnowledgeSearchHit>, WorkspaceError> {
        let conn = self
            .connect()
            .await
            .map_err(|e| WorkspaceError::SearchFailed {
                reason: e.to_string(),
            })?;
        let agent_str = agent_id.map(|a| a.to_string());
        let status = filter.status.map(|s| s.as_str());
        let mut hits: Vec<crate::workspace::KnowledgeSearchHit> = Vec::new();
        for scope in user_ids {
            let mut rows = conn
                .query(
                    r#"
                    SELECT d.user_id, d.path, d.metadata, c.content
                    FROM memory_chunks_fts fts
                    JOIN memory_chunks c ON c._rowid = fts.rowid
                    JOIN memory_documents d ON d.id = c.document_id
                    WHERE d.user_id = ?1 AND d.agent_id IS ?2
                      AND memory_chunks_fts MATCH ?3
                      AND d.path LIKE 'study-notes/%'
                      AND json_extract(d.metadata, '$.provenance') = 'study-note'
                      AND (?4 IS NULL OR json_extract(d.metadata, '$.topic') = ?4)
                      AND (?5 IS NULL OR json_extract(d.metadata, '$.agent') = ?5)
                      AND (?6 IS NULL OR json_extract(d.metadata, '$.status') = ?6)
                    ORDER BY rank
                    LIMIT ?7
                    "#,
                    params![
                        scope.as_str(),
                        agent_str.as_deref(),
                        query,
                        filter.topic.as_deref(),
                        filter.agent.as_deref(),
                        status,
                        limit as i64
                    ],
                )
                .await
                .map_err(|e| WorkspaceError::SearchFailed {
                    reason: format!("Knowledge FTS query failed: {e}"),
                })?;
            while let Some(row) = rows
                .next()
                .await
                .map_err(|e| WorkspaceError::SearchFailed {
                    reason: format!("Knowledge FTS row fetch failed: {e}"),
                })?
            {
                let metadata = get_json(&row, 2);
                let Some(meta) = crate::workspace::KnowledgeNoteMeta::from_metadata_json(&metadata)
                else {
                    continue;
                };
                // Canonical-store semantics: every listed tag must be present.
                if !filter.tags.is_empty() && !filter.tags.iter().all(|t| meta.tags.contains(t)) {
                    continue;
                }
                // Notes without a recorded confidence are excluded while a
                // minimum confidence filter is set.
                if filter
                    .min_confidence
                    .is_some_and(|min| meta.confidence.is_none_or(|c| c < min))
                {
                    continue;
                }
                hits.push(crate::workspace::KnowledgeSearchHit {
                    scope: get_text(&row, 0),
                    path: get_text(&row, 1),
                    snippet: get_text(&row, 3),
                    rank: 0.0,
                    meta,
                });
            }
        }
        // Keep the best (first) chunk per note. FTS5 rank values are not
        // comparable across scopes, so assign descending ordinal ranks.
        let mut seen = std::collections::HashSet::new();
        hits.retain(|h| seen.insert((h.scope.clone(), h.path.clone())));
        hits.truncate(limit);
        let total = hits.len() as f32;
        for (i, hit) in hits.iter_mut().enumerate() {
            hit.rank = total - i as f32;
        }
        Ok(hits)
    }

    async fn knowledge_topic_versions(
        &self,
        user_ids: &[String],
        agent_id: Option<Uuid>,
        topic: &str,
    ) -> Result<Vec<MemoryDocument>, WorkspaceError> {
        let conn = self
            .connect()
            .await
            .map_err(|e| WorkspaceError::SearchFailed {
                reason: e.to_string(),
            })?;
        let agent_str = agent_id.map(|a| a.to_string());
        let mut docs = Vec::new();
        for scope in user_ids {
            let mut rows = conn
                .query(
                    r#"
                    SELECT id, user_id, agent_id, path, content,
                           created_at, updated_at, metadata
                    FROM memory_documents
                    WHERE user_id = ?1 AND agent_id IS ?2
                      AND json_extract(metadata, '$.provenance') = 'study-note'
                      AND json_extract(metadata, '$.topic') = ?3
                    ORDER BY updated_at DESC
                    LIMIT 64
                    "#,
                    params![scope.as_str(), agent_str.as_deref(), topic],
                )
                .await
                .map_err(|e| WorkspaceError::SearchFailed {
                    reason: format!("Knowledge topic query failed: {e}"),
                })?;
            while let Some(row) = rows
                .next()
                .await
                .map_err(|e| WorkspaceError::SearchFailed {
                    reason: format!("Knowledge topic row fetch failed: {e}"),
                })?
            {
                docs.push(row_to_memory_document(&row));
            }
        }
        docs.sort_by_key(|b| std::cmp::Reverse(b.updated_at));
        docs.truncate(64);
        Ok(docs)
    }

    async fn knowledge_list_notes(
        &self,
        user_ids: &[String],
        agent_id: Option<Uuid>,
        limit: usize,
        before: Option<(&DateTime<Utc>, &str, &str)>,
    ) -> Result<Vec<crate::workspace::KnowledgeNoteRow>, WorkspaceError> {
        let conn = self
            .connect()
            .await
            .map_err(|e| WorkspaceError::SearchFailed {
                reason: e.to_string(),
            })?;
        let agent_str = agent_id.map(|a| a.to_string());
        let mut notes = Vec::new();
        for scope in user_ids {
            let mut rows = conn
                .query(
                    r#"
                    SELECT user_id, path, metadata, updated_at
                    FROM memory_documents
                    WHERE user_id = ?1 AND agent_id IS ?2
                      AND json_extract(metadata, '$.provenance') = 'study-note'
                      AND (?4 IS NULL OR (updated_at < ?4
                           OR (updated_at = ?4 AND (path < ?5
                               OR (path = ?5 AND user_id < ?6)))))
                    ORDER BY updated_at DESC, path DESC, user_id DESC
                    LIMIT ?3
                    "#,
                    params![
                        scope.as_str(),
                        agent_str.as_deref(),
                        limit as i64,
                        before.map(|(ts, _, _)| fmt_ts(ts)),
                        before.map(|(_, path, _)| path),
                        before.map(|(_, _, scope)| scope),
                    ],
                )
                .await
                .map_err(|e| WorkspaceError::SearchFailed {
                    reason: format!("Knowledge list query failed: {e}"),
                })?;
            while let Some(row) = rows
                .next()
                .await
                .map_err(|e| WorkspaceError::SearchFailed {
                    reason: format!("Knowledge list row fetch failed: {e}"),
                })?
            {
                let metadata = get_json(&row, 2);
                let Some(meta) = crate::workspace::KnowledgeNoteMeta::from_metadata_json(&metadata)
                else {
                    continue;
                };
                notes.push(crate::workspace::KnowledgeNoteRow {
                    scope: get_text(&row, 0),
                    path: get_text(&row, 1),
                    updated_at: get_ts(&row, 3),
                    meta,
                });
            }
        }
        notes.sort_by(|a, b| {
            b.updated_at
                .cmp(&a.updated_at)
                .then_with(|| b.path.cmp(&a.path))
                .then_with(|| b.scope.cmp(&a.scope))
        });
        notes.truncate(limit);
        Ok(notes)
    }

    // ==================== Versioning ====================

    async fn save_version(
        &self,
        document_id: Uuid,
        content: &str,
        content_hash: &str,
        changed_by: Option<&str>,
    ) -> Result<i32, WorkspaceError> {
        let conn = self
            .connect()
            .await
            .map_err(|e| WorkspaceError::SearchFailed {
                reason: e.to_string(),
            })?;
        let id = Uuid::new_v4().to_string();
        let doc_id = document_id.to_string();
        let now = fmt_ts(&Utc::now());

        // BEGIN IMMEDIATE acquires a write lock upfront, serializing
        // concurrent writers so two callers cannot both read the same
        // MAX(version) before either inserts.
        conn.execute("BEGIN IMMEDIATE", params![])
            .await
            .map_err(|e| WorkspaceError::SearchFailed {
                reason: format!("Failed to start transaction: {e}"),
            })?;

        let result: Result<i32, WorkspaceError> = async {
            let mut rows = conn
                .query(
                    "SELECT COALESCE(MAX(version), 0) + 1 FROM memory_document_versions WHERE document_id = ?1",
                    params![doc_id.clone()],
                )
                .await
                .map_err(|e| WorkspaceError::SearchFailed {
                    reason: format!("Failed to get next version number: {e}"),
                })?;

            let next_version = if let Some(row) = rows
                .next()
                .await
                .map_err(|e| WorkspaceError::SearchFailed {
                    reason: format!("Failed to read version number: {e}"),
                })? {
                get_i64(&row, 0) as i32
            } else {
                1
            };
            drop(rows);

            conn.execute(
                r#"
                INSERT INTO memory_document_versions
                    (id, document_id, version, content, content_hash, created_at, changed_by)
                VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
                "#,
                params![
                    id,
                    doc_id,
                    next_version as i64,
                    content,
                    content_hash,
                    now,
                    changed_by
                ],
            )
            .await
            .map_err(|e| WorkspaceError::SearchFailed {
                reason: format!("Failed to save version: {e}"),
            })?;

            Ok(next_version)
        }
        .await;

        match &result {
            Ok(_) => {
                conn.execute("COMMIT", params![]).await.map_err(|e| {
                    WorkspaceError::SearchFailed {
                        reason: format!("Failed to commit version: {e}"),
                    }
                })?;
            }
            Err(_) => {
                let _ = conn.execute("ROLLBACK", params![]).await;
            }
        }

        result
    }

    async fn get_version(
        &self,
        document_id: Uuid,
        version: i32,
    ) -> Result<DocumentVersion, WorkspaceError> {
        let conn = self
            .connect()
            .await
            .map_err(|e| WorkspaceError::SearchFailed {
                reason: e.to_string(),
            })?;
        let mut rows = conn
            .query(
                r#"
                SELECT id, document_id, version, content, content_hash,
                       created_at, changed_by
                FROM memory_document_versions
                WHERE document_id = ?1 AND version = ?2
                "#,
                params![document_id.to_string(), version as i64],
            )
            .await
            .map_err(|e| WorkspaceError::SearchFailed {
                reason: format!("Failed to get version: {e}"),
            })?;

        let row = rows
            .next()
            .await
            .map_err(|e| WorkspaceError::SearchFailed {
                reason: format!("Failed to read version row: {e}"),
            })?
            .ok_or(WorkspaceError::VersionNotFound {
                document_id,
                version,
            })?;

        Ok(DocumentVersion {
            id: get_text(&row, 0)
                .parse()
                .map_err(|e| WorkspaceError::SearchFailed {
                    reason: format!("Invalid version UUID: {e}"),
                })?,
            document_id: get_text(&row, 1)
                .parse()
                .map_err(|e| WorkspaceError::SearchFailed {
                    reason: format!("Invalid document UUID: {e}"),
                })?,
            version: get_i64(&row, 2) as i32,
            content: get_text(&row, 3),
            content_hash: get_text(&row, 4),
            created_at: get_ts(&row, 5),
            changed_by: get_opt_text(&row, 6),
        })
    }

    async fn list_versions(
        &self,
        document_id: Uuid,
        limit: i64,
    ) -> Result<Vec<VersionSummary>, WorkspaceError> {
        let conn = self
            .connect()
            .await
            .map_err(|e| WorkspaceError::SearchFailed {
                reason: e.to_string(),
            })?;
        let mut rows = conn
            .query(
                r#"
                SELECT version, content_hash, created_at, changed_by
                FROM memory_document_versions
                WHERE document_id = ?1
                ORDER BY version DESC
                LIMIT ?2
                "#,
                params![document_id.to_string(), limit],
            )
            .await
            .map_err(|e| WorkspaceError::SearchFailed {
                reason: format!("Failed to list versions: {e}"),
            })?;

        let mut versions = Vec::new();
        while let Some(row) = rows
            .next()
            .await
            .map_err(|e| WorkspaceError::SearchFailed {
                reason: format!("Failed to read version row: {e}"),
            })?
        {
            versions.push(VersionSummary {
                version: get_i64(&row, 0) as i32,
                content_hash: get_text(&row, 1),
                created_at: get_ts(&row, 2),
                changed_by: get_opt_text(&row, 3),
            });
        }
        Ok(versions)
    }

    async fn get_latest_version_number(
        &self,
        document_id: Uuid,
    ) -> Result<Option<i32>, WorkspaceError> {
        let conn = self
            .connect()
            .await
            .map_err(|e| WorkspaceError::SearchFailed {
                reason: e.to_string(),
            })?;
        let mut rows = conn
            .query(
                "SELECT MAX(version) FROM memory_document_versions WHERE document_id = ?1",
                params![document_id.to_string()],
            )
            .await
            .map_err(|e| WorkspaceError::SearchFailed {
                reason: format!("Failed to get latest version number: {e}"),
            })?;

        if let Some(row) = rows
            .next()
            .await
            .map_err(|e| WorkspaceError::SearchFailed {
                reason: format!("Failed to read version number: {e}"),
            })?
        {
            // MAX returns NULL if no rows — libsql returns Null for the value
            let val = row.get::<libsql::Value>(0).ok();
            match val {
                Some(libsql::Value::Integer(v)) => Ok(Some(v as i32)),
                _ => Ok(None),
            }
        } else {
            Ok(None)
        }
    }

    async fn prune_versions(
        &self,
        document_id: Uuid,
        keep_count: i32,
    ) -> Result<u64, WorkspaceError> {
        let conn = self
            .connect()
            .await
            .map_err(|e| WorkspaceError::SearchFailed {
                reason: e.to_string(),
            })?;
        let doc_id = document_id.to_string();
        let result = conn
            .execute(
                r#"
                DELETE FROM memory_document_versions
                WHERE document_id = ?1
                  AND version NOT IN (
                      SELECT version FROM memory_document_versions
                      WHERE document_id = ?1
                      ORDER BY version DESC
                      LIMIT ?2
                  )
                "#,
                params![doc_id, keep_count as i64],
            )
            .await
            .map_err(|e| WorkspaceError::SearchFailed {
                reason: format!("Failed to prune versions: {e}"),
            })?;
        Ok(result)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::Database;

    /// Helper: create a file-backed backend with migrations applied.
    async fn setup_backend() -> (LibSqlBackend, tempfile::TempDir) {
        let dir = tempfile::tempdir().expect("tempdir");
        let db_path = dir.path().join("test_vector.db");
        let backend = LibSqlBackend::new_local(&db_path).await.expect("new_local");
        backend.run_migrations().await.expect("migrations");
        (backend, dir)
    }

    #[tokio::test]
    async fn contended_workspace_writes_preserve_the_lock_cause_after_lookup() {
        let (backend, _dir) = setup_backend().await;
        let doc = backend
            .get_or_create_document_by_path("alice", None, "notes.md")
            .await
            .unwrap();
        // Each write opens a separate connection. Take the writer slot after
        // lookup so both operations reach their own UPDATE before failing.
        let writer = backend.connect().await.unwrap();
        writer.execute("BEGIN IMMEDIATE", ()).await.unwrap();
        let append = backend.append_document(doc.id, "append", "\n").await;
        let replace = backend
            .update_document_and_replace_chunks(doc.id, "replace", &[])
            .await;
        writer.execute("ROLLBACK", ()).await.unwrap();

        for error in [append.unwrap_err(), replace.unwrap_err()] {
            assert!(
                matches!(error, WorkspaceError::DatabaseLocked { .. }),
                "{error}"
            );
        }
        assert_eq!(
            backend
                .append_document(doc.id, "append", "\n")
                .await
                .unwrap(),
            "append"
        );
        backend
            .update_document_and_replace_chunks(doc.id, "replace", &[])
            .await
            .unwrap();
    }

    /// Helper: insert a document and chunk with an optional embedding.
    async fn insert_test_chunk(
        backend: &LibSqlBackend,
        user_id: &str,
        path: &str,
        content: &str,
        embedding: Option<&[f32]>,
    ) -> (Uuid, Uuid) {
        let conn = backend.connect().await.expect("connect");
        let doc_id = Uuid::new_v4();
        let now = super::fmt_ts(&Utc::now());
        conn.execute(
            "INSERT INTO memory_documents (id, user_id, path, content, created_at, updated_at, metadata)
             VALUES (?1, ?2, ?3, '', ?4, ?4, '{}')",
            params![doc_id.to_string(), user_id, path, now],
        )
        .await
        .expect("insert doc");
        let chunk_id = backend
            .insert_chunk(doc_id, 0, content, embedding)
            .await
            .expect("insert chunk");
        (doc_id, chunk_id)
    }

    #[tokio::test]
    async fn bounded_file_fetch_returns_content_ordered_and_scope_isolated() {
        let (backend, _dir) = setup_backend().await;
        let conn = backend.connect().await.expect("connect");
        for (user, path, content) in [
            ("primary", "lorebooks/b.json", "b"),
            ("primary", "lorebooks/a.json", "a"),
            ("primary", "lorebooks/nested/c.json", "nested"),
            ("secondary", "lorebooks/other.json", "other"),
        ] {
            conn.execute(
                "INSERT INTO memory_documents (id, user_id, path, content, metadata) VALUES (?1, ?2, ?3, ?4, '{}')",
                params![Uuid::new_v4().to_string(), user, path, content],
            )
            .await
            .expect("insert document");
        }

        let documents = WorkspaceStore::get_files_limited(
            &backend,
            "primary",
            None,
            "lorebooks",
            ".json",
            1,
            1024,
        )
        .await
        .expect("bounded fetch");

        assert_eq!(documents.len(), 1);
        assert_eq!(documents[0].path, "lorebooks/a.json");
        assert_eq!(documents[0].content, "a");
    }

    #[tokio::test]
    async fn bounded_file_fetch_applies_path_limit_before_size_filter() {
        let (backend, _dir) = setup_backend().await;
        let conn = backend.connect().await.expect("connect");
        for (path, content) in [
            ("lorebooks/a.json", "oversized"),
            ("lorebooks/b.json", "ok"),
        ] {
            conn.execute(
                "INSERT INTO memory_documents (id, user_id, path, content, metadata) VALUES (?1, 'primary', ?2, ?3, '{}')",
                params![Uuid::new_v4().to_string(), path, content],
            )
            .await
            .expect("insert document");
        }

        let first = WorkspaceStore::get_files_limited(
            &backend,
            "primary",
            None,
            "lorebooks",
            ".json",
            1,
            4,
        )
        .await
        .expect("bounded fetch");
        assert!(first.is_empty(), "oversized first file must consume limit");

        let both = WorkspaceStore::get_files_limited(
            &backend,
            "primary",
            None,
            "lorebooks",
            ".json",
            2,
            4,
        )
        .await
        .expect("bounded fetch");
        assert_eq!(both.len(), 1);
        assert_eq!(both[0].path, "lorebooks/b.json");
    }

    #[tokio::test]
    async fn test_ensure_vector_index_enables_vector_search() {
        let (backend, _dir) = setup_backend().await;

        // Create vector index with dim=4
        backend.ensure_vector_index(4).await.expect("ensure dim=4");
        // Insert a chunk with a 4-dim embedding
        let embedding = [1.0_f32, 0.0, 0.0, 0.0];
        let (_doc_id, _chunk_id) = insert_test_chunk(
            &backend,
            "test",
            "notes.md",
            "hello world",
            Some(&embedding),
        )
        .await;

        // Query using vector_top_k — should find the chunk
        let conn = backend.connect().await.expect("connect");
        let mut rows = conn
            .query(
                r#"SELECT c.id
                   FROM vector_top_k('idx_memory_chunks_embedding', vector('[1,0,0,0]'), 5) AS top_k
                   JOIN memory_chunks c ON c._rowid = top_k.id"#,
                (),
            )
            .await
            .expect("vector_top_k query");
        let row = rows
            .next()
            .await
            .expect("row fetch")
            .expect("expected a result row");
        let id: String = row.get(0).expect("get id");
        assert!(!id.is_empty(), "vector search should return the chunk");
    }

    #[tokio::test]
    async fn test_ensure_vector_index_dimension_change() {
        let (backend, _dir) = setup_backend().await;

        // Create with dim=4 and insert data
        backend.ensure_vector_index(4).await.expect("ensure dim=4");
        let embedding_4d = [1.0_f32, 2.0, 3.0, 4.0];
        insert_test_chunk(&backend, "test", "a.md", "content a", Some(&embedding_4d)).await;

        // Recreate with dim=8 — old 4-dim embeddings should be NULLed
        backend.ensure_vector_index(8).await.expect("ensure dim=8");
        // Verify metadata updated
        let conn = backend.connect().await.expect("connect");
        let mut rows = conn
            .query("SELECT name FROM _migrations WHERE version = 0", ())
            .await
            .expect("query metadata");
        let row = rows.next().await.expect("fetch").expect("metadata row");
        let dim_str: String = row.get(0).expect("get name");
        assert_eq!(dim_str, "8");
        // Verify old embedding was NULLed (wrong byte length for dim=8)
        let mut rows = conn
            .query("SELECT embedding IS NULL FROM memory_chunks LIMIT 1", ())
            .await
            .expect("query embedding");
        let row = rows.next().await.expect("fetch").expect("chunk row");
        let is_null: i64 = row.get(0).expect("get is_null");
        assert_eq!(
            is_null, 1,
            "old 4-dim embedding should be NULLed after dim change to 8"
        );
    }

    #[tokio::test]
    async fn test_ensure_vector_index_noop_when_unchanged() {
        let (backend, _dir) = setup_backend().await;

        // Create with dim=4 and insert data
        backend.ensure_vector_index(4).await.expect("ensure dim=4");
        let embedding = [1.0_f32, 0.0, 0.0, 0.0];
        insert_test_chunk(&backend, "test", "b.md", "content b", Some(&embedding)).await;

        // Run again with same dimension — should be a no-op
        backend
            .ensure_vector_index(4)
            .await
            .expect("ensure dim=4 again");
        // Verify data is untouched (embedding not NULLed)
        let conn = backend.connect().await.expect("connect");
        let mut rows = conn
            .query(
                "SELECT embedding IS NOT NULL FROM memory_chunks LIMIT 1",
                (),
            )
            .await
            .expect("query embedding");
        let row = rows.next().await.expect("fetch").expect("chunk row");
        let has_embedding: i64 = row.get(0).expect("get");
        assert_eq!(
            has_embedding, 1,
            "embedding should be preserved on no-op call"
        );
    }

    #[tokio::test]
    async fn test_hybrid_search_returns_vector_results() {
        let (backend, _dir) = setup_backend().await;

        // Create vector index with dim=4
        backend.ensure_vector_index(4).await.expect("ensure dim=4");
        // Insert chunk with embedding and searchable content
        let embedding = [0.5_f32, 0.5, 0.0, 0.0];
        insert_test_chunk(
            &backend,
            "user1",
            "notes.md",
            "quantum computing research",
            Some(&embedding),
        )
        .await;

        // Search via the WorkspaceStore trait with vector enabled
        let query_emb = [0.5_f32, 0.5, 0.0, 0.0];
        let config = SearchConfig::default().with_limit(5);
        let results = backend
            .hybrid_search("user1", None, "quantum", Some(&query_emb), &config)
            .await
            .expect("hybrid_search");
        assert!(!results.is_empty(), "hybrid search should return results");
        let first = &results[0];
        assert!(
            first.vector_rank.is_some(),
            "result should have a vector_rank"
        );
        assert_eq!(first.content, "quantum computing research");
    }

    mod resolve_dimension {
        use super::*;
        use crate::config::helpers::lock_env;

        fn clear_embedding_env() {
            // SAFETY: called under ENV_MUTEX
            unsafe {
                std::env::remove_var("EMBEDDING_ENABLED");
                std::env::remove_var("EMBEDDING_DIMENSION");
                std::env::remove_var("EMBEDDING_MODEL");
            }
        }

        #[test]
        fn returns_none_when_disabled() {
            let _guard = lock_env();
            clear_embedding_env();
            assert!(resolve_embedding_dimension().is_none());
        }

        #[test]
        fn returns_explicit_dimension() {
            let _guard = lock_env();
            clear_embedding_env();
            // SAFETY: under ENV_MUTEX
            unsafe {
                std::env::set_var("EMBEDDING_ENABLED", "true");
                std::env::set_var("EMBEDDING_DIMENSION", "768");
            }
            assert_eq!(resolve_embedding_dimension(), Some(768));
            unsafe {
                std::env::remove_var("EMBEDDING_ENABLED");
                std::env::remove_var("EMBEDDING_DIMENSION");
            }
        }

        #[test]
        fn infers_from_model() {
            let _guard = lock_env();
            clear_embedding_env();
            // SAFETY: under ENV_MUTEX
            unsafe {
                std::env::set_var("EMBEDDING_ENABLED", "1");
                std::env::set_var("EMBEDDING_MODEL", "all-minilm");
            }
            assert_eq!(resolve_embedding_dimension(), Some(384));
            unsafe {
                std::env::remove_var("EMBEDDING_ENABLED");
                std::env::remove_var("EMBEDDING_MODEL");
            }
        }

        #[test]
        fn defaults_to_1536_for_unknown_model() {
            let _guard = lock_env();
            clear_embedding_env();
            // SAFETY: under ENV_MUTEX
            unsafe {
                std::env::set_var("EMBEDDING_ENABLED", "true");
                std::env::set_var("EMBEDDING_MODEL", "some-unknown-model");
            }
            assert_eq!(resolve_embedding_dimension(), Some(1536));
            unsafe {
                std::env::remove_var("EMBEDDING_ENABLED");
                std::env::remove_var("EMBEDDING_MODEL");
            }
        }
    }

    mod knowledge_store {
        use super::*;

        /// Insert a study-note document with provenance metadata and one chunk.
        async fn insert_note(
            backend: &LibSqlBackend,
            scope: &str,
            agent: &str,
            topic: &str,
            status: crate::workspace::KnowledgeStatus,
            tags: &[&str],
            content: &str,
        ) {
            let meta = crate::workspace::KnowledgeNoteMeta {
                topic: topic.to_string(),
                agent: agent.to_string(),
                title: format!("{topic} title"),
                status,
                confidence: Some(0.8),
                studied_at: None,
                source_commit: Some("commit-a".to_string()),
                tags: tags.iter().map(|t| t.to_string()).collect(),
                superseded_by: None,
                stale_after_days: None,
                status_reason: None,
                submitted_by: None,
                session_id: None,
            };
            let conn = backend.connect().await.expect("connect");
            let doc_id = Uuid::new_v4();
            let path = crate::workspace::note_path(agent, topic);
            conn.execute(
                "INSERT INTO memory_documents (id, user_id, path, content, metadata)
                 VALUES (?1, ?2, ?3, ?4, ?5)",
                params![
                    doc_id.to_string(),
                    scope,
                    path,
                    content,
                    meta.to_metadata_json().to_string()
                ],
            )
            .await
            .expect("insert note");
            backend
                .insert_chunk(doc_id, 0, content, None)
                .await
                .expect("insert chunk");
        }

        async fn seeded_backend() -> (LibSqlBackend, tempfile::TempDir) {
            let (backend, dir) = setup_backend().await;
            insert_note(
                &backend,
                "alice",
                "kimi-1",
                "memory-search",
                crate::workspace::KnowledgeStatus::Active,
                &["memory"],
                "Hybrid search combines FTS and vectors with RRF fusion",
            )
            .await;
            insert_note(
                &backend,
                "shared",
                "kimi-2",
                "memory-search",
                crate::workspace::KnowledgeStatus::NeedsVerification,
                &["memory", "vectors"],
                "Vector index dimension is set dynamically",
            )
            .await;
            insert_note(
                &backend,
                "alice",
                "kimi-1",
                "approvals",
                crate::workspace::KnowledgeStatus::Stale,
                &[],
                "Approval flow uses the execution gate",
            )
            .await;
            // Non-note workspace document: must never appear in results.
            let conn = backend.connect().await.expect("connect");
            conn.execute(
                "INSERT INTO memory_documents (id, user_id, path, content, metadata)
                 VALUES (?1, 'alice', 'MEMORY.md', 'vectors and memory notes', '{}')",
                params![Uuid::new_v4().to_string()],
            )
            .await
            .expect("insert plain doc");
            (backend, dir)
        }

        fn scopes() -> Vec<String> {
            vec!["alice".to_string(), "shared".to_string()]
        }

        #[tokio::test]
        async fn search_matches_only_study_notes_across_scopes() {
            let (backend, _dir) = seeded_backend().await;
            let filter = crate::workspace::KnowledgeFilter::default();
            // FTS5 unicode61 does not stem, so use a prefix query to cover
            // both "vector" and "vectors" tokens.
            let hits = backend
                .knowledge_search(&scopes(), None, "vector*", &filter, 10)
                .await
                .expect("knowledge_search");
            assert_eq!(hits.len(), 2, "only the two notes mention vectors");
            for hit in &hits {
                assert!(
                    hit.path.starts_with("study-notes/"),
                    "unexpected path: {}",
                    hit.path
                );
            }
            assert!(hits.iter().any(|h| h.scope == "alice"));
            assert!(hits.iter().any(|h| h.scope == "shared"));
        }

        #[tokio::test]
        async fn search_applies_metadata_filters() {
            let (backend, _dir) = seeded_backend().await;
            let filter = crate::workspace::KnowledgeFilter {
                topic: Some("approvals".to_string()),
                ..Default::default()
            };
            let hits = backend
                .knowledge_search(&scopes(), None, "approval", &filter, 10)
                .await
                .expect("knowledge_search");
            assert_eq!(hits.len(), 1);
            assert_eq!(hits[0].meta.topic, "approvals");
            assert_eq!(hits[0].meta.status.to_string(), "stale");

            let filter = crate::workspace::KnowledgeFilter {
                status: Some(crate::workspace::KnowledgeStatus::Active),
                ..Default::default()
            };
            let hits = backend
                .knowledge_search(&scopes(), None, "search", &filter, 10)
                .await
                .expect("knowledge_search");
            assert_eq!(hits.len(), 1);
            assert_eq!(hits[0].meta.agent, "kimi-1");

            let filter = crate::workspace::KnowledgeFilter {
                tags: vec!["vectors".to_string()],
                ..Default::default()
            };
            let hits = backend
                .knowledge_search(&scopes(), None, "vector", &filter, 10)
                .await
                .expect("knowledge_search");
            assert_eq!(hits.len(), 1);
            assert_eq!(hits[0].meta.agent, "kimi-2");
        }

        #[tokio::test]
        async fn topic_versions_span_scopes() {
            let (backend, _dir) = seeded_backend().await;
            let docs = backend
                .knowledge_topic_versions(&scopes(), None, "memory-search")
                .await
                .expect("knowledge_topic_versions");
            assert_eq!(docs.len(), 2);
            let mut agents: Vec<String> = docs
                .iter()
                .filter_map(|d| {
                    crate::workspace::KnowledgeNoteMeta::from_metadata_json(&d.metadata)
                })
                .map(|m| m.agent)
                .collect();
            agents.sort_unstable();
            assert_eq!(agents, vec!["kimi-1", "kimi-2"]);

            let empty = backend
                .knowledge_topic_versions(&scopes(), None, "no-such-topic")
                .await
                .expect("knowledge_topic_versions");
            assert!(empty.is_empty());
        }

        #[tokio::test]
        async fn list_notes_returns_metadata_rows() {
            let (backend, _dir) = seeded_backend().await;
            let rows = backend
                .knowledge_list_notes(&scopes(), None, 100, None)
                .await
                .expect("knowledge_list_notes");
            assert_eq!(rows.len(), 3);
            assert!(
                rows.iter()
                    .all(|r| r.path.starts_with("study-notes/") && !r.meta.topic.is_empty())
            );

            let stats = crate::workspace::KnowledgeStats::from_rows(&scopes(), &rows);
            assert_eq!(stats.total_notes, 3);
            assert_eq!(stats.topics, 2);
            assert_eq!(stats.active, 1);
            assert_eq!(stats.stale, 1);
            assert_eq!(stats.needs_verification, 1);
        }

        #[tokio::test]
        async fn list_notes_keyset_pages_below_cursor() {
            let (backend, _dir) = seeded_backend().await;
            let first_page = backend
                .knowledge_list_notes(&scopes(), None, 2, None)
                .await
                .expect("first page");
            assert_eq!(first_page.len(), 2);
            // Ordering is total (updated_at, path, scope) so the page boundary
            // is unambiguous.
            assert!(first_page[0].updated_at >= first_page[1].updated_at);

            let last = &first_page[1];
            let second_page = backend
                .knowledge_list_notes(
                    &scopes(),
                    None,
                    2,
                    Some((&last.updated_at, &last.path, &last.scope)),
                )
                .await
                .expect("second page");
            assert_eq!(second_page.len(), 1);
            // No overlap between pages.
            for row in &second_page {
                assert_ne!(
                    (row.scope.as_str(), row.path.as_str()),
                    (last.scope.as_str(), last.path.as_str())
                );
            }

            // The paged scan reconstructs the full store: 2 + 1 = 3 rows.
            let workspace = crate::workspace::Workspace::new_with_db(
                "shared",
                std::sync::Arc::new(backend) as std::sync::Arc<dyn crate::db::Database>,
            );
            let all = workspace
                .knowledge_scan_all(&scopes())
                .await
                .expect("scan all");
            assert_eq!(all.len(), 3);
        }
    }
}
