//! Database abstraction layer.
//!
//! Provides a backend-agnostic `Database` trait that unifies all persistence
//! operations. Two implementations exist behind feature flags:
//!
//! - `postgres` (default): Uses `deadpool-postgres` + `tokio-postgres`
//! - `libsql`: Uses libSQL (Turso's SQLite fork) for embedded/edge deployment
//!
//! The existing `Store`, `Repository`, `SecretsStore`, and `WasmToolStore`
//! types become thin wrappers that delegate to `Arc<dyn Database>`.

#[cfg(feature = "postgres")]
pub mod postgres;

#[cfg(feature = "postgres")]
pub mod tls;

#[cfg(feature = "postgres")]
pub mod tls_kex;

#[cfg(feature = "libsql")]
pub mod libsql;

#[cfg(feature = "libsql")]
pub mod libsql_migrations;

pub mod recording;

use std::collections::HashMap;
use std::sync::Arc;

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use rust_decimal::Decimal;
use uuid::Uuid;

use crate::agent::BrokenTool;
use crate::agent::routine::{Routine, RoutineRun, RunStatus};
use crate::context::{ActionRecord, JobContext, JobState};
use crate::error::DatabaseError;
use crate::error::WorkspaceError;
use crate::history::{
    AgentJobRecord, AgentJobSummary, ConversationMessage, ConversationSummary, JobEventRecord,
    LlmCallRecord, MessageCursor, SandboxJobRecord, SandboxJobSummary, SettingRow,
};
use crate::workspace::{MemoryChunk, MemoryDocument, WorkspaceEntry, WorkspaceFileContent};
use crate::workspace::{SearchConfig, SearchResult};

/// Create a database backend from configuration, run migrations, and return it.
///
/// This is the shared helper for CLI commands and other call sites that need
/// a simple `Arc<dyn Database>` without retaining backend-specific handles
/// (e.g., `pg_pool` or `libsql_conn` for the secrets store). The main agent
/// startup in `main.rs` uses its own initialization block because it also
/// captures those backend-specific handles.
pub async fn connect_from_config(
    config: &crate::config::DatabaseConfig,
) -> Result<Arc<dyn Database>, DatabaseError> {
    let (db, _handles) = connect_with_handles(config).await?;
    Ok(db)
}

/// Backend-specific handles retained after database connection.
///
/// These are needed by satellite stores (e.g., `SecretsStore`) that require
/// a backend-specific handle rather than the generic `Arc<dyn Database>`.
#[derive(Default)]
pub struct DatabaseHandles {
    #[cfg(feature = "postgres")]
    pub pg_pool: Option<deadpool_postgres::Pool>,
    #[cfg(feature = "libsql")]
    pub libsql_db: Option<Arc<::libsql::Database>>,
}

/// Connect to the database, run migrations, and return both the generic
/// `Database` trait object and the backend-specific handles.
pub async fn connect_with_handles(
    config: &crate::config::DatabaseConfig,
) -> Result<(Arc<dyn Database>, DatabaseHandles), DatabaseError> {
    let mut handles = DatabaseHandles::default();

    match config.backend {
        #[cfg(feature = "libsql")]
        crate::config::DatabaseBackend::LibSql => {
            use secrecy::ExposeSecret as _;

            let default_path = crate::config::default_libsql_path();
            let db_path = config.libsql_path.as_deref().unwrap_or(&default_path);

            let backend = libsql::LibSqlBackend::from_config_parts(
                db_path,
                config.libsql_url.as_deref(),
                config.libsql_auth_token.as_ref().map(|t| t.expose_secret()),
            )
            .await?;
            backend.run_migrations().await?;
            tracing::debug!("libSQL database connected and migrations applied");

            handles.libsql_db = Some(backend.shared_db());

            Ok((Arc::new(backend) as Arc<dyn Database>, handles))
        }
        #[cfg(feature = "postgres")]
        crate::config::DatabaseBackend::Postgres => {
            let pg = postgres::PgBackend::new(config)
                .await
                .map_err(|e| DatabaseError::Pool(e.to_string()))?;
            pg.run_migrations().await?;
            tracing::info!("PostgreSQL database connected and migrations applied");

            handles.pg_pool = Some(pg.pool());

            Ok((Arc::new(pg) as Arc<dyn Database>, handles))
        }
        #[allow(unreachable_patterns)]
        _ => Err(DatabaseError::Pool(format!(
            "Database backend '{}' is not available. Rebuild with the appropriate feature flag.",
            config.backend
        ))),
    }
}

/// Create a secrets store from database and secrets configuration.
///
/// This is the shared factory for CLI commands and other call sites that need
/// a `SecretsStore` without going through the full `AppBuilder`. Mirrors the
/// pattern of [`connect_from_config`] but returns a secrets-specific store.
pub async fn create_secrets_store(
    config: &crate::config::DatabaseConfig,
    crypto: Arc<crate::secrets::SecretsCrypto>,
) -> Result<Arc<dyn crate::secrets::SecretsStore + Send + Sync>, DatabaseError> {
    match config.backend {
        #[cfg(feature = "libsql")]
        crate::config::DatabaseBackend::LibSql => {
            use secrecy::ExposeSecret as _;

            let default_path = crate::config::default_libsql_path();
            let db_path = config.libsql_path.as_deref().unwrap_or(&default_path);

            let backend = libsql::LibSqlBackend::from_config_parts(
                db_path,
                config.libsql_url.as_deref(),
                config.libsql_auth_token.as_ref().map(|t| t.expose_secret()),
            )
            .await?;
            backend.run_migrations().await?;

            Ok(Arc::new(crate::secrets::LibSqlSecretsStore::new(
                backend.shared_db(),
                crypto,
            )))
        }
        #[cfg(feature = "postgres")]
        crate::config::DatabaseBackend::Postgres => {
            let pg = postgres::PgBackend::new(config)
                .await
                .map_err(|e| DatabaseError::Pool(e.to_string()))?;
            pg.run_migrations().await?;

            Ok(Arc::new(crate::secrets::PostgresSecretsStore::new(
                pg.pool(),
                crypto,
            )))
        }
        #[allow(unreachable_patterns)]
        _ => Err(DatabaseError::Pool(format!(
            "Database backend '{}' is not available for secrets. Rebuild with the appropriate feature flag.",
            config.backend
        ))),
    }
}

// ==================== Wizard / testing helpers ====================

/// Connect to the database WITHOUT running migrations, validating
/// prerequisites when applicable (PostgreSQL version, pgvector).
///
/// Returns both the `Database` trait object and backend-specific handles.
/// Used by the wizard to test connectivity before committing — call
/// [`Database::run_migrations`] on the returned trait object when ready.
pub async fn connect_without_migrations(
    config: &crate::config::DatabaseConfig,
) -> Result<(Arc<dyn Database>, DatabaseHandles), DatabaseError> {
    let mut handles = DatabaseHandles::default();

    match config.backend {
        #[cfg(feature = "libsql")]
        crate::config::DatabaseBackend::LibSql => {
            use secrecy::ExposeSecret as _;

            let default_path = crate::config::default_libsql_path();
            let db_path = config.libsql_path.as_deref().unwrap_or(&default_path);

            let backend = libsql::LibSqlBackend::from_config_parts(
                db_path,
                config.libsql_url.as_deref(),
                config.libsql_auth_token.as_ref().map(|t| t.expose_secret()),
            )
            .await?;

            handles.libsql_db = Some(backend.shared_db());

            Ok((Arc::new(backend) as Arc<dyn Database>, handles))
        }
        #[cfg(feature = "postgres")]
        crate::config::DatabaseBackend::Postgres => {
            let pg = postgres::PgBackend::new(config)
                .await
                .map_err(|e| DatabaseError::Pool(e.to_string()))?;

            handles.pg_pool = Some(pg.pool());

            // Validate PostgreSQL prerequisites (version, pgvector)
            validate_postgres(&pg.pool()).await?;

            Ok((Arc::new(pg) as Arc<dyn Database>, handles))
        }
        #[allow(unreachable_patterns)]
        _ => Err(DatabaseError::Pool(format!(
            "Database backend '{}' is not available. Rebuild with the appropriate feature flag.",
            config.backend
        ))),
    }
}

/// Validate PostgreSQL prerequisites (version >= 15, pgvector available).
///
/// Returns `Ok(())` if all prerequisites are met, or a `DatabaseError`
/// with a user-facing message describing the issue.
#[cfg(feature = "postgres")]
async fn validate_postgres(pool: &deadpool_postgres::Pool) -> Result<(), DatabaseError> {
    let client = pool
        .get()
        .await
        .map_err(|e| DatabaseError::Pool(format!("Failed to connect: {}", e)))?;

    // Check PostgreSQL server version (need 15+ for pgvector).
    let version_row = client
        .query_one("SHOW server_version", &[])
        .await
        .map_err(|e| DatabaseError::Query(format!("Failed to query server version: {}", e)))?;
    let version_str: &str = version_row.get(0);
    let major_version = version_str
        .split('.')
        .next()
        .and_then(|v| v.parse::<u32>().ok())
        .ok_or_else(|| {
            DatabaseError::Pool(format!(
                "Could not parse PostgreSQL version from '{}'. \
                 Expected a numeric major version (e.g., '15.2').",
                version_str
            ))
        })?;

    const MIN_PG_MAJOR_VERSION: u32 = 15;

    if major_version < MIN_PG_MAJOR_VERSION {
        return Err(DatabaseError::Pool(format!(
            "PostgreSQL {} detected. LunarWing requires PostgreSQL {} or later \
             for pgvector support.\n\
             Upgrade: https://www.postgresql.org/download/",
            version_str, MIN_PG_MAJOR_VERSION
        )));
    }

    // Check if pgvector extension is available.
    let pgvector_row = client
        .query_opt(
            "SELECT 1 FROM pg_available_extensions WHERE name = 'vector'",
            &[],
        )
        .await
        .map_err(|e| {
            DatabaseError::Query(format!("Failed to check pgvector availability: {}", e))
        })?;

    if pgvector_row.is_none() {
        return Err(DatabaseError::Pool(format!(
            "pgvector extension not found on your PostgreSQL server.\n\n\
             Install it:\n  \
             macOS:   brew install pgvector\n  \
             Ubuntu:  apt install postgresql-{0}-pgvector\n  \
             Docker:  use the pgvector/pgvector:pg{0} image\n  \
             Source:  https://github.com/pgvector/pgvector#installation\n\n\
             Then restart PostgreSQL and re-run: lunarwing onboard",
            major_version
        )));
    }

    Ok(())
}

// ==================== User management record types ====================

/// A registered user.
#[derive(Debug, Clone)]
pub struct UserRecord {
    /// User identifier (string, matches existing `user_id` throughout the codebase).
    pub id: String,
    pub email: Option<String>,
    pub display_name: String,
    /// `active`, `suspended`, or `deactivated`.
    pub status: String,
    /// `admin` or `member`.
    pub role: String,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
    pub last_login_at: Option<DateTime<Utc>>,
    /// Who created/invited this user (nullable for bootstrap users).
    pub created_by: Option<String>,
    pub metadata: serde_json::Value,
}

/// An API token for authenticating requests (hash stored, never plaintext).
#[derive(Debug, Clone)]
pub struct ApiTokenRecord {
    pub id: Uuid,
    pub user_id: String,
    /// Human label (e.g. "my-laptop", "ci-bot").
    pub name: String,
    /// First 8 hex chars of the plaintext token for display/identification.
    pub token_prefix: String,
    pub expires_at: Option<DateTime<Utc>>,
    pub last_used_at: Option<DateTime<Utc>>,
    pub created_at: DateTime<Utc>,
    /// Soft-revoke timestamp. Non-null means revoked.
    pub revoked_at: Option<DateTime<Utc>>,
}

// ==================== User identity record types ====================

/// A linked external identity from an OAuth/social login provider.
#[derive(Debug, Clone)]
pub struct UserIdentityRecord {
    pub id: Uuid,
    pub user_id: String,
    /// Provider name (e.g. `google`, `github`, `apple`, `near`, `email`).
    pub provider: String,
    /// Provider-specific unique user identifier (Google `sub`, GitHub user ID, etc.).
    pub provider_user_id: String,
    pub email: Option<String>,
    pub email_verified: bool,
    pub display_name: Option<String>,
    pub avatar_url: Option<String>,
    /// Raw JSON profile payload from the provider for debugging/auditing.
    pub raw_profile: serde_json::Value,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

// ==================== Sub-traits ====================
//
// Each sub-trait groups related persistence methods. The `Database` supertrait
// combines them all, so existing `Arc<dyn Database>` consumers keep working.
// Leaf consumers can depend on a specific sub-trait instead.

/// Derive a stable conversation UUID from a channel-specific scope string.
///
/// If `scope` is already a valid UUID, returns it directly. Otherwise
/// generates a deterministic UUID v5 from a length-prefixed seed of
/// `(channel, user_id, scope)`. The length prefix prevents collisions
/// between inputs that share a delimiter.
pub fn scoped_conversation_id(channel: &str, user_id: &str, scope: &str) -> Uuid {
    if let Ok(uuid) = Uuid::parse_str(scope) {
        return uuid;
    }
    let mut seed = Vec::new();
    seed.extend_from_slice(&(channel.len() as u32).to_le_bytes());
    seed.extend_from_slice(channel.as_bytes());
    seed.extend_from_slice(&(user_id.len() as u32).to_le_bytes());
    seed.extend_from_slice(user_id.as_bytes());
    seed.extend_from_slice(&(scope.len() as u32).to_le_bytes());
    seed.extend_from_slice(scope.as_bytes());
    Uuid::new_v5(&Uuid::NAMESPACE_OID, &seed)
}

#[async_trait]
pub trait ConversationStore: Send + Sync {
    async fn create_conversation(
        &self,
        channel: &str,
        user_id: &str,
        thread_id: Option<&str>,
    ) -> Result<Uuid, DatabaseError>;
    async fn touch_conversation(&self, id: Uuid) -> Result<(), DatabaseError>;
    async fn add_conversation_message(
        &self,
        conversation_id: Uuid,
        role: &str,
        content: &str,
    ) -> Result<Uuid, DatabaseError>;
    /// Insert using a preallocated row identity, e.g. a notice already broadcast
    /// to clients. Duplicate identities fail rather than replacing history.
    async fn add_conversation_message_with_id(
        &self,
        conversation_id: Uuid,
        id: Uuid,
        role: &str,
        content: &str,
    ) -> Result<Uuid, DatabaseError>;
    /// Insert a message only if the conversation has zero messages.
    /// Returns `Ok(true)` if the message was inserted, `Ok(false)` if skipped.
    async fn add_conversation_message_if_empty(
        &self,
        conversation_id: Uuid,
        role: &str,
        content: &str,
    ) -> Result<bool, DatabaseError>;
    async fn ensure_conversation(
        &self,
        id: Uuid,
        channel: &str,
        user_id: &str,
        thread_id: Option<&str>,
        source_channel: Option<&str>,
    ) -> Result<bool, DatabaseError>;
    async fn list_conversations_with_preview(
        &self,
        user_id: &str,
        channel: &str,
        limit: i64,
    ) -> Result<Vec<ConversationSummary>, DatabaseError>;
    async fn list_conversations_all_channels(
        &self,
        user_id: &str,
        limit: i64,
    ) -> Result<Vec<ConversationSummary>, DatabaseError>;
    async fn get_or_create_routine_conversation(
        &self,
        routine_id: Uuid,
        routine_name: &str,
        user_id: &str,
    ) -> Result<Uuid, DatabaseError>;
    /// Read-only lookup for an existing routine conversation. Returns `None`
    /// if the routine has never executed (no conversation created yet).
    async fn find_routine_conversation(
        &self,
        routine_id: Uuid,
        user_id: &str,
    ) -> Result<Option<Uuid>, DatabaseError>;
    async fn get_or_create_heartbeat_conversation(
        &self,
        user_id: &str,
    ) -> Result<Uuid, DatabaseError>;
    async fn get_or_create_assistant_conversation(
        &self,
        user_id: &str,
        channel: &str,
    ) -> Result<Uuid, DatabaseError>;
    async fn create_conversation_with_metadata(
        &self,
        channel: &str,
        user_id: &str,
        metadata: &serde_json::Value,
    ) -> Result<Uuid, DatabaseError>;
    async fn list_conversation_messages_paginated(
        &self,
        conversation_id: Uuid,
        before: Option<MessageCursor>,
        limit: i64,
    ) -> Result<(Vec<ConversationMessage>, bool), DatabaseError>;
    async fn update_conversation_metadata_field(
        &self,
        id: Uuid,
        key: &str,
        value: &serde_json::Value,
    ) -> Result<(), DatabaseError>;
    async fn get_conversation_metadata(
        &self,
        id: Uuid,
    ) -> Result<Option<serde_json::Value>, DatabaseError>;
    async fn list_conversation_messages(
        &self,
        conversation_id: Uuid,
    ) -> Result<Vec<ConversationMessage>, DatabaseError>;
    async fn conversation_belongs_to_user(
        &self,
        conversation_id: Uuid,
        user_id: &str,
    ) -> Result<bool, DatabaseError>;
    /// Get the source_channel for a conversation (the channel that created it).
    async fn get_conversation_source_channel(
        &self,
        conversation_id: Uuid,
    ) -> Result<Option<String>, DatabaseError>;

    /// Get or create a conversation scoped to a channel-specific identifier.
    ///
    /// When the scope is a valid UUID, it is used directly (passthrough).
    /// Otherwise a stable UUID v5 is derived from `(channel, user_id, scope)`
    /// so that non-UUID scopes (XMPP room JIDs, WeeChat buffers, etc.) get
    /// their own persistent conversation. The original scope string is stored
    /// in the `thread_id` column for traceability.
    ///
    /// Fails when the resolved conversation exists but belongs to a different
    /// user or channel: a caller-supplied UUID scope is not proof of
    /// ownership, and returning the id anyway would let the caller read and
    /// append to someone else's history (WI#442 F7). The error is `NotFound`
    /// so the failure does not confirm the conversation exists.
    async fn get_or_create_scoped_conversation(
        &self,
        channel: &str,
        user_id: &str,
        scope: &str,
    ) -> Result<Uuid, DatabaseError> {
        let conv_id = scoped_conversation_id(channel, user_id, scope);
        let ensured = self
            .ensure_conversation(conv_id, channel, user_id, Some(scope), Some(channel))
            .await?;
        if !ensured {
            return Err(DatabaseError::NotFound {
                entity: "conversation".to_string(),
                id: conv_id.to_string(),
            });
        }
        Ok(conv_id)
    }
}

#[async_trait]
pub trait JobStore: Send + Sync {
    async fn save_job(&self, ctx: &JobContext) -> Result<(), DatabaseError>;
    async fn get_job(&self, id: Uuid) -> Result<Option<JobContext>, DatabaseError>;
    async fn update_job_status(
        &self,
        id: Uuid,
        status: JobState,
        failure_reason: Option<&str>,
    ) -> Result<(), DatabaseError>;
    /// Cancel a never-started local dispatch only while its row is pending.
    /// The check and write must be atomic: an earlier attempt may have landed
    /// even when the scheduler timed out waiting for its acknowledgement.
    /// Returns false if the row is absent or no longer eligible.
    async fn cancel_pending_dispatch(
        &self,
        id: Uuid,
        reason: &str,
        completed_at: DateTime<Utc>,
    ) -> Result<bool, DatabaseError>;
    async fn mark_job_stuck(&self, id: Uuid) -> Result<(), DatabaseError>;
    async fn get_stuck_jobs(&self) -> Result<Vec<Uuid>, DatabaseError>;
    async fn list_agent_jobs(&self) -> Result<Vec<AgentJobRecord>, DatabaseError>;
    async fn list_agent_jobs_for_user(
        &self,
        user_id: &str,
    ) -> Result<Vec<AgentJobRecord>, DatabaseError>;
    async fn agent_job_summary(&self) -> Result<AgentJobSummary, DatabaseError>;
    async fn agent_job_summary_for_user(
        &self,
        user_id: &str,
    ) -> Result<AgentJobSummary, DatabaseError>;
    /// Get the failure reason for a single agent job (O(1) lookup).
    async fn get_agent_job_failure_reason(&self, id: Uuid)
    -> Result<Option<String>, DatabaseError>;
    async fn save_action(&self, job_id: Uuid, action: &ActionRecord) -> Result<(), DatabaseError>;
    async fn get_job_actions(&self, job_id: Uuid) -> Result<Vec<ActionRecord>, DatabaseError>;
    async fn record_llm_call(&self, record: &LlmCallRecord<'_>) -> Result<Uuid, DatabaseError>;
    async fn save_estimation_snapshot(
        &self,
        job_id: Uuid,
        category: &str,
        tool_names: &[String],
        estimated_cost: Decimal,
        estimated_time_secs: i32,
        estimated_value: Decimal,
    ) -> Result<Uuid, DatabaseError>;
    async fn update_estimation_actuals(
        &self,
        id: Uuid,
        actual_cost: Decimal,
        actual_time_secs: i32,
        actual_value: Option<Decimal>,
    ) -> Result<(), DatabaseError>;
}

#[async_trait]
pub trait SandboxStore: Send + Sync {
    async fn save_sandbox_job(&self, job: &SandboxJobRecord) -> Result<(), DatabaseError>;
    async fn get_sandbox_job(&self, id: Uuid) -> Result<Option<SandboxJobRecord>, DatabaseError>;
    async fn list_sandbox_jobs(&self) -> Result<Vec<SandboxJobRecord>, DatabaseError>;
    async fn update_sandbox_job_status(
        &self,
        id: Uuid,
        status: &str,
        success: Option<bool>,
        message: Option<&str>,
        started_at: Option<DateTime<Utc>>,
        completed_at: Option<DateTime<Utc>>,
    ) -> Result<(), DatabaseError>;
    /// Terminal write that only lands while the row is still non-terminal.
    ///
    /// WI#1262: several writers race to finish a sandbox job — the `/complete`
    /// callback, the cancel path, the unreported-exit watcher and the deferred
    /// waiter. An unconditional write from the last of them would overwrite an
    /// already-persisted outcome (and could turn an observation timeout into a
    /// terminal one). Returns whether a row was actually updated, so callers
    /// can log a lost race instead of assuming they wrote the final state.
    async fn update_sandbox_job_status_if_active(
        &self,
        id: Uuid,
        status: &str,
        success: Option<bool>,
        message: Option<&str>,
        started_at: Option<DateTime<Utc>>,
        completed_at: Option<DateTime<Utc>>,
    ) -> Result<bool, DatabaseError>;
    async fn cleanup_stale_sandbox_jobs(&self) -> Result<u64, DatabaseError>;
    async fn sandbox_job_summary(&self) -> Result<SandboxJobSummary, DatabaseError>;
    async fn list_sandbox_jobs_for_user(
        &self,
        user_id: &str,
    ) -> Result<Vec<SandboxJobRecord>, DatabaseError>;
    async fn sandbox_job_summary_for_user(
        &self,
        user_id: &str,
    ) -> Result<SandboxJobSummary, DatabaseError>;
    async fn sandbox_job_belongs_to_user(
        &self,
        job_id: Uuid,
        user_id: &str,
    ) -> Result<bool, DatabaseError>;
    async fn update_sandbox_job_mode(&self, id: Uuid, mode: &str) -> Result<(), DatabaseError>;
    async fn get_sandbox_job_mode(&self, id: Uuid) -> Result<Option<String>, DatabaseError>;
    async fn save_job_event(
        &self,
        job_id: Uuid,
        event_type: &str,
        data: &serde_json::Value,
    ) -> Result<(), DatabaseError>;
    async fn list_job_events(
        &self,
        job_id: Uuid,
        limit: Option<i64>,
    ) -> Result<Vec<JobEventRecord>, DatabaseError>;
    /// One bounded page of job events, oldest-first within the page.
    ///
    /// `before` is an exclusive cursor on the database row `id`; `None` starts
    /// at the newest rows. Every read of a job's history over HTTP must go
    /// through this bounded page rather than [`SandboxStore::list_job_events`]
    /// with `None`, which materializes the job's whole lifetime (WI#1223).
    async fn list_job_events_before(
        &self,
        job_id: Uuid,
        before: Option<i64>,
        limit: i64,
    ) -> Result<Vec<JobEventRecord>, DatabaseError>;
    /// List one cron mission's persisted tick rows, newest first (WI#370
    /// retention). Ticks are identified by the supervisor-authored prompt
    /// title prefix — the row and its marker are written by the same INSERT,
    /// so the marker cannot lag the row — scoped to the mission worker's
    /// `job_mode` and the owning user: ordinary jobs and other missions'
    /// ticks are never returned.
    async fn list_cron_mission_ticks(
        &self,
        user_id: &str,
        job_mode: &str,
        title_prefix: &str,
    ) -> Result<Vec<SandboxJobRecord>, DatabaseError>;
    /// Delete one sandbox job row together with its `job_events` (WI#370
    /// retention). `job_events.job_id` references `agent_jobs(id)` with no
    /// `ON DELETE CASCADE`, so the events are deleted first — deleting the
    /// row first would violate the FK. Returns whether the job row existed.
    async fn delete_sandbox_job_cascade(&self, job_id: Uuid) -> Result<bool, DatabaseError>;
}

#[async_trait]
pub trait RoutineStore: Send + Sync {
    async fn create_routine(&self, routine: &Routine) -> Result<(), DatabaseError>;
    async fn get_routine(&self, id: Uuid) -> Result<Option<Routine>, DatabaseError>;
    async fn get_routine_by_name(
        &self,
        user_id: &str,
        name: &str,
    ) -> Result<Option<Routine>, DatabaseError>;
    async fn list_routines(&self, user_id: &str) -> Result<Vec<Routine>, DatabaseError>;
    async fn list_all_routines(&self) -> Result<Vec<Routine>, DatabaseError>;
    async fn list_event_routines(&self) -> Result<Vec<Routine>, DatabaseError>;
    async fn list_due_cron_routines(&self) -> Result<Vec<Routine>, DatabaseError>;
    async fn update_routine(&self, routine: &Routine) -> Result<(), DatabaseError>;
    async fn update_routine_runtime(
        &self,
        id: Uuid,
        last_run_at: DateTime<Utc>,
        next_fire_at: Option<DateTime<Utc>>,
        run_count: u64,
        consecutive_failures: u32,
        state: &serde_json::Value,
    ) -> Result<(), DatabaseError>;
    async fn delete_routine(&self, id: Uuid) -> Result<bool, DatabaseError>;
    async fn create_routine_run(&self, run: &RoutineRun) -> Result<(), DatabaseError>;
    async fn complete_routine_run(
        &self,
        id: Uuid,
        status: RunStatus,
        result_summary: Option<&str>,
        tokens_used: Option<i32>,
    ) -> Result<(), DatabaseError>;
    async fn list_routine_runs(
        &self,
        routine_id: Uuid,
        limit: i64,
    ) -> Result<Vec<RoutineRun>, DatabaseError>;
    async fn count_running_routine_runs(&self, routine_id: Uuid) -> Result<i64, DatabaseError>;
    async fn count_running_routine_runs_batch(
        &self,
        routine_ids: &[Uuid],
    ) -> Result<HashMap<Uuid, i64>, DatabaseError>;

    /// Fetch the last run status for multiple routines in a single query.
    /// Returns a map from routine_id to its most recent RunStatus.
    /// Routines with no runs are omitted from the result.
    async fn batch_get_last_run_status(
        &self,
        routine_ids: &[Uuid],
    ) -> Result<HashMap<Uuid, RunStatus>, DatabaseError>;

    async fn link_routine_run_to_job(
        &self,
        run_id: Uuid,
        job_id: Uuid,
    ) -> Result<(), DatabaseError>;
    async fn get_webhook_routine_by_path(
        &self,
        path: &str,
        user_id: Option<&str>,
    ) -> Result<Option<Routine>, DatabaseError>;

    /// List routine runs that were dispatched as full_job but have not yet
    /// been finalized (status='running' with a linked job_id).
    async fn list_dispatched_routine_runs(&self) -> Result<Vec<RoutineRun>, DatabaseError>;

    /// List lightweight routine runs stuck in 'running' state
    /// (job_id IS NULL) with started_at before the given cutoff.
    async fn list_stuck_lightweight_runs(
        &self,
        cutoff: chrono::DateTime<chrono::Utc>,
    ) -> Result<Vec<RoutineRun>, DatabaseError>;
}

#[async_trait]
pub trait ToolFailureStore: Send + Sync {
    /// Record one failure for a tool, incrementing its accumulated count.
    /// A row is never retired here: the count keeps accumulating until a
    /// recovery action (`mark_tool_repaired`, `record_tool_success`) ends
    /// the incident.
    async fn record_tool_failure(
        &self,
        tool_name: &str,
        error_message: &str,
    ) -> Result<(), DatabaseError>;
    /// Every tool whose accumulated `error_count` is at least `threshold`.
    ///
    /// The failure count alone decides eligibility (work item #1267).
    /// `repaired_at` is repair *history*, not a filter: a repaired row has
    /// `error_count = 0` and drops out on its own, while post-repair
    /// failures stay visible — including on the first sweep after a restart
    /// with an already-accumulated row.
    async fn get_broken_tools(&self, threshold: i32) -> Result<Vec<BrokenTool>, DatabaseError>;
    /// End the current incident: stamp `repaired_at`, zero `error_count` so
    /// the row leaves selection, and zero `repair_attempts` so the incident
    /// that opens next gets its own repair budget. The old marker is kept as
    /// history.
    async fn mark_tool_repaired(&self, tool_name: &str) -> Result<(), DatabaseError>;
    async fn increment_repair_attempts(&self, tool_name: &str) -> Result<(), DatabaseError>;
    /// Clear a tool's accumulated failure state after a successful execution
    /// (last-known-good gate — a tool that just succeeded is not broken).
    /// Resets `error_count` and `repair_attempts` but preserves `repaired_at`
    /// and the failure timestamps for history.
    async fn record_tool_success(&self, tool_name: &str) -> Result<(), DatabaseError>;
    /// Reset every tool's repair-attempt counter. Called once at engine
    /// startup so each boot gets a fresh repair cycle instead of inheriting
    /// exhausted counters from the previous run. Returns the number of rows
    /// whose counter was non-zero.
    async fn reset_tool_repair_attempts(&self) -> Result<u64, DatabaseError>;
}

#[async_trait]
pub trait SettingsStore: Send + Sync {
    async fn get_setting(
        &self,
        user_id: &str,
        key: &str,
    ) -> Result<Option<serde_json::Value>, DatabaseError>;
    async fn get_setting_full(
        &self,
        user_id: &str,
        key: &str,
    ) -> Result<Option<SettingRow>, DatabaseError>;
    async fn set_setting(
        &self,
        user_id: &str,
        key: &str,
        value: &serde_json::Value,
    ) -> Result<(), DatabaseError>;
    /// Replace a setting only when its current value still matches `expected`.
    /// `None` matches an absent row.
    async fn compare_and_set_setting(
        &self,
        user_id: &str,
        key: &str,
        expected: Option<&serde_json::Value>,
        value: &serde_json::Value,
    ) -> Result<bool, DatabaseError>;
    async fn delete_setting(&self, user_id: &str, key: &str) -> Result<bool, DatabaseError>;
    async fn list_settings(&self, user_id: &str) -> Result<Vec<SettingRow>, DatabaseError>;
    async fn get_all_settings(
        &self,
        user_id: &str,
    ) -> Result<HashMap<String, serde_json::Value>, DatabaseError>;
    async fn set_all_settings(
        &self,
        user_id: &str,
        settings: &HashMap<String, serde_json::Value>,
    ) -> Result<(), DatabaseError>;
    async fn has_settings(&self, user_id: &str) -> Result<bool, DatabaseError>;
}

#[async_trait]
pub trait ReflexStore: Send + Sync {
    /// Find job descriptions that appear at least `min_count` times for a given user.
    /// Returns up to `limit` recurring patterns.
    async fn find_recurring_job_patterns(
        &self,
        user_id: &str,
        min_count: i32,
        limit: i32,
    ) -> Result<Vec<String>, DatabaseError>;

    /// Insert or update a reflex pattern mapping.
    ///
    /// On conflict (pattern already known), the row is (re)activated with the
    /// new `tool_name` and `compilation_attempts` is reset, so a successful
    /// build always supersedes earlier failed attempts.
    async fn upsert_reflex_pattern(
        &self,
        user_id: &str,
        normalized_pattern: &str,
        original_pattern: &str,
        tool_name: &str,
    ) -> Result<(), DatabaseError>;

    /// Look up a reflex pattern by normalized text.
    async fn get_reflex_pattern(
        &self,
        user_id: &str,
        normalized_pattern: &str,
    ) -> Result<Option<(String, String)>, DatabaseError>;

    /// List all reflex patterns for a user.
    async fn list_reflex_patterns(
        &self,
        user_id: &str,
    ) -> Result<Vec<ReflexPatternRecord>, DatabaseError>;

    /// Disable a reflex pattern by ID.
    async fn disable_reflex_pattern(&self, id: Uuid) -> Result<bool, DatabaseError>;

    /// Increment match counts and update timestamps for a batch of patterns.
    ///
    /// Implementations must use one backend batch/transaction and apply each
    /// delta additively. An empty batch is a no-op.
    async fn bump_reflex_pattern_matches(
        &self,
        hits: &[ReflexPatternHit],
    ) -> Result<(), DatabaseError>;

    /// Increment one pattern by one match.
    async fn bump_reflex_pattern_match(
        &self,
        user_id: &str,
        normalized_pattern: &str,
    ) -> Result<(), DatabaseError> {
        let hit = ReflexPatternHit {
            user_id: user_id.to_string(),
            normalized_pattern: normalized_pattern.to_string(),
            count: 1,
        };
        self.bump_reflex_pattern_matches(std::slice::from_ref(&hit))
            .await
    }

    /// Record a failed compilation attempt for a reflex pattern.
    ///
    /// Inserts the pattern with status `'failed'` when it is not yet known,
    /// otherwise increments `compilation_attempts`. If the count reaches
    /// `max_attempts`, the pattern is disabled (status set to `'disabled'`)
    /// so the compiler stops retrying it. A later successful build reactivates
    /// the row via `upsert_reflex_pattern`.
    async fn record_reflex_compilation_failure(
        &self,
        user_id: &str,
        normalized_pattern: &str,
        original_pattern: &str,
        tool_name: &str,
        max_attempts: i32,
    ) -> Result<(), DatabaseError>;

    /// Prune (auto-disable) reflex patterns that haven't been matched
    /// in the last `stale_after_days` days.
    ///
    /// Patterns with no `last_matched_at` use their `created_at` instead
    /// (newly created patterns that have never matched are subject to
    /// the same staleness window).
    ///
    /// When `dry_run` is true, returns the list of patterns that would
    /// be evicted without mutating the database.
    ///
    /// Returns the records that were (or would be) evicted.
    async fn prune_stale_reflex_patterns(
        &self,
        stale_after_days: i32,
        dry_run: bool,
    ) -> Result<Vec<ReflexPatternRecord>, DatabaseError>;

    /// Persist an embedding vector for a reflex pattern.
    async fn update_reflex_pattern_embedding(
        &self,
        user_id: &str,
        normalized_pattern: &str,
        embedding: &[f32],
        model: &str,
    ) -> Result<(), DatabaseError>;

    /// Find the most similar reflex patterns using vector similarity.
    /// Returns `(record, similarity_score)` pairs ordered by descending similarity.
    async fn semantic_search_reflex_patterns(
        &self,
        user_id: &str,
        query_embedding: &[f32],
        limit: i32,
    ) -> Result<Vec<(ReflexPatternRecord, f64)>, DatabaseError>;
}

/// Additive reflex match-count update used by write-behind batching.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReflexPatternHit {
    pub user_id: String,
    pub normalized_pattern: String,
    pub count: u64,
}

/// A persisted reflex pattern record.
#[derive(Debug, Clone)]
pub struct ReflexPatternRecord {
    pub id: Uuid,
    pub user_id: String,
    pub normalized_pattern: String,
    pub original_pattern: String,
    pub tool_name: String,
    pub match_count: i32,
    pub last_matched_at: Option<DateTime<Utc>>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
    pub status: String,
    pub compilation_attempts: i32,
    pub embedding: Option<Vec<f32>>,
    pub embedding_model: Option<String>,
}

/// Heartbeats prioritize recent writes. Boot walks a stable key so a failed
/// document cannot occupy the front of every subsequent batch.
#[derive(Clone, Copy, Debug)]
pub enum StaleIndexScan {
    Newest,
    Boot { after: Option<Uuid> },
}

impl StaleIndexScan {
    pub(crate) fn parameters(self) -> (bool, Option<Uuid>) {
        match self {
            Self::Newest => (true, None),
            Self::Boot { after } => (false, after),
        }
    }
}

#[async_trait]
pub trait WorkspaceStore: Send + Sync {
    async fn get_document_by_path(
        &self,
        user_id: &str,
        agent_id: Option<Uuid>,
        path: &str,
    ) -> Result<MemoryDocument, WorkspaceError>;
    async fn get_document_by_id(&self, id: Uuid) -> Result<MemoryDocument, WorkspaceError>;
    async fn get_or_create_document_by_path(
        &self,
        user_id: &str,
        agent_id: Option<Uuid>,
        path: &str,
    ) -> Result<MemoryDocument, WorkspaceError>;
    async fn update_document(&self, id: Uuid, content: &str) -> Result<(), WorkspaceError>;

    /// Atomically append content to a document, returning the new full content.
    ///
    /// If the document is empty, sets content directly. Otherwise concatenates
    /// with the given separator. The concatenation happens in SQL so concurrent
    /// appenders cannot lose writes.
    async fn append_document(
        &self,
        id: Uuid,
        content: &str,
        separator: &str,
    ) -> Result<String, WorkspaceError>;

    /// Atomically update a document's content and replace its chunks in a
    /// single transaction. This ensures search never sees new content with
    /// stale chunks (or vice versa).
    async fn update_document_and_replace_chunks(
        &self,
        id: Uuid,
        content: &str,
        chunks: &[(i32, String, Option<Vec<f32>>)],
    ) -> Result<(), WorkspaceError>;
    async fn delete_document_by_path(
        &self,
        user_id: &str,
        agent_id: Option<Uuid>,
        path: &str,
    ) -> Result<(), WorkspaceError>;
    async fn list_directory(
        &self,
        user_id: &str,
        agent_id: Option<Uuid>,
        directory: &str,
    ) -> Result<Vec<WorkspaceEntry>, WorkspaceError>;
    /// List bounded direct files whose names end with `suffix`.
    async fn list_files_limited(
        &self,
        user_id: &str,
        agent_id: Option<Uuid>,
        directory: &str,
        suffix: &str,
        limit: usize,
    ) -> Result<Vec<WorkspaceEntry>, WorkspaceError>;
    /// Fetch bounded direct files and their content in deterministic path order.
    async fn get_files_limited(
        &self,
        user_id: &str,
        agent_id: Option<Uuid>,
        directory: &str,
        suffix: &str,
        limit: usize,
        max_file_bytes: usize,
    ) -> Result<Vec<WorkspaceFileContent>, WorkspaceError>;
    async fn list_all_paths(
        &self,
        user_id: &str,
        agent_id: Option<Uuid>,
    ) -> Result<Vec<String>, WorkspaceError>;
    async fn list_documents(
        &self,
        user_id: &str,
        agent_id: Option<Uuid>,
    ) -> Result<Vec<MemoryDocument>, WorkspaceError>;
    async fn delete_chunks(&self, document_id: Uuid) -> Result<(), WorkspaceError>;
    async fn insert_chunk(
        &self,
        document_id: Uuid,
        chunk_index: i32,
        content: &str,
        embedding: Option<&[f32]>,
    ) -> Result<Uuid, WorkspaceError>;

    /// Atomically replace all chunks for a document in a single transaction.
    ///
    /// Deletes existing chunks and inserts the new set. Each entry in `chunks`
    /// is `(chunk_index, content, optional_embedding)`. Embeddings must be
    /// pre-computed by the caller so no network I/O occurs while the transaction
    /// is open.
    async fn replace_chunks(
        &self,
        document_id: Uuid,
        chunks: &[(i32, String, Option<Vec<f32>>)],
    ) -> Result<Vec<Uuid>, WorkspaceError>;
    async fn update_chunk_embedding(
        &self,
        chunk_id: Uuid,
        embedding: &[f32],
    ) -> Result<(), WorkspaceError>;
    async fn get_chunks_without_embeddings(
        &self,
        user_id: &str,
        agent_id: Option<Uuid>,
        limit: usize,
    ) -> Result<Vec<MemoryChunk>, WorkspaceError>;

    /// List document ids whose chunk projection is stale (content changed,
    /// chunks not rebuilt — `indexed_at IS NULL`). Used by the repair sweep
    /// that heals crash-stranded documents (WI#132 hardening item 2).
    ///
    /// A non-empty body always qualifies. An empty body qualifies only while
    /// it still owns chunks, so a replacement with empty content retires its
    /// old searchable text instead of keeping it (WI#1251).
    async fn list_stale_index_documents(
        &self,
        user_id: &str,
        agent_id: Option<Uuid>,
        limit: usize,
    ) -> Result<Vec<Uuid>, WorkspaceError> {
        self.stale_index_page(user_id, agent_id, limit, StaleIndexScan::Newest)
            .await
    }

    async fn stale_index_page(
        &self,
        user_id: &str,
        agent_id: Option<Uuid>,
        limit: usize,
        scan: StaleIndexScan,
    ) -> Result<Vec<Uuid>, WorkspaceError>;

    /// Delete every chunk whose document path matches `path_pattern`
    /// (SQL `LIKE` semantics) for the given user scope.
    ///
    /// Used by the WI#135 repair sweep to purge legacy mission-goal chunks
    /// indexed before mission paths became non-indexable. Idempotent: on a
    /// clean system it is a no-op.
    async fn purge_chunks_for_path_pattern(
        &self,
        user_id: &str,
        agent_id: Option<Uuid>,
        path_pattern: &str,
    ) -> Result<u64, WorkspaceError>;
    async fn hybrid_search(
        &self,
        user_id: &str,
        agent_id: Option<Uuid>,
        query: &str,
        embedding: Option<&[f32]>,
        config: &SearchConfig,
    ) -> Result<Vec<SearchResult>, WorkspaceError>;

    // ==================== Metadata ====================
    //
    // **Trust boundary:** methods in this section accept bare document/version
    // UUIDs without a `user_id` guard. They trust the caller (`Workspace`) to
    // have obtained the UUID through a user-scoped query (e.g.
    // `get_document_by_path` or `get_or_create_document_by_path`). Do NOT call
    // these with an unverified UUID from external input.

    /// Update the metadata JSON field on a document (full replacement).
    ///
    /// # Trust
    /// Caller must have verified ownership of `id` via a user-scoped lookup.
    async fn update_document_metadata(
        &self,
        id: Uuid,
        metadata: &serde_json::Value,
    ) -> Result<(), crate::error::WorkspaceError>;

    /// Find all `.config` documents in the workspace.
    ///
    /// Returns documents whose path ends with `/.config` or equals `.config`.
    /// Used by the hygiene system to discover metadata-driven cleanup targets.
    async fn find_config_documents(
        &self,
        user_id: &str,
        agent_id: Option<Uuid>,
    ) -> Result<Vec<crate::workspace::MemoryDocument>, crate::error::WorkspaceError>;

    // ==================== Study-Notes knowledge store ====================
    //
    // Study notes are workspace documents under `study-notes/<agent>/<topic>.md`
    // tagged with `metadata.provenance = "study-note"`. These methods are
    // multi-scope by design: callers pass the private scope plus the shared
    // herd scope (`workspace::KNOWLEDGE_SHARED_SCOPE`) as `user_ids`.

    /// PostgreSQL FTS over study-note chunks across scopes.
    ///
    /// Returns the best-ranked chunk per matching note, honouring the
    /// metadata filters in `filter`. Ordered by rank descending, bounded by
    /// `limit`.
    async fn knowledge_search(
        &self,
        user_ids: &[String],
        agent_id: Option<Uuid>,
        query: &str,
        filter: &crate::workspace::KnowledgeFilter,
        limit: usize,
    ) -> Result<Vec<crate::workspace::KnowledgeSearchHit>, crate::error::WorkspaceError>;

    /// List every per-agent version of one canonical topic across scopes,
    /// newest first.
    async fn knowledge_topic_versions(
        &self,
        user_ids: &[String],
        agent_id: Option<Uuid>,
        topic: &str,
    ) -> Result<Vec<crate::workspace::MemoryDocument>, crate::error::WorkspaceError>;

    /// Scan study-note metadata (no content) across scopes, newest first.
    ///
    /// Used by stale detection and statistics; bounded by `limit`. `before`
    /// continues the scan strictly below the `(updated_at, path, user_id)`
    /// keyset cursor, enabling full-store paged scans that exceed one query's
    /// row limit.
    async fn knowledge_list_notes(
        &self,
        user_ids: &[String],
        agent_id: Option<Uuid>,
        limit: usize,
        before: Option<(&DateTime<Utc>, &str, &str)>,
    ) -> Result<Vec<crate::workspace::KnowledgeNoteRow>, crate::error::WorkspaceError>;

    //
    // **Trust boundary:** same as metadata — these accept bare `document_id`
    // UUIDs and trust the caller to have verified ownership first.

    /// Save the current content of a document as a new version.
    ///
    /// Returns the new version number (1-based, monotonically increasing).
    ///
    /// # Trust
    /// Caller must have verified ownership of `document_id`.
    async fn save_version(
        &self,
        document_id: Uuid,
        content: &str,
        content_hash: &str,
        changed_by: Option<&str>,
    ) -> Result<i32, crate::error::WorkspaceError>;

    /// Get a specific version of a document.
    ///
    /// # Trust
    /// Caller must have verified ownership of `document_id`.
    async fn get_version(
        &self,
        document_id: Uuid,
        version: i32,
    ) -> Result<crate::workspace::DocumentVersion, crate::error::WorkspaceError>;

    /// List versions of a document (newest first).
    ///
    /// # Trust
    /// Caller must have verified ownership of `document_id`.
    async fn list_versions(
        &self,
        document_id: Uuid,
        limit: i64,
    ) -> Result<Vec<crate::workspace::VersionSummary>, crate::error::WorkspaceError>;

    /// Get the latest version number for a document, or `None` if no versions exist.
    ///
    /// # Trust
    /// Caller must have verified ownership of `document_id`.
    async fn get_latest_version_number(
        &self,
        document_id: Uuid,
    ) -> Result<Option<i32>, crate::error::WorkspaceError>;

    /// Delete old versions, keeping only the most recent `keep_count`.
    ///
    /// Returns the number of versions deleted.
    ///
    /// # Trust
    /// Caller must have verified ownership of `document_id`.
    async fn prune_versions(
        &self,
        document_id: Uuid,
        keep_count: i32,
    ) -> Result<u64, crate::error::WorkspaceError>;

    // ==================== Multi-scope read methods ====================
    //
    // Default implementations loop over user_ids calling single-scope methods,
    // then merge results. Backends can override with efficient SQL (e.g.,
    // `WHERE user_id = ANY($1::text[])`).

    /// Hybrid search across multiple user scopes, merging results by score.
    ///
    /// **Note:** The default implementation calls `hybrid_search` per scope and
    /// merges by raw score. Because RRF scores are normalized independently
    /// within each scope, scores are not directly comparable across scopes.
    /// The Postgres backend overrides this with a single combined query that
    /// applies RRF once to the unified result set.
    async fn hybrid_search_multi(
        &self,
        user_ids: &[String],
        agent_id: Option<Uuid>,
        query: &str,
        embedding: Option<&[f32]>,
        config: &SearchConfig,
    ) -> Result<Vec<SearchResult>, WorkspaceError> {
        if user_ids.len() > 1 {
            tracing::debug!(
                scope_count = user_ids.len(),
                "hybrid_search_multi: using default per-scope RRF merge; \
                 cross-scope score comparison may be unreliable"
            );
        }
        let mut all_results = Vec::new();
        for uid in user_ids {
            let results = self
                .hybrid_search(uid, agent_id, query, embedding, config)
                .await?;
            all_results.extend(results);
        }
        // Re-sort by score descending and truncate to limit
        all_results.sort_by(|a, b| {
            b.score
                .partial_cmp(&a.score)
                .unwrap_or(std::cmp::Ordering::Equal)
        });
        all_results.truncate(config.limit);
        Ok(all_results)
    }

    /// List all file paths across multiple user scopes.
    async fn list_all_paths_multi(
        &self,
        user_ids: &[String],
        agent_id: Option<Uuid>,
    ) -> Result<Vec<String>, WorkspaceError> {
        let mut all_paths = Vec::new();
        for uid in user_ids {
            let paths = self.list_all_paths(uid, agent_id).await?;
            all_paths.extend(paths);
        }
        all_paths.sort();
        all_paths.dedup();
        Ok(all_paths)
    }

    /// Get a document by path, searching across multiple user scopes.
    ///
    /// Returns the first match found (tries each user_id in order).
    async fn get_document_by_path_multi(
        &self,
        user_ids: &[String],
        agent_id: Option<Uuid>,
        path: &str,
    ) -> Result<MemoryDocument, WorkspaceError> {
        for uid in user_ids {
            match self.get_document_by_path(uid, agent_id, path).await {
                Ok(doc) => return Ok(doc),
                Err(WorkspaceError::DocumentNotFound { .. }) => continue,
                Err(e) => return Err(e),
            }
        }
        Err(WorkspaceError::DocumentNotFound {
            doc_type: path.to_string(),
            user_id: format!("[{}]", user_ids.join(", ")),
        })
    }

    /// List directory contents across multiple user scopes.
    async fn list_directory_multi(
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
}

/// Per-user LLM usage statistics.
#[derive(Debug, Clone)]
pub struct UserUsageStats {
    pub user_id: String,
    pub model: String,
    pub call_count: i64,
    pub input_tokens: i64,
    pub output_tokens: i64,
    pub total_cost: Decimal,
}

/// Lightweight per-user summary for the admin users list.
#[derive(Debug, Clone)]
pub struct UserSummaryStats {
    pub user_id: String,
    /// Total agent jobs created by this user.
    pub job_count: i64,
    /// Total LLM spend across all jobs (all-time).
    pub total_cost: Decimal,
    /// Most recent activity (latest job or LLM call timestamp).
    pub last_active_at: Option<DateTime<Utc>>,
}

#[async_trait]
pub trait UserStore: Send + Sync {
    // ---- Users ----

    /// Create a new user record.
    async fn create_user(&self, user: &UserRecord) -> Result<(), DatabaseError>;
    /// Get a user by their string id.
    async fn get_user(&self, id: &str) -> Result<Option<UserRecord>, DatabaseError>;
    /// Get a user by email address.
    async fn get_user_by_email(&self, email: &str) -> Result<Option<UserRecord>, DatabaseError>;
    /// List users, optionally filtered by status.
    async fn list_users(&self, status: Option<&str>) -> Result<Vec<UserRecord>, DatabaseError>;
    /// Update a user's status (active/suspended/deactivated).
    async fn update_user_status(&self, id: &str, status: &str) -> Result<(), DatabaseError>;
    /// Update a user's role (admin/member).
    async fn update_user_role(&self, id: &str, role: &str) -> Result<(), DatabaseError>;
    /// Update a user's display name and metadata.
    async fn update_user_profile(
        &self,
        id: &str,
        display_name: &str,
        metadata: &serde_json::Value,
    ) -> Result<(), DatabaseError>;
    /// Record a login timestamp.
    async fn record_login(&self, id: &str) -> Result<(), DatabaseError>;

    // ---- API Tokens ----

    /// Create a new API token. The `token_hash` is SHA-256 of the plaintext.
    async fn create_api_token(
        &self,
        user_id: &str,
        name: &str,
        token_hash: &[u8; 32],
        token_prefix: &str,
        expires_at: Option<DateTime<Utc>>,
    ) -> Result<ApiTokenRecord, DatabaseError>;
    /// List tokens for a user (never includes the hash).
    async fn list_api_tokens(&self, user_id: &str) -> Result<Vec<ApiTokenRecord>, DatabaseError>;
    /// Soft-revoke a token. Returns false if the token doesn't exist or doesn't belong to the user.
    async fn revoke_api_token(&self, token_id: Uuid, user_id: &str) -> Result<bool, DatabaseError>;
    /// Look up a token by hash, returning the token record and its owning user.
    /// Only returns active (non-revoked, non-expired) tokens for active users.
    async fn authenticate_token(
        &self,
        token_hash: &[u8; 32],
    ) -> Result<Option<(ApiTokenRecord, UserRecord)>, DatabaseError>;
    /// Update `last_used_at` for a token.
    async fn record_token_usage(&self, token_id: Uuid) -> Result<(), DatabaseError>;

    /// Check whether any user records exist (for first-run bootstrap detection).
    async fn has_any_users(&self) -> Result<bool, DatabaseError>;

    /// Delete a user and all their data across all user-scoped tables.
    /// Returns false if the user doesn't exist.
    async fn delete_user(&self, id: &str) -> Result<bool, DatabaseError>;

    /// Get per-user LLM usage stats for a time period.
    /// Aggregates from llm_calls via agent_jobs.user_id.
    async fn user_usage_stats(
        &self,
        user_id: Option<&str>,
        since: DateTime<Utc>,
    ) -> Result<Vec<UserUsageStats>, DatabaseError>;

    /// Lightweight per-user summary stats (job count, total cost, last active).
    /// Used by the admin users list to show inline stats.
    async fn user_summary_stats(
        &self,
        user_id: Option<&str>,
    ) -> Result<Vec<UserSummaryStats>, DatabaseError>;

    /// Create a user and their initial API token atomically.
    /// If either operation fails, both are rolled back.
    async fn create_user_with_token(
        &self,
        user: &UserRecord,
        token_name: &str,
        token_hash: &[u8; 32],
        token_prefix: &str,
        expires_at: Option<DateTime<Utc>>,
    ) -> Result<ApiTokenRecord, DatabaseError>;
}

/// Persistence for linked external identities (OAuth/social login providers).
#[async_trait]
pub trait IdentityStore: Send + Sync {
    /// Find a user identity by provider and provider-specific user ID.
    async fn get_identity_by_provider(
        &self,
        provider: &str,
        provider_user_id: &str,
    ) -> Result<Option<UserIdentityRecord>, DatabaseError>;

    /// Find all identities linked to a user.
    async fn list_identities_for_user(
        &self,
        user_id: &str,
    ) -> Result<Vec<UserIdentityRecord>, DatabaseError>;

    /// Create a new identity link.
    async fn create_identity(&self, identity: &UserIdentityRecord) -> Result<(), DatabaseError>;

    /// Update display_name and avatar_url on an existing identity (e.g. on re-login).
    async fn update_identity_profile(
        &self,
        provider: &str,
        provider_user_id: &str,
        display_name: Option<&str>,
        avatar_url: Option<&str>,
    ) -> Result<(), DatabaseError>;

    /// Find identities with a given verified email (for automatic account linking).
    async fn find_identity_by_verified_email(
        &self,
        email: &str,
    ) -> Result<Option<UserIdentityRecord>, DatabaseError>;

    /// Create a new user and link an identity atomically.
    async fn create_user_with_identity(
        &self,
        user: &UserRecord,
        identity: &UserIdentityRecord,
    ) -> Result<(), DatabaseError>;
}

/// Backend-agnostic database supertrait.
///
/// Combines all sub-traits into one. Existing `Arc<dyn Database>` consumers
/// continue to work; leaf consumers can depend on a specific sub-trait instead.
#[async_trait]
pub trait Database:
    ConversationStore
    + JobStore
    + SandboxStore
    + RoutineStore
    + ToolFailureStore
    + SettingsStore
    + WorkspaceStore
    + UserStore
    + IdentityStore
    + ReflexStore
    + Send
    + Sync
{
    /// Run schema migrations for this backend.
    async fn run_migrations(&self) -> Result<(), DatabaseError>;
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Regression test: `create_secrets_store` selects the correct backend at
    /// runtime based on `DatabaseConfig`, not at compile time. Previously the
    /// CLI duplicated this logic with compile-time `#[cfg]` gates that always
    /// chose postgres when both features were enabled (PR #209).
    #[cfg(feature = "libsql")]
    #[tokio::test]
    async fn test_create_secrets_store_libsql_backend() {
        use secrecy::SecretString;

        let tmp = tempfile::tempdir().unwrap();
        let db_path = tmp.path().join("test.db");

        let config = crate::config::DatabaseConfig {
            backend: crate::config::DatabaseBackend::LibSql,
            libsql_path: Some(db_path),
            libsql_url: None,
            libsql_auth_token: None,
            url: SecretString::from("unused://libsql".to_string()),
            pool_size: 1,
            ssl_mode: crate::config::SslMode::default(),
        };

        let master_key = SecretString::from("a]".repeat(16));
        let crypto = Arc::new(crate::secrets::SecretsCrypto::new(master_key).unwrap());

        let store = create_secrets_store(&config, crypto).await;
        assert!(
            store.is_ok(),
            "create_secrets_store should succeed for libsql backend"
        );

        // Verify basic operation works
        let store = store.unwrap();
        let exists = store.exists("test_user", "nonexistent_secret").await;
        assert!(exists.is_ok());
        assert!(!exists.unwrap());
    }

    #[test]
    fn scoped_conversation_id_uuid_passthrough() {
        let uuid = uuid::Uuid::new_v4();
        let result = scoped_conversation_id("xmpp", "user1", &uuid.to_string());
        assert_eq!(result, uuid);
    }

    #[test]
    fn scoped_conversation_id_non_uuid_is_stable() {
        let a = scoped_conversation_id("xmpp", "user1", "room@conference.example.org");
        let b = scoped_conversation_id("xmpp", "user1", "room@conference.example.org");
        assert_eq!(a, b);
        assert!(!a.is_nil());
    }

    #[test]
    fn scoped_conversation_id_different_scopes_differ() {
        let a = scoped_conversation_id("xmpp", "user1", "room-a@conference.example.org");
        let b = scoped_conversation_id("xmpp", "user1", "room-b@conference.example.org");
        assert_ne!(a, b);
    }

    #[test]
    fn scoped_conversation_id_length_prefix_prevents_collision() {
        let a = scoped_conversation_id("a", "b\x1fc", "d");
        let b = scoped_conversation_id("a\x1fb", "c", "d");
        assert_ne!(a, b);
    }

    /// Regression: non-UUID conversation scopes (XMPP room JIDs, WeeChat
    /// buffers) must create separate v1 conversations, not collapse into a
    /// shared assistant conversation.
    #[cfg(feature = "libsql")]
    #[tokio::test]
    async fn scoped_conversation_creates_separate_v1_history() {
        let tmp = tempfile::tempdir().unwrap();
        let db_path = tmp.path().join("test.db");
        let backend = crate::db::libsql::LibSqlBackend::new_local(&db_path)
            .await
            .unwrap();
        Database::run_migrations(&backend).await.unwrap();
        let db: &dyn ConversationStore = &backend;

        let scope_a = "room-a@conference.example.org";
        let scope_b = "room-b@conference.example.org";

        let conv_a = db
            .get_or_create_scoped_conversation("xmpp", "user1", scope_a)
            .await
            .unwrap();
        let conv_b = db
            .get_or_create_scoped_conversation("xmpp", "user1", scope_b)
            .await
            .unwrap();

        assert_ne!(
            conv_a, conv_b,
            "different scopes must map to different conversations"
        );

        db.add_conversation_message(conv_a, "user", "hello room A")
            .await
            .unwrap();
        db.add_conversation_message(conv_b, "user", "hello room B")
            .await
            .unwrap();

        let msgs_a = db.list_conversation_messages(conv_a).await.unwrap();
        let msgs_b = db.list_conversation_messages(conv_b).await.unwrap();
        assert_eq!(msgs_a.len(), 1);
        assert_eq!(msgs_b.len(), 1);
        assert_eq!(msgs_a[0].content, "hello room A");
        assert_eq!(msgs_b[0].content, "hello room B");

        // Idempotent: same scope returns the same conversation
        let conv_a2 = db
            .get_or_create_scoped_conversation("xmpp", "user1", scope_a)
            .await
            .unwrap();
        assert_eq!(conv_a, conv_a2);
    }

    /// WI#442 F7: a caller-supplied UUID scope is not proof of ownership. A
    /// scoped resolution for a conversation another user owns must fail
    /// instead of handing back the id, so neither the forward dual-write nor
    /// the v1-history import can read from or append to it.
    #[cfg(feature = "libsql")]
    #[tokio::test]
    async fn scoped_conversation_rejects_a_foreign_uuid_scope() {
        let tmp = tempfile::tempdir().unwrap();
        let db_path = tmp.path().join("test.db");
        let backend = crate::db::libsql::LibSqlBackend::new_local(&db_path)
            .await
            .unwrap();
        Database::run_migrations(&backend).await.unwrap();
        let db: &dyn ConversationStore = &backend;

        let victim = db
            .create_conversation("gateway", "victim", None)
            .await
            .unwrap();
        db.add_conversation_message(victim, "user", "victim private question")
            .await
            .unwrap();
        assert!(
            !db.conversation_belongs_to_user(victim, "attacker")
                .await
                .unwrap()
        );

        // The attacker passes the victim's UUID as the scope.
        let resolved = db
            .get_or_create_scoped_conversation("gateway", "attacker", &victim.to_string())
            .await;
        assert!(
            resolved.is_err(),
            "a foreign UUID scope must not resolve: got {resolved:?}"
        );
        assert!(matches!(
            resolved.unwrap_err(),
            crate::error::DatabaseError::NotFound { .. }
        ));

        // The victim's history is untouched: no attacker row was appended.
        let msgs = db.list_conversation_messages(victim).await.unwrap();
        assert_eq!(msgs.len(), 1);
        assert_eq!(msgs[0].content, "victim private question");

        // The victim still resolves their own conversation.
        assert_eq!(
            db.get_or_create_scoped_conversation("gateway", "victim", &victim.to_string())
                .await
                .unwrap(),
            victim
        );
    }
}
