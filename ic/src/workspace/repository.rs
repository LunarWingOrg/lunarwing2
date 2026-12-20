//! Database repository for workspace persistence.
//!
//! All workspace data is stored in PostgreSQL:
//! - Documents in `memory_documents` table
//! - Chunks in `memory_chunks` table (with FTS and vector indexes)

use chrono::{DateTime, Utc};
use deadpool_postgres::Pool;
use pgvector::Vector;
use uuid::Uuid;

use crate::error::WorkspaceError;

use crate::workspace::document::{
    DocumentVersion, MemoryChunk, MemoryDocument, VersionSummary, WorkspaceEntry,
    WorkspaceFileContent,
};
use crate::workspace::search::{RankedResult, SearchConfig, SearchResult, fuse_results};

/// Lock SQLSTATEs a workspace statement can hit, as a fixed-vocabulary cause.
///
/// WI#1186: `tokio_postgres::Error`'s `Display` is the bare string `db error`,
/// so formatting it into a `SearchFailed` reason discarded the one field that
/// identifies lock contention. The code is read from the driver, never from
/// message text.
fn lock_cause(code: &tokio_postgres::error::SqlState) -> Option<&'static str> {
    if *code == tokio_postgres::error::SqlState::T_R_DEADLOCK_DETECTED {
        Some("deadlock detected")
    } else if *code == tokio_postgres::error::SqlState::LOCK_NOT_AVAILABLE {
        Some("lock not available")
    } else {
        // A serialization failure (40001) can be a nonblocking dependency
        // conflict. It is not evidence that this statement waited on a lock.
        None
    }
}

/// Classify a PostgreSQL statement error, keeping a lock cause typed.
///
/// Anything that is not lock contention keeps the existing `SearchFailed`
/// shape, so only the previously-invisible lock class changes.
fn statement_error(context: &str, error: tokio_postgres::Error) -> WorkspaceError {
    match error.code().and_then(lock_cause) {
        Some(reason) => WorkspaceError::DatabaseLocked {
            reason: reason.to_string(),
        },
        None => WorkspaceError::SearchFailed {
            reason: format!("{context}: {error}"),
        },
    }
}

/// The chunk-projection arm of [`statement_error`]: a lock cause still wins
/// over the `ChunkingFailed` catch-all, so a contended chunk write is not
/// reported as a chunking fault.
fn chunk_statement_error(context: &str, error: tokio_postgres::Error) -> WorkspaceError {
    match statement_error(context, error) {
        WorkspaceError::SearchFailed { reason } => WorkspaceError::ChunkingFailed { reason },
        typed => typed,
    }
}

/// Database repository for workspace operations.
pub struct Repository {
    pool: Pool,
}

impl Repository {
    /// Create a new repository with a connection pool.
    pub fn new(pool: Pool) -> Self {
        Self { pool }
    }

    /// Get a connection from the pool.
    async fn conn(&self) -> Result<deadpool_postgres::Object, WorkspaceError> {
        self.pool
            .get()
            .await
            .map_err(|e| WorkspaceError::SearchFailed {
                reason: format!("Failed to get connection: {}", e),
            })
    }

    // ==================== Document Operations ====================

    /// Get a document by its path.
    pub async fn get_document_by_path(
        &self,
        user_id: &str,
        agent_id: Option<Uuid>,
        path: &str,
    ) -> Result<MemoryDocument, WorkspaceError> {
        let conn = self.conn().await?;

        let row = conn
            .query_opt(
                r#"
                SELECT id, user_id, agent_id, path, content,
                       created_at, updated_at, metadata
                FROM memory_documents
                WHERE user_id = $1 AND agent_id IS NOT DISTINCT FROM $2 AND path = $3
                "#,
                &[&user_id, &agent_id, &path],
            )
            .await
            .map_err(|e| WorkspaceError::SearchFailed {
                reason: format!("Query failed: {}", e),
            })?;

        match row {
            Some(row) => Ok(self.row_to_document(&row)),
            None => Err(WorkspaceError::DocumentNotFound {
                doc_type: path.to_string(),
                user_id: user_id.to_string(),
            }),
        }
    }

    /// Get a document by ID.
    pub async fn get_document_by_id(&self, id: Uuid) -> Result<MemoryDocument, WorkspaceError> {
        let conn = self.conn().await?;

        let row = conn
            .query_opt(
                r#"
                SELECT id, user_id, agent_id, path, content,
                       created_at, updated_at, metadata
                FROM memory_documents WHERE id = $1
                "#,
                &[&id],
            )
            .await
            .map_err(|e| WorkspaceError::SearchFailed {
                reason: format!("Query failed: {}", e),
            })?;

        match row {
            Some(row) => Ok(self.row_to_document(&row)),
            None => Err(WorkspaceError::DocumentNotFound {
                doc_type: "unknown".to_string(),
                user_id: "unknown".to_string(),
            }),
        }
    }

    /// Get or create a document by path.
    ///
    /// Uses a single INSERT ... ON CONFLICT ... RETURNING statement so the
    /// operation is atomic and uses exactly one connection from the pool.
    pub async fn get_or_create_document_by_path(
        &self,
        user_id: &str,
        agent_id: Option<Uuid>,
        path: &str,
    ) -> Result<MemoryDocument, WorkspaceError> {
        let conn = self.conn().await?;
        let id = Uuid::new_v4();
        let now = Utc::now();
        let metadata = serde_json::json!({});

        // Reference the constraint by name because the column-list form
        // ON CONFLICT (user_id, agent_id, path) does not match when
        // agent_id is NULL (PostgreSQL treats NULLs as distinct).
        // The named constraint uses NULLS NOT DISTINCT (V21 migration).
        let row = conn
            .query_one(
                r#"
                INSERT INTO memory_documents (id, user_id, agent_id, path, content, metadata, created_at, updated_at)
                VALUES ($1, $2, $3, $4, '', $5, $6, $7)
                ON CONFLICT ON CONSTRAINT unique_path_per_user
                DO UPDATE SET id = memory_documents.id
                RETURNING id, user_id, agent_id, path, content, created_at, updated_at, metadata
                "#,
                &[&id, &user_id, &agent_id, &path, &metadata, &now, &now],
            )
            .await
            .map_err(|e| statement_error("Insert/get failed", e))?;

        Ok(self.row_to_document(&row))
    }

    /// Update a document's content.
    pub async fn update_document(&self, id: Uuid, content: &str) -> Result<(), WorkspaceError> {
        let conn = self.conn().await?;

        conn.execute(
            // Content-only update: mark the chunk projection stale so the
            // repair sweep re-chunks even if the follow-up reindex never runs.
            "UPDATE memory_documents SET content = $2, updated_at = NOW(), indexed_at = NULL WHERE id = $1",
            &[&id, &content],
        )
        .await
        .map_err(|e| statement_error("Update failed", e))?;

        Ok(())
    }

    /// Atomically append content, returning the new full content.
    pub async fn append_document(
        &self,
        id: Uuid,
        content: &str,
        separator: &str,
    ) -> Result<String, WorkspaceError> {
        let conn = self.conn().await?;

        let row = conn
            .query_one(
                r#"
                UPDATE memory_documents
                SET content = CASE WHEN content = '' THEN $2
                              ELSE content || $3 || $2 END,
                    updated_at = NOW(),
                    indexed_at = NULL
                WHERE id = $1
                RETURNING content
                "#,
                &[&id, &content, &separator],
            )
            .await
            .map_err(|e| statement_error("Append failed", e))?;

        Ok(row.get("content"))
    }

    /// Delete a document by its path.
    pub async fn delete_document_by_path(
        &self,
        user_id: &str,
        agent_id: Option<Uuid>,
        path: &str,
    ) -> Result<(), WorkspaceError> {
        let mut conn = self.conn().await?;
        let tx = conn
            .transaction()
            .await
            .map_err(|e| WorkspaceError::SearchFailed {
                reason: format!("Failed to start transaction: {e}"),
            })?;

        // Resolve the document id INSIDE the transaction: a lookup on a
        // separate pool connection could race a concurrent delete, making
        // both DELETEs below no-ops while this call still reports success
        // for a document that no longer exists (MR !899 review finding).
        let doc_id: Option<Uuid> = tx
            .query_opt(
                r#"
                SELECT id FROM memory_documents
                WHERE user_id = $1 AND agent_id IS NOT DISTINCT FROM $2 AND path = $3
                "#,
                &[&user_id, &agent_id, &path],
            )
            .await
            .map_err(|e| WorkspaceError::SearchFailed {
                reason: format!("Document lookup failed: {e}"),
            })?
            .map(|row| row.get("id"));
        let Some(doc_id) = doc_id else {
            return Err(WorkspaceError::DocumentNotFound {
                doc_type: path.to_string(),
                user_id: user_id.to_string(),
            });
        };

        tx.execute(
            "DELETE FROM memory_chunks WHERE document_id = $1",
            &[&doc_id],
        )
        .await
        .map_err(|e| WorkspaceError::ChunkingFailed {
            reason: format!("Delete chunks failed: {e}"),
        })?;

        // Delete the document in the SAME transaction: a crash mid-delete
        // must not strand chunkless content rows or orphan chunk rows.
        tx.execute(
            r#"
            DELETE FROM memory_documents
            WHERE user_id = $1 AND agent_id IS NOT DISTINCT FROM $2 AND path = $3
            "#,
            &[&user_id, &agent_id, &path],
        )
        .await
        .map_err(|e| WorkspaceError::SearchFailed {
            reason: format!("Delete failed: {e}"),
        })?;

        tx.commit()
            .await
            .map_err(|e| WorkspaceError::SearchFailed {
                reason: format!("Commit failed: {e}"),
            })?;

        Ok(())
    }

    /// List files and directories in a directory path.
    ///
    /// Returns immediate children (not recursive).
    /// Empty string lists the root directory.
    pub async fn list_directory(
        &self,
        user_id: &str,
        agent_id: Option<Uuid>,
        directory: &str,
    ) -> Result<Vec<WorkspaceEntry>, WorkspaceError> {
        let conn = self.conn().await?;

        let rows = conn
            .query(
                "SELECT path, is_directory, updated_at, content_preview FROM list_workspace_files($1, $2, $3)",
                &[&user_id, &agent_id, &directory],
            )
            .await
            .map_err(|e| WorkspaceError::SearchFailed {
                reason: format!("List directory failed: {}", e),
            })?;

        Ok(rows
            .iter()
            .map(|row| {
                let updated_at: Option<DateTime<Utc>> = row.get("updated_at");
                WorkspaceEntry {
                    path: row.get("path"),
                    is_directory: row.get("is_directory"),
                    updated_at,
                    content_preview: row.get("content_preview"),
                }
            })
            .collect())
    }

    /// List at most `limit` direct files in a directory with a suffix.
    pub async fn list_files_limited(
        &self,
        user_id: &str,
        agent_id: Option<Uuid>,
        directory: &str,
        suffix: &str,
        limit: usize,
    ) -> Result<Vec<WorkspaceEntry>, WorkspaceError> {
        let conn = self.conn().await?;
        let directory = directory.trim_end_matches('/');
        let prefix = if directory.is_empty() {
            String::new()
        } else {
            format!("{directory}/")
        };
        let limit = i64::try_from(limit).unwrap_or(i64::MAX);
        let rows = conn
            .query(
                r#"
                SELECT path, updated_at, LEFT(content, 200) AS content_preview
                FROM memory_documents
                WHERE user_id = $1 AND agent_id IS NOT DISTINCT FROM $2
                  AND ($3 = '' OR LEFT(path, CHAR_LENGTH($3)) = $3)
                  AND POSITION('/' IN SUBSTRING(path FROM CHAR_LENGTH($3) + 1)) = 0
                  AND ($4 = '' OR LOWER(RIGHT(path, CHAR_LENGTH($4))) = LOWER($4))
                ORDER BY path
                LIMIT $5
                "#,
                &[&user_id, &agent_id, &prefix, &suffix, &limit],
            )
            .await
            .map_err(|e| WorkspaceError::SearchFailed {
                reason: format!("Limited file listing failed: {e}"),
            })?;

        Ok(rows
            .iter()
            .map(|row| WorkspaceEntry {
                path: row.get("path"),
                is_directory: false,
                updated_at: row.get("updated_at"),
                content_preview: row.get("content_preview"),
            })
            .collect())
    }

    /// Fetch at most `limit` direct files and their content, ordered by path.
    pub async fn get_files_limited(
        &self,
        user_id: &str,
        agent_id: Option<Uuid>,
        directory: &str,
        suffix: &str,
        limit: usize,
        max_file_bytes: usize,
    ) -> Result<Vec<WorkspaceFileContent>, WorkspaceError> {
        let conn = self.conn().await?;
        let directory = directory.trim_end_matches('/');
        let prefix = if directory.is_empty() {
            String::new()
        } else {
            format!("{directory}/")
        };
        let limit = i64::try_from(limit).unwrap_or(i64::MAX);
        let max_file_bytes = i64::try_from(max_file_bytes).unwrap_or(i64::MAX);
        let rows = conn
            .query(
                r#"
                WITH limited AS (
                SELECT path, content, updated_at
                FROM memory_documents
                WHERE user_id = $1 AND agent_id IS NOT DISTINCT FROM $2
                  AND ($3 = '' OR LEFT(path, CHAR_LENGTH($3)) = $3)
                  AND POSITION('/' IN SUBSTRING(path FROM CHAR_LENGTH($3) + 1)) = 0
                  AND ($4 = '' OR LOWER(RIGHT(path, CHAR_LENGTH($4))) = LOWER($4))
                ORDER BY path
                LIMIT $5
                )
                SELECT path, content, updated_at
                FROM limited
                WHERE OCTET_LENGTH(content) <= $6
                ORDER BY path
                "#,
                &[
                    &user_id,
                    &agent_id,
                    &prefix,
                    &suffix,
                    &limit,
                    &max_file_bytes,
                ],
            )
            .await
            .map_err(|e| WorkspaceError::SearchFailed {
                reason: format!("Bounded file fetch failed: {e}"),
            })?;

        Ok(rows
            .iter()
            .map(|row| WorkspaceFileContent {
                path: row.get("path"),
                content: row.get("content"),
                updated_at: row.get("updated_at"),
            })
            .collect())
    }

    /// List all file paths in the workspace (flat list).
    pub async fn list_all_paths(
        &self,
        user_id: &str,
        agent_id: Option<Uuid>,
    ) -> Result<Vec<String>, WorkspaceError> {
        let conn = self.conn().await?;

        let rows = conn
            .query(
                r#"
                SELECT path FROM memory_documents
                WHERE user_id = $1 AND agent_id IS NOT DISTINCT FROM $2
                ORDER BY path
                "#,
                &[&user_id, &agent_id],
            )
            .await
            .map_err(|e| WorkspaceError::SearchFailed {
                reason: format!("List paths failed: {}", e),
            })?;

        Ok(rows.iter().map(|row| row.get("path")).collect())
    }

    /// List all documents for a user.
    pub async fn list_documents(
        &self,
        user_id: &str,
        agent_id: Option<Uuid>,
    ) -> Result<Vec<MemoryDocument>, WorkspaceError> {
        let conn = self.conn().await?;

        let rows = conn
            .query(
                r#"
                SELECT id, user_id, agent_id, path, content,
                       created_at, updated_at, metadata
                FROM memory_documents
                WHERE user_id = $1 AND agent_id IS NOT DISTINCT FROM $2
                ORDER BY updated_at DESC
                "#,
                &[&user_id, &agent_id],
            )
            .await
            .map_err(|e| WorkspaceError::SearchFailed {
                reason: format!("Query failed: {}", e),
            })?;

        Ok(rows.iter().map(|r| self.row_to_document(r)).collect())
    }

    fn row_to_document(&self, row: &tokio_postgres::Row) -> MemoryDocument {
        MemoryDocument {
            id: row.get("id"),
            user_id: row.get("user_id"),
            agent_id: row.get("agent_id"),
            path: row.get("path"),
            content: row.get("content"),
            created_at: row.get("created_at"),
            updated_at: row.get("updated_at"),
            metadata: row.get("metadata"),
        }
    }

    // ==================== Chunk Operations ====================

    /// Delete all chunks for a document.
    pub async fn delete_chunks(&self, document_id: Uuid) -> Result<(), WorkspaceError> {
        let conn = self.conn().await?;

        conn.execute(
            "DELETE FROM memory_chunks WHERE document_id = $1",
            &[&document_id],
        )
        .await
        .map_err(|e| WorkspaceError::ChunkingFailed {
            reason: format!("Delete failed: {}", e),
        })?;

        Ok(())
    }

    /// Insert a chunk.
    pub async fn insert_chunk(
        &self,
        document_id: Uuid,
        chunk_index: i32,
        content: &str,
        embedding: Option<&[f32]>,
    ) -> Result<Uuid, WorkspaceError> {
        let conn = self.conn().await?;
        let id = Uuid::new_v4();

        let embedding_vec = embedding.map(|e| Vector::from(e.to_vec()));

        conn.execute(
            r#"
            INSERT INTO memory_chunks (id, document_id, chunk_index, content, embedding)
            VALUES ($1, $2, $3, $4, $5)
            "#,
            &[&id, &document_id, &chunk_index, &content, &embedding_vec],
        )
        .await
        .map_err(|e| WorkspaceError::ChunkingFailed {
            reason: format!("Insert failed: {}", e),
        })?;

        Ok(id)
    }

    /// Atomically update document content and replace all chunks in one
    /// transaction so search never sees a content/chunk mismatch.
    pub async fn update_document_and_replace_chunks(
        &self,
        id: Uuid,
        content: &str,
        chunks: &[(i32, String, Option<Vec<f32>>)],
    ) -> Result<(), WorkspaceError> {
        let mut conn = self.conn().await?;
        let tx = conn
            .transaction()
            .await
            .map_err(|e| statement_error("Failed to start transaction", e))?;

        lock_document_chunks(&tx, id).await?;

        tx.execute(
            "UPDATE memory_documents SET content = $2, updated_at = NOW(), indexed_at = NOW() WHERE id = $1",
            &[&id, &content],
        )
        .await
        .map_err(|e| statement_error("Update failed", e))?;

        tx.execute("DELETE FROM memory_chunks WHERE document_id = $1", &[&id])
            .await
            .map_err(|e| chunk_statement_error("Delete chunks failed", e))?;

        for (chunk_index, chunk_content, embedding) in chunks {
            let chunk_id = Uuid::new_v4();
            let embedding_vec = embedding.as_ref().map(|e| Vector::from(e.clone()));

            tx.execute(
                r#"
                INSERT INTO memory_chunks (id, document_id, chunk_index, content, embedding)
                VALUES ($1, $2, $3, $4, $5)
                "#,
                &[
                    &chunk_id,
                    &id,
                    chunk_index,
                    &chunk_content.as_str(),
                    &embedding_vec,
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

    /// Atomically replace all chunks for a document in a single transaction.
    pub async fn replace_chunks(
        &self,
        document_id: Uuid,
        chunks: &[(i32, String, Option<Vec<f32>>)],
    ) -> Result<Vec<Uuid>, WorkspaceError> {
        let mut conn = self.conn().await?;
        let tx = conn
            .transaction()
            .await
            .map_err(|e| WorkspaceError::ChunkingFailed {
                reason: format!("Failed to start transaction: {e}"),
            })?;

        lock_document_chunks(&tx, document_id).await?;

        tx.execute(
            // Chunk projection rebuilt: stamp the outbox marker in the same
            // transaction so the repair sweep stops tracking this document.
            "UPDATE memory_documents SET indexed_at = NOW() WHERE id = $1",
            &[&document_id],
        )
        .await
        .map_err(|e| WorkspaceError::ChunkingFailed {
            reason: format!("Stamp indexed_at failed: {e}"),
        })?;

        tx.execute(
            "DELETE FROM memory_chunks WHERE document_id = $1",
            &[&document_id],
        )
        .await
        .map_err(|e| WorkspaceError::ChunkingFailed {
            reason: format!("Delete failed: {e}"),
        })?;

        let mut ids = Vec::with_capacity(chunks.len());
        for (chunk_index, content, embedding) in chunks {
            let id = Uuid::new_v4();
            let embedding_vec = embedding.as_ref().map(|e| Vector::from(e.clone()));

            tx.execute(
                r#"
                INSERT INTO memory_chunks (id, document_id, chunk_index, content, embedding)
                VALUES ($1, $2, $3, $4, $5)
                "#,
                &[
                    &id,
                    &document_id,
                    chunk_index,
                    &content.as_str(),
                    &embedding_vec,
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

    /// Update a chunk's embedding.
    pub async fn update_chunk_embedding(
        &self,
        chunk_id: Uuid,
        embedding: &[f32],
    ) -> Result<(), WorkspaceError> {
        let conn = self.conn().await?;
        let embedding_vec = Vector::from(embedding.to_vec());

        conn.execute(
            "UPDATE memory_chunks SET embedding = $2 WHERE id = $1",
            &[&chunk_id, &embedding_vec],
        )
        .await
        .map_err(|e| WorkspaceError::EmbeddingFailed {
            reason: format!("Update failed: {}", e),
        })?;

        Ok(())
    }

    /// Get chunks without embeddings for backfilling.
    pub async fn get_chunks_without_embeddings(
        &self,
        user_id: &str,
        agent_id: Option<Uuid>,
        limit: usize,
    ) -> Result<Vec<MemoryChunk>, WorkspaceError> {
        let conn = self.conn().await?;

        let rows = conn
            .query(
                r#"
                SELECT c.id, c.document_id, c.chunk_index, c.content, c.created_at
                FROM memory_chunks c
                JOIN memory_documents d ON d.id = c.document_id
                WHERE d.user_id = $1 AND d.agent_id IS NOT DISTINCT FROM $2
                  AND c.embedding IS NULL
                LIMIT $3
                "#,
                &[&user_id, &agent_id, &(limit as i64)],
            )
            .await
            .map_err(|e| WorkspaceError::SearchFailed {
                reason: format!("Query failed: {}", e),
            })?;

        Ok(rows
            .iter()
            .map(|row| MemoryChunk {
                id: row.get("id"),
                document_id: row.get("document_id"),
                chunk_index: row.get("chunk_index"),
                content: row.get("content"),
                embedding: None,
                created_at: row.get("created_at"),
            })
            .collect())
    }

    /// List documents whose chunk projection is stale: content changed but
    /// chunks were never rebuilt (`indexed_at IS NULL`).
    ///
    /// A non-empty body is always repairable. An EMPTY body is repairable only
    /// while it still owns chunks (WI#1251): replacing a document with empty
    /// content must retire its old searchable text, and `replace_chunks` does
    /// exactly that by deleting the projection and re-stamping the marker. An
    /// empty document that never held chunks (freshly created, never written)
    /// is skipped so the sweep does not churn on untouched rows.
    ///
    /// Engine runtime state is excluded — those documents are intentionally
    /// zero-chunk (`is_search_indexable_path`) and must never enter search.
    pub async fn stale_index_page(
        &self,
        user_id: &str,
        agent_id: Option<Uuid>,
        limit: usize,
        scan: crate::db::StaleIndexScan,
    ) -> Result<Vec<Uuid>, WorkspaceError> {
        let (newest, after) = scan.parameters();
        let conn = self.conn().await?;

        let rows = conn
            .query(
                r#"
                SELECT d.id
                FROM memory_documents d
                WHERE d.user_id = $1 AND d.agent_id IS NOT DISTINCT FROM $2
                  AND d.indexed_at IS NULL
                  AND NOT (d.path = 'engine/.runtime' OR d.path LIKE 'engine/.runtime/%')
                  AND (
                        d.content <> ''
                        OR EXISTS (
                            SELECT 1 FROM memory_chunks c WHERE c.document_id = d.id
                        )
                  )
                  AND ($4::uuid IS NULL OR d.id > $4)
                ORDER BY CASE WHEN $5 THEN d.updated_at END DESC, d.id
                LIMIT $3
                "#,
                &[&user_id, &agent_id, &(limit as i64), &after, &newest],
            )
            .await
            .map_err(|e| WorkspaceError::SearchFailed {
                reason: format!("Stale index query failed: {}", e),
            })?;

        Ok(rows.iter().map(|row| row.get("id")).collect())
    }

    /// Delete every chunk whose document path matches `path_pattern` for the
    /// given user scope (WI#135 legacy-chunk purge). Idempotent.
    pub async fn purge_chunks_for_path_pattern(
        &self,
        user_id: &str,
        agent_id: Option<Uuid>,
        path_pattern: &str,
    ) -> Result<u64, WorkspaceError> {
        let conn = self.conn().await?;
        conn.execute(
            r#"
            DELETE FROM memory_chunks c
            USING memory_documents d
            WHERE d.id = c.document_id
              AND d.user_id = $1 AND d.agent_id IS NOT DISTINCT FROM $2
              AND d.path LIKE $3
            "#,
            &[&user_id, &agent_id, &path_pattern],
        )
        .await
        .map_err(|e| WorkspaceError::SearchFailed {
            reason: format!("Purge chunks for path pattern failed: {e}"),
        })
    }

    // ==================== Search Operations ====================

    /// Perform hybrid search combining FTS and vector similarity.
    pub async fn hybrid_search(
        &self,
        user_id: &str,
        agent_id: Option<Uuid>,
        query: &str,
        embedding: Option<&[f32]>,
        config: &SearchConfig,
    ) -> Result<Vec<SearchResult>, WorkspaceError> {
        let fts_results = if config.use_fts {
            self.fts_search(user_id, agent_id, query, config.pre_fusion_limit)
                .await?
        } else {
            Vec::new()
        };

        let vector_results = if config.use_vector {
            if let Some(embedding) = embedding {
                self.vector_search(user_id, agent_id, embedding, config.pre_fusion_limit)
                    .await?
            } else {
                Vec::new()
            }
        } else {
            Vec::new()
        };

        Ok(fuse_results(fts_results, vector_results, config))
    }

    /// Full-text search using PostgreSQL ts_rank_cd.
    ///
    /// `plainto_tsquery` ANDs every query term, so one unusual word in an
    /// agent-formed query returns zero rows even when strong partial matches
    /// exist. When the strict pass is empty, a relaxed OR pass over the same
    /// terms runs once before giving up — recall degrades to weaker ranking
    /// instead of an empty result that reads as "the data does not exist".
    async fn fts_search(
        &self,
        user_id: &str,
        agent_id: Option<Uuid>,
        query: &str,
        limit: usize,
    ) -> Result<Vec<RankedResult>, WorkspaceError> {
        let conn = self.conn().await?;

        let rows = conn
            .query(
                r#"
                SELECT c.id as chunk_id, c.document_id, d.path as document_path, c.content,
                       ts_rank_cd(c.content_tsv, plainto_tsquery('english', $3)) as rank
                FROM memory_chunks c
                JOIN memory_documents d ON d.id = c.document_id
                WHERE d.user_id = $1 AND d.agent_id IS NOT DISTINCT FROM $2
                  AND c.content_tsv @@ plainto_tsquery('english', $3)
                ORDER BY rank DESC
                LIMIT $4
                "#,
                &[&user_id, &agent_id, &query, &(limit as i64)],
            )
            .await
            .map_err(|e| WorkspaceError::SearchFailed {
                reason: format!("FTS query failed: {}", e),
            })?;

        let rows = if rows.is_empty() {
            match fts_or_query(query) {
                Some(or_expr) => conn
                    .query(
                        r#"
                        SELECT c.id as chunk_id, c.document_id, d.path as document_path, c.content,
                               ts_rank_cd(c.content_tsv, to_tsquery('english', $3)) as rank
                        FROM memory_chunks c
                        JOIN memory_documents d ON d.id = c.document_id
                        WHERE d.user_id = $1 AND d.agent_id IS NOT DISTINCT FROM $2
                          AND c.content_tsv @@ to_tsquery('english', $3)
                        ORDER BY rank DESC
                        LIMIT $4
                        "#,
                        &[&user_id, &agent_id, &or_expr, &(limit as i64)],
                    )
                    .await
                    .map_err(|e| WorkspaceError::SearchFailed {
                        reason: format!("FTS relaxed query failed: {}", e),
                    })?,
                None => rows,
            }
        } else {
            rows
        };

        Ok(rows
            .iter()
            .enumerate()
            .map(|(i, row)| RankedResult {
                chunk_id: row.get("chunk_id"),
                document_id: row.get("document_id"),
                document_path: row.get("document_path"),
                content: row.get("content"),
                rank: (i + 1) as u32,
            })
            .collect())
    }

    /// Vector similarity search using pgvector cosine distance.
    async fn vector_search(
        &self,
        user_id: &str,
        agent_id: Option<Uuid>,
        embedding: &[f32],
        limit: usize,
    ) -> Result<Vec<RankedResult>, WorkspaceError> {
        let conn = self.conn().await?;
        let embedding_vec = Vector::from(embedding.to_vec());

        let rows = conn
            .query(
                r#"
                SELECT c.id as chunk_id, c.document_id, d.path as document_path, c.content,
                       1 - (c.embedding <=> $3) as similarity
                FROM memory_chunks c
                JOIN memory_documents d ON d.id = c.document_id
                WHERE d.user_id = $1 AND d.agent_id IS NOT DISTINCT FROM $2
                  AND c.embedding IS NOT NULL
                ORDER BY c.embedding <=> $3
                LIMIT $4
                "#,
                &[&user_id, &agent_id, &embedding_vec, &(limit as i64)],
            )
            .await
            .map_err(|e| WorkspaceError::SearchFailed {
                reason: format!("Vector query failed: {}", e),
            })?;

        Ok(rows
            .iter()
            .enumerate()
            .map(|(i, row)| RankedResult {
                chunk_id: row.get("chunk_id"),
                document_id: row.get("document_id"),
                document_path: row.get("document_path"),
                content: row.get("content"),
                rank: (i + 1) as u32,
            })
            .collect())
    }

    // ==================== Multi-scope search (optimized SQL) ====================

    /// Hybrid search across multiple user scopes with efficient SQL.
    ///
    /// Uses `user_id = ANY($1::text[])` instead of N separate queries.
    pub async fn hybrid_search_multi(
        &self,
        user_ids: &[String],
        agent_id: Option<Uuid>,
        query: &str,
        embedding: Option<&[f32]>,
        config: &SearchConfig,
    ) -> Result<Vec<SearchResult>, WorkspaceError> {
        let fts_results = if config.use_fts {
            self.fts_search_multi(user_ids, agent_id, query, config.pre_fusion_limit)
                .await?
        } else {
            Vec::new()
        };

        let vector_results = if config.use_vector {
            if let Some(embedding) = embedding {
                self.vector_search_multi(user_ids, agent_id, embedding, config.pre_fusion_limit)
                    .await?
            } else {
                Vec::new()
            }
        } else {
            Vec::new()
        };

        Ok(fuse_results(fts_results, vector_results, config))
    }

    /// FTS search across multiple user scopes.
    ///
    /// Same strict-then-relaxed shape as [`Self::fts_search`]: the AND pass
    /// runs first, and an empty result falls back to one OR pass over the
    /// query terms across all scopes.
    async fn fts_search_multi(
        &self,
        user_ids: &[String],
        agent_id: Option<Uuid>,
        query: &str,
        limit: usize,
    ) -> Result<Vec<RankedResult>, WorkspaceError> {
        let conn = self.conn().await?;

        let rows = conn
            .query(
                r#"
                SELECT c.id as chunk_id, c.document_id, d.path as document_path,
                       c.content,
                       ts_rank_cd(c.content_tsv, plainto_tsquery('english', $3)) as rank
                FROM memory_chunks c
                JOIN memory_documents d ON d.id = c.document_id
                WHERE d.user_id = ANY($1::text[]) AND d.agent_id IS NOT DISTINCT FROM $2
                  AND c.content_tsv @@ plainto_tsquery('english', $3)
                ORDER BY rank DESC
                LIMIT $4
                "#,
                &[&user_ids, &agent_id, &query, &(limit as i64)],
            )
            .await
            .map_err(|e| WorkspaceError::SearchFailed {
                reason: format!("FTS multi-scope query failed: {}", e),
            })?;

        let rows = if rows.is_empty() {
            match fts_or_query(query) {
                Some(or_expr) => conn
                    .query(
                        r#"
                        SELECT c.id as chunk_id, c.document_id, d.path as document_path,
                               c.content,
                               ts_rank_cd(c.content_tsv, to_tsquery('english', $3)) as rank
                        FROM memory_chunks c
                        JOIN memory_documents d ON d.id = c.document_id
                        WHERE d.user_id = ANY($1::text[]) AND d.agent_id IS NOT DISTINCT FROM $2
                          AND c.content_tsv @@ to_tsquery('english', $3)
                        ORDER BY rank DESC
                        LIMIT $4
                        "#,
                        &[&user_ids, &agent_id, &or_expr, &(limit as i64)],
                    )
                    .await
                    .map_err(|e| WorkspaceError::SearchFailed {
                        reason: format!("FTS relaxed multi-scope query failed: {}", e),
                    })?,
                None => rows,
            }
        } else {
            rows
        };

        Ok(rows
            .iter()
            .enumerate()
            .map(|(i, row)| RankedResult {
                chunk_id: row.get("chunk_id"),
                document_id: row.get("document_id"),
                document_path: row.get("document_path"),
                content: row.get("content"),
                rank: (i + 1) as u32,
            })
            .collect())
    }

    /// Vector search across multiple user scopes.
    async fn vector_search_multi(
        &self,
        user_ids: &[String],
        agent_id: Option<Uuid>,
        embedding: &[f32],
        limit: usize,
    ) -> Result<Vec<RankedResult>, WorkspaceError> {
        let conn = self.conn().await?;
        let embedding_vec = Vector::from(embedding.to_vec());

        let rows = conn
            .query(
                r#"
                SELECT c.id as chunk_id, c.document_id, d.path as document_path,
                       c.content, 1 - (c.embedding <=> $3) as similarity
                FROM memory_chunks c
                JOIN memory_documents d ON d.id = c.document_id
                WHERE d.user_id = ANY($1::text[]) AND d.agent_id IS NOT DISTINCT FROM $2
                  AND c.embedding IS NOT NULL
                ORDER BY c.embedding <=> $3
                LIMIT $4
                "#,
                &[&user_ids, &agent_id, &embedding_vec, &(limit as i64)],
            )
            .await
            .map_err(|e| WorkspaceError::SearchFailed {
                reason: format!("Vector multi-scope query failed: {}", e),
            })?;

        Ok(rows
            .iter()
            .enumerate()
            .map(|(i, row)| RankedResult {
                chunk_id: row.get("chunk_id"),
                document_id: row.get("document_id"),
                document_path: row.get("document_path"),
                content: row.get("content"),
                rank: (i + 1) as u32,
            })
            .collect())
    }

    /// List all file paths across multiple user scopes with a single query.
    pub async fn list_all_paths_multi(
        &self,
        user_ids: &[String],
        agent_id: Option<Uuid>,
    ) -> Result<Vec<String>, WorkspaceError> {
        let conn = self.conn().await?;

        let rows = conn
            .query(
                r#"
                SELECT DISTINCT path FROM memory_documents
                WHERE user_id = ANY($1::text[]) AND agent_id IS NOT DISTINCT FROM $2
                ORDER BY path
                "#,
                &[&user_ids, &agent_id],
            )
            .await
            .map_err(|e| WorkspaceError::SearchFailed {
                reason: format!("List paths multi-scope failed: {}", e),
            })?;

        Ok(rows.iter().map(|row| row.get("path")).collect())
    }

    /// Get a document by path across multiple user scopes.
    ///
    /// Returns the first match (ordered by the input user_ids priority).
    pub async fn get_document_by_path_multi(
        &self,
        user_ids: &[String],
        agent_id: Option<Uuid>,
        path: &str,
    ) -> Result<MemoryDocument, WorkspaceError> {
        let conn = self.conn().await?;

        let row = conn
            .query_opt(
                r#"
                SELECT id, user_id, agent_id, path, content,
                       created_at, updated_at, metadata
                FROM memory_documents
                WHERE user_id = ANY($1::text[]) AND agent_id IS NOT DISTINCT FROM $2 AND path = $3
                ORDER BY array_position($1::text[], user_id)
                LIMIT 1
                "#,
                &[&user_ids, &agent_id, &path],
            )
            .await
            .map_err(|e| WorkspaceError::SearchFailed {
                reason: format!("get_document_by_path_multi failed: {}", e),
            })?;

        match row {
            Some(row) => Ok(self.row_to_document(&row)),
            None => Err(WorkspaceError::DocumentNotFound {
                doc_type: path.to_string(),
                user_id: format!("[{}]", user_ids.join(", ")),
            }),
        }
    }

    /// List directory contents across multiple user scopes.
    ///
    /// Iterates per scope and merges results. A future migration could add an
    /// optimised SQL function, at which point this method can call it directly.
    pub async fn list_directory_multi(
        &self,
        user_ids: &[String],
        agent_id: Option<Uuid>,
        directory: &str,
    ) -> Result<Vec<WorkspaceEntry>, WorkspaceError> {
        let mut all_entries = Vec::new();
        for uid in user_ids {
            all_entries.extend(self.list_directory(uid, agent_id, directory).await?);
        }
        Ok(crate::workspace::merge_workspace_entries(all_entries))
    }

    // ==================== Study-Notes Knowledge ====================

    /// PostgreSQL FTS over study-note chunks across scopes.
    ///
    /// Returns the best-ranked chunk per matching note. Optional metadata
    /// filters are applied with the `$n IS NULL OR ...` pattern so one static
    /// query covers all filter combinations.
    pub async fn knowledge_search(
        &self,
        user_ids: &[String],
        agent_id: Option<Uuid>,
        query: &str,
        filter: &crate::workspace::KnowledgeFilter,
        limit: usize,
    ) -> Result<Vec<crate::workspace::KnowledgeSearchHit>, WorkspaceError> {
        let conn = self.conn().await?;
        let status = filter.status.map(|s| s.as_str());
        let tags: Option<Vec<String>> = if filter.tags.is_empty() {
            None
        } else {
            Some(filter.tags.clone())
        };
        let min_confidence = filter.min_confidence.map(f64::from);
        let rows = conn
            .query(
                r#"
                SELECT scope, path, metadata, snippet, rank FROM (
                    SELECT DISTINCT ON (d.id)
                           d.user_id AS scope, d.path, d.metadata,
                           c.content AS snippet,
                           ts_rank_cd(c.content_tsv, plainto_tsquery('english', $3)) AS rank
                    FROM memory_chunks c
                    JOIN memory_documents d ON d.id = c.document_id
                    WHERE d.user_id = ANY($1)
                      AND d.agent_id IS NOT DISTINCT FROM $2
                      AND c.content_tsv @@ plainto_tsquery('english', $3)
                      AND d.path LIKE 'study-notes/%'
                      AND d.metadata ->> 'provenance' = 'study-note'
                      AND ($4::text IS NULL OR d.metadata ->> 'topic' = $4)
                      AND ($5::text IS NULL OR d.metadata ->> 'agent' = $5)
                      AND ($6::text IS NULL OR d.metadata ->> 'status' = $6)
                      AND ($7::text[] IS NULL OR d.metadata -> 'tags' ?& $7)
                      AND ($9::float8 IS NULL OR (d.metadata ->> 'confidence')::float8 >= $9)
                    ORDER BY d.id, rank DESC
                ) hits
                ORDER BY rank DESC
                LIMIT $8
                "#,
                &[
                    &user_ids,
                    &agent_id,
                    &query,
                    &filter.topic,
                    &filter.agent,
                    &status,
                    &tags,
                    &(limit as i64),
                    &min_confidence,
                ],
            )
            .await
            .map_err(|e| WorkspaceError::SearchFailed {
                reason: format!("Knowledge FTS query failed: {e}"),
            })?;
        Ok(rows
            .iter()
            .filter_map(|row| {
                let metadata: serde_json::Value = row.get("metadata");
                Some(crate::workspace::KnowledgeSearchHit {
                    scope: row.get("scope"),
                    path: row.get("path"),
                    snippet: row.get("snippet"),
                    rank: row.get("rank"),
                    meta: crate::workspace::KnowledgeNoteMeta::from_metadata_json(&metadata)?,
                })
            })
            .collect())
    }

    /// List every per-agent version of one canonical topic across scopes.
    ///
    /// Bounded to 64 versions: topics accrue one version per agent, and this
    /// keeps pathological scans out of the knowledge tools.
    pub async fn knowledge_topic_versions(
        &self,
        user_ids: &[String],
        agent_id: Option<Uuid>,
        topic: &str,
    ) -> Result<Vec<MemoryDocument>, WorkspaceError> {
        let conn = self.conn().await?;
        let rows = conn
            .query(
                r#"
                SELECT id, user_id, agent_id, path, content,
                       created_at, updated_at, metadata
                FROM memory_documents
                WHERE user_id = ANY($1)
                  AND agent_id IS NOT DISTINCT FROM $2
                  AND metadata ->> 'provenance' = 'study-note'
                  AND metadata ->> 'topic' = $3
                ORDER BY updated_at DESC
                LIMIT 64
                "#,
                &[&user_ids, &agent_id, &topic],
            )
            .await
            .map_err(|e| WorkspaceError::SearchFailed {
                reason: format!("Knowledge topic query failed: {e}"),
            })?;
        Ok(rows.iter().map(|r| self.row_to_document(r)).collect())
    }

    /// Scan study-note metadata (no content) across scopes, newest first.
    ///
    /// Rows whose metadata no longer parses as a study note are skipped.
    /// `before` continues the scan strictly below the `(updated_at, path,
    /// user_id)` keyset cursor so full-store paged scans can exceed any single
    /// query's row limit.
    pub async fn knowledge_list_notes(
        &self,
        user_ids: &[String],
        agent_id: Option<Uuid>,
        limit: usize,
        before: Option<(&DateTime<Utc>, &str, &str)>,
    ) -> Result<Vec<crate::workspace::KnowledgeNoteRow>, WorkspaceError> {
        let conn = self.conn().await?;
        let rows = match before {
            None => {
                conn.query(
                    r#"
                    SELECT user_id AS scope, path, metadata, updated_at
                    FROM memory_documents
                    WHERE user_id = ANY($1)
                      AND agent_id IS NOT DISTINCT FROM $2
                      AND metadata ->> 'provenance' = 'study-note'
                    ORDER BY updated_at DESC, path DESC, user_id DESC
                    LIMIT $3
                    "#,
                    &[&user_ids, &agent_id, &(limit as i64)],
                )
                .await
            }
            Some((cursor_ts, cursor_path, cursor_scope)) => {
                conn.query(
                    r#"
                    SELECT user_id AS scope, path, metadata, updated_at
                    FROM memory_documents
                    WHERE user_id = ANY($1)
                      AND agent_id IS NOT DISTINCT FROM $2
                      AND metadata ->> 'provenance' = 'study-note'
                      AND (updated_at, path, user_id) < ($3, $4, $5)
                    ORDER BY updated_at DESC, path DESC, user_id DESC
                    LIMIT $6
                    "#,
                    &[
                        &user_ids,
                        &agent_id,
                        cursor_ts,
                        &cursor_path,
                        &cursor_scope,
                        &(limit as i64),
                    ],
                )
                .await
            }
        }
        .map_err(|e| WorkspaceError::SearchFailed {
            reason: format!("Knowledge list query failed: {e}"),
        })?;
        Ok(rows
            .iter()
            .filter_map(|row| {
                let metadata: serde_json::Value = row.get("metadata");
                Some(crate::workspace::KnowledgeNoteRow {
                    scope: row.get("scope"),
                    path: row.get("path"),
                    updated_at: row.get("updated_at"),
                    meta: crate::workspace::KnowledgeNoteMeta::from_metadata_json(&metadata)?,
                })
            })
            .collect())
    }

    // ==================== Metadata ====================

    pub async fn update_document_metadata(
        &self,
        id: Uuid,
        metadata: &serde_json::Value,
    ) -> Result<(), WorkspaceError> {
        let conn = self.conn().await?;
        conn.execute(
            "UPDATE memory_documents SET metadata = $2, updated_at = NOW() WHERE id = $1",
            &[&id, &metadata],
        )
        .await
        .map_err(|e| WorkspaceError::SearchFailed {
            reason: format!("Failed to update metadata: {e}"),
        })?;
        Ok(())
    }

    pub async fn find_config_documents(
        &self,
        user_id: &str,
        agent_id: Option<Uuid>,
    ) -> Result<Vec<MemoryDocument>, WorkspaceError> {
        let conn = self.conn().await?;
        let rows = conn
            .query(
                r#"
                SELECT id, user_id, agent_id, path, content,
                       created_at, updated_at, metadata
                FROM memory_documents
                WHERE user_id = $1 AND agent_id IS NOT DISTINCT FROM $2
                  AND (path LIKE '%/.config' OR path = '.config')
                ORDER BY path
                "#,
                &[&user_id, &agent_id],
            )
            .await
            .map_err(|e| WorkspaceError::SearchFailed {
                reason: format!("Failed to find config documents: {e}"),
            })?;
        Ok(rows.iter().map(|r| self.row_to_document(r)).collect())
    }

    // ==================== Versioning ====================

    pub async fn save_version(
        &self,
        document_id: Uuid,
        content: &str,
        content_hash: &str,
        changed_by: Option<&str>,
    ) -> Result<i32, WorkspaceError> {
        let mut conn = self.conn().await?;

        // Use a transaction to prevent concurrent writers from allocating
        // the same version number. Lock the parent document row to serialize
        // concurrent version writes.
        let tx = conn
            .transaction()
            .await
            .map_err(|e| WorkspaceError::SearchFailed {
                reason: format!("Failed to start transaction: {e}"),
            })?;

        tx.execute(
            "SELECT 1 FROM memory_documents WHERE id = $1 FOR UPDATE",
            &[&document_id],
        )
        .await
        .map_err(|e| WorkspaceError::SearchFailed {
            reason: format!("Failed to lock document for versioning: {e}"),
        })?;

        let row = tx
            .query_one(
                "SELECT COALESCE(MAX(version), 0) + 1 AS next_version \
                 FROM memory_document_versions WHERE document_id = $1",
                &[&document_id],
            )
            .await
            .map_err(|e| WorkspaceError::SearchFailed {
                reason: format!("Failed to get next version number: {e}"),
            })?;
        let next_version: i32 = row.get(0);

        tx.execute(
            r#"
            INSERT INTO memory_document_versions
                (id, document_id, version, content, content_hash, changed_by)
            VALUES (gen_random_uuid(), $1, $2, $3, $4, $5)
            "#,
            &[
                &document_id,
                &next_version,
                &content,
                &content_hash,
                &changed_by,
            ],
        )
        .await
        .map_err(|e| WorkspaceError::SearchFailed {
            reason: format!("Failed to save version: {e}"),
        })?;

        tx.commit()
            .await
            .map_err(|e| WorkspaceError::SearchFailed {
                reason: format!("Failed to commit version: {e}"),
            })?;

        Ok(next_version)
    }

    pub async fn get_version(
        &self,
        document_id: Uuid,
        version: i32,
    ) -> Result<DocumentVersion, WorkspaceError> {
        let conn = self.conn().await?;
        let row = conn
            .query_opt(
                r#"
                SELECT id, document_id, version, content, content_hash,
                       created_at, changed_by
                FROM memory_document_versions
                WHERE document_id = $1 AND version = $2
                "#,
                &[&document_id, &version],
            )
            .await
            .map_err(|e| WorkspaceError::SearchFailed {
                reason: format!("Failed to get version: {e}"),
            })?
            .ok_or(WorkspaceError::VersionNotFound {
                document_id,
                version,
            })?;
        Ok(DocumentVersion {
            id: row.get(0),
            document_id: row.get(1),
            version: row.get(2),
            content: row.get(3),
            content_hash: row.get(4),
            created_at: row.get(5),
            changed_by: row.get(6),
        })
    }

    pub async fn list_versions(
        &self,
        document_id: Uuid,
        limit: i64,
    ) -> Result<Vec<VersionSummary>, WorkspaceError> {
        let conn = self.conn().await?;
        let rows = conn
            .query(
                r#"
                SELECT version, content_hash, created_at, changed_by
                FROM memory_document_versions
                WHERE document_id = $1
                ORDER BY version DESC
                LIMIT $2
                "#,
                &[&document_id, &limit],
            )
            .await
            .map_err(|e| WorkspaceError::SearchFailed {
                reason: format!("Failed to list versions: {e}"),
            })?;
        Ok(rows
            .iter()
            .map(|row| VersionSummary {
                version: row.get(0),
                content_hash: row.get(1),
                created_at: row.get(2),
                changed_by: row.get(3),
            })
            .collect())
    }

    pub async fn get_latest_version_number(
        &self,
        document_id: Uuid,
    ) -> Result<Option<i32>, WorkspaceError> {
        let conn = self.conn().await?;
        let row = conn
            .query_one(
                "SELECT MAX(version) FROM memory_document_versions WHERE document_id = $1",
                &[&document_id],
            )
            .await
            .map_err(|e| WorkspaceError::SearchFailed {
                reason: format!("Failed to get latest version number: {e}"),
            })?;
        Ok(row.get(0))
    }

    pub async fn prune_versions(
        &self,
        document_id: Uuid,
        keep_count: i32,
    ) -> Result<u64, WorkspaceError> {
        let conn = self.conn().await?;
        let result = conn
            .execute(
                r#"
                DELETE FROM memory_document_versions
                WHERE document_id = $1
                  AND version NOT IN (
                      SELECT version FROM memory_document_versions
                      WHERE document_id = $1
                      ORDER BY version DESC
                      LIMIT $2
                  )
                "#,
                &[&document_id, &(keep_count as i64)],
            )
            .await
            .map_err(|e| WorkspaceError::SearchFailed {
                reason: format!("Failed to prune versions: {e}"),
            })?;
        Ok(result)
    }
}

/// Serialize per-document chunk replacement for the life of a transaction.
///
/// Two writers racing a DELETE+INSERT chunk replacement for the same
/// `document_id` (e.g. concurrent `append()` calls that both reindex) would
/// otherwise interleave and lose on the `unique_chunk_per_doc` index with a
/// 500 surfaced to the caller (goal-25 stress finding F1). The advisory lock
/// is keyed on a hash of the document id, so only writers touching the SAME
/// document wait for each other; unrelated documents proceed in parallel.
/// Locks taken this way are released automatically at transaction end.
///
/// libSQL note: the libSQL backend relies on SQLite's single-writer
/// serialization instead; this helper is PostgreSQL-only.
async fn lock_document_chunks(
    tx: &tokio_postgres::Transaction<'_>,
    document_id: Uuid,
) -> Result<(), WorkspaceError> {
    tx.execute(
        "SELECT pg_advisory_xact_lock(hashtextextended($1::text, 0))",
        &[&document_id.to_string()],
    )
    .await
    .map_err(|e| chunk_statement_error("Failed to lock document chunks", e))?;
    Ok(())
}

/// Build a relaxed `to_tsquery` OR-expression from a query's alphanumeric
/// terms for the FTS second pass.
///
/// Only `[a-z0-9]+` terms reach `to_tsquery`, so no query-operator syntax
/// (`&`, `|`, `!`, `(`, `"`, ...) can be injected through user text. Terms
/// are deduplicated and capped to bound the expression. Returns `None` when
/// the query has no usable terms, in which case the strict pass result
/// stands.
fn fts_or_query(query: &str) -> Option<String> {
    let terms: std::collections::BTreeSet<String> = query
        .split(|c: char| !c.is_alphanumeric())
        .filter(|term| term.len() >= 2)
        .map(|term| term.to_lowercase())
        .collect();
    if terms.is_empty() {
        return None;
    }
    Some(terms.into_iter().take(24).collect::<Vec<_>>().join(" | "))
}

#[cfg(test)]
#[test]
fn only_lock_specific_sqlstates_report_workspace_contention() {
    use tokio_postgres::error::SqlState;

    assert_eq!(
        lock_cause(&SqlState::from_code("55P03")),
        Some("lock not available")
    );
    assert_eq!(
        lock_cause(&SqlState::from_code("40P01")),
        Some("deadlock detected")
    );
    for code in ["40001", "23505", "57014"] {
        assert_eq!(lock_cause(&SqlState::from_code(code)), None, "{code}");
    }
}

#[cfg(test)]
mod fts_or_query_tests {
    use super::*;

    #[test]
    fn builds_or_expression_from_terms() {
        assert_eq!(
            fts_or_query("scheduler dispatch audit"),
            Some("audit | dispatch | scheduler".to_string())
        );
    }

    #[test]
    fn sanitizes_operator_characters() {
        // tsquery operator syntax in user text must not survive: the `&`,
        // `|`, `!`, and parens are split away as non-alphanumeric.
        assert_eq!(
            fts_or_query("foo & (bar) !baz | qux"),
            Some("bar | baz | foo | qux".to_string())
        );
    }

    #[test]
    fn drops_single_character_terms() {
        assert_eq!(fts_or_query("a b cd"), Some("cd".to_string()));
    }

    #[test]
    fn empty_for_no_usable_terms() {
        assert_eq!(fts_or_query(""), None);
        assert_eq!(fts_or_query("... !!! ---"), None);
        assert_eq!(fts_or_query("x y z"), None);
    }

    #[test]
    fn deduplicates_and_caps_terms() {
        let query = "alpha beta gamma delta epsilon zeta";
        assert_eq!(
            fts_or_query(query),
            Some("alpha | beta | delta | epsilon | gamma | zeta".to_string())
        );
        let many = (0..60)
            .map(|i| format!("term{i:02}"))
            .collect::<Vec<_>>()
            .join(" ");
        let built = fts_or_query(&many).expect("terms exist");
        assert_eq!(built.split(" | ").count(), 24);
    }
}
