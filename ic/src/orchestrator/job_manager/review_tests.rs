//! Regressions for !1542 verdict: runtime ownership, terminal races, snapshots.

use super::*;

// WI#1270: the watcher store tests read and write the sandbox job row through
// the trait rather than the concrete backend.
#[cfg(feature = "libsql")]
use crate::db::SandboxStore;

#[test]
fn staging_rejects_unsupported_uid_mappings() {
    let docker = RuntimeFlavor {
        kind: WorkerRuntimeKind::Docker,
        podman_version: None,
    };
    let podman = RuntimeFlavor {
        kind: WorkerRuntimeKind::Podman,
        podman_version: Some((5, 2)),
    };
    let rootful = vec!["name=seccomp,profile=builtin".to_string()];
    let rootless = vec!["name=rootless".to_string()];
    let remapped = vec!["name=userns".to_string()];
    assert_eq!(
        staging_userns_mode(docker, Some(&rootful), Some(1000)),
        Ok(None)
    );
    for options in [Some(rootless.as_slice()), Some(remapped.as_slice()), None] {
        assert!(staging_userns_mode(docker, options, Some(1000)).is_err());
    }
    for uid in [Some(0), Some(1001), None] {
        assert!(staging_userns_mode(docker, Some(&rootful), uid).is_err());
    }
    assert_eq!(
        staging_userns_mode(podman, Some(&rootless), Some(1001)),
        Ok(Some("keep-id:uid=1000,gid=1000".to_string()))
    );
    assert!(staging_userns_mode(podman, Some(&rootful), Some(1000)).is_err());
    assert!(staging_userns_mode(podman, Some(&rootless), Some(0)).is_err());
    assert!(staging_userns_mode(podman, None, Some(1000)).is_err());
    for version in [None, Some((4, 9))] {
        assert!(
            staging_userns_mode(
                RuntimeFlavor {
                    podman_version: version,
                    ..podman
                },
                Some(&rootless),
                Some(1000),
            )
            .is_err()
        );
    }
}

fn running_handle(job_id: Uuid) -> ContainerHandle {
    ContainerHandle {
        job_id,
        container_id: "review-test-container".to_string(),
        state: ContainerState::Running,
        mode: JobMode::Harness,
        owner_id: "owner".to_string(),
        mcp_servers: Vec::new(),
        created_at: Utc::now(),
        project_dir: None,
        task_description: "review regression".to_string(),
        last_worker_status: None,
        worker_iteration: 0,
        completion_event: None,
        completion_result: None,
        stop_claimed: false,
        harness: Some(HarnessJobState {
            staging_dir: Some(PathBuf::from("unused-review-staging")),
            write_back: Some(harness::WriteBackPolicy::default()),
            promotion: None,
        }),
    }
}

#[tokio::test]
async fn stop_claims_terminal_state_before_container_io() {
    let mgr = ContainerJobManager::new(ContainerJobConfig::default(), TokenStore::new());
    let job_id = Uuid::new_v4();
    mgr.containers
        .write()
        .await
        .insert(job_id, running_handle(job_id));
    // Pause stop at its first container-I/O await, without a Docker runtime.
    let _docker_guard = mgr.docker.write().await;
    let stop = mgr.stop_job(job_id);
    tokio::pin!(stop);
    assert!(futures::poll!(&mut stop).is_pending());
    let handle = mgr.get_handle(job_id).await.unwrap();
    assert_eq!(handle.state, ContainerState::Stopped);
    assert!(!handle.completion_result.unwrap().success);
    // A /complete arriving during the SIGTERM grace period cannot promote —
    // stop_job already claimed the terminal result, so this duplicate is
    // structurally refused (DZ-7/EE-6).
    assert!(matches!(
        mgr.complete_job(
            job_id,
            CompletionResult {
                success: true,
                message: None,
            },
        )
        .await,
        Err(OrchestratorError::JobAlreadyCompleted { .. })
    ));
    assert!(!claim_unreported_exit(&mgr.containers, job_id, "late exit").await);
    let handle = mgr.get_handle(job_id).await.unwrap();
    assert_eq!(handle.state, ContainerState::Stopped);
    assert!(!handle.completion_result.unwrap().success);
    assert!(handle.harness.unwrap().promotion.is_none());
}

#[tokio::test]
async fn finalizing_blocks_stop_cleanup_and_exit_watcher() {
    let mgr = ContainerJobManager::new(ContainerJobConfig::default(), TokenStore::new());
    let job_id = Uuid::new_v4();
    mgr.containers
        .write()
        .await
        .insert(job_id, running_handle(job_id));
    mgr.token_store
        .store_harness_secrets(
            job_id,
            vec![(
                "FIXTURE".to_string(),
                secrecy::SecretString::from("harness-review-fixture".to_string()),
            )],
        )
        .await;
    // Pause /complete after it claims Finalizing, before Docker teardown.
    let _docker_guard = mgr.docker.write().await;
    let complete = mgr.complete_job(
        job_id,
        CompletionResult {
            success: true,
            message: None,
        },
    );
    tokio::pin!(complete);
    assert!(futures::poll!(&mut complete).is_pending());
    assert!(matches!(
        mgr.stop_job(job_id).await,
        Err(OrchestratorError::JobFinalizing { .. })
    ));
    mgr.cleanup_job(job_id).await;
    assert!(!claim_unreported_exit(&mgr.containers, job_id, "late exit").await);
    // A duplicate completion also cannot replace the accepted result — it is
    // refused structurally so `report_complete` skips its terminal side
    // effects (DZ-7/EA-7/EE-6).
    assert!(matches!(
        mgr.complete_job(
            job_id,
            CompletionResult {
                success: false,
                message: None,
            },
        )
        .await,
        Err(OrchestratorError::JobAlreadyCompleted { .. })
    ));
    let handle = mgr.get_handle(job_id).await.unwrap();
    assert_eq!(handle.state, ContainerState::Finalizing);
    assert!(handle.completion_result.unwrap().success);
    assert!(mgr.token_store.harness_secrets(job_id).await.is_some());
}

#[tokio::test]
async fn promotion_deadline_stops_finalizing_and_releases_harness_state() {
    struct StalledResolver;

    #[async_trait::async_trait]
    impl crate::tools::builtin::memory::WorkspaceResolver for StalledResolver {
        async fn resolve(&self, _user_id: &str) -> Arc<crate::workspace::Workspace> {
            std::future::pending().await
        }
    }

    let job_id = Uuid::new_v4();
    let tmp = tempfile::tempdir().unwrap(); // safety: test
    let staging = tmp.path().join("staging");
    std::fs::create_dir_all(staging.join("projects")).unwrap(); // safety: test
    std::fs::write(staging.join("projects/out.md"), "result").unwrap(); // safety: test
    let mut handle = running_handle(job_id);
    if let Some(harness) = &mut handle.harness {
        harness.staging_dir = Some(staging);
    }
    let containers = Arc::new(RwLock::new(HashMap::from([(job_id, handle)])));
    let token_store = TokenStore::new();
    token_store
        .store_harness_secrets(
            job_id,
            vec![(
                "FIXTURE".to_string(),
                secrecy::SecretString::from("harness-review-fixture".to_string()),
            )],
        )
        .await;
    let deps = PromotionDeps {
        containers: Arc::clone(&containers),
        token_store: token_store.clone(),
        workspace: Some(Arc::new(StalledResolver)),
        store: None,
    };
    let job_dir = harness::harness_job_dir(job_id);
    std::fs::create_dir_all(&job_dir).unwrap(); // safety: test

    tokio::time::timeout(
        std::time::Duration::from_secs(2),
        finalize_harness_job_with_timeout(
            deps,
            job_id,
            true,
            true,
            std::time::Duration::from_millis(20),
        ),
    )
    .await
    .expect("stalled promotion must reach its deadline"); // safety: test

    let handle = containers.read().await.get(&job_id).unwrap().clone();
    assert_eq!(handle.state, ContainerState::Stopped);
    let summary = handle.harness.unwrap().promotion.unwrap();
    assert!(summary.skipped);
    assert_eq!(
        summary.skip_reason.as_deref(),
        Some("promotion deadline exceeded")
    );
    assert!(token_store.harness_secrets(job_id).await.is_none());
    assert!(!job_dir.exists());
}

#[tokio::test]
async fn watcher_claim_prevents_late_completion_and_cleanup_removes_handle() {
    let mgr = ContainerJobManager::new(ContainerJobConfig::default(), TokenStore::new());
    let job_id = Uuid::new_v4();
    mgr.containers
        .write()
        .await
        .insert(job_id, running_handle(job_id));
    assert!(claim_unreported_exit(&mgr.containers, job_id, "exit code 1").await);
    // A late /complete after the exit watcher claimed the terminal result is
    // refused structurally (DZ-7/EE-6), never replacing the claimed outcome.
    assert!(matches!(
        mgr.complete_job(
            job_id,
            CompletionResult {
                success: true,
                message: None,
            },
        )
        .await,
        Err(OrchestratorError::JobAlreadyCompleted { .. })
    ));
    let handle = mgr.get_handle(job_id).await.unwrap();
    assert_eq!(handle.state, ContainerState::Stopped);
    assert!(!handle.completion_result.unwrap().success);
    assert!(handle.harness.unwrap().promotion.is_none());
    mgr.cleanup_job(job_id).await;
    assert!(mgr.get_handle(job_id).await.is_none());
    assert!(!claim_unreported_exit(&mgr.containers, job_id, "late exit").await);
}

#[tokio::test]
async fn write_back_scan_rejects_a_served_credential_value() {
    // WI#666: the write-back scan uses the job redactor, which also holds the
    // credential values served to the job. Promotion runs after the token is
    // revoked, so the values must outlive it.
    let temp = tempfile::tempdir().unwrap(); // safety: test
    let staging = temp.path().join("staging");
    std::fs::create_dir_all(staging.join("projects")).unwrap(); // safety: test
    let value = "granted-credential-write-back-value";
    std::fs::write(staging.join("projects/leak.md"), format!("copied: {value}")).unwrap(); // safety: test

    let token_store = TokenStore::new();
    let job_id = Uuid::new_v4();
    let _token = token_store.create_token(job_id).await;
    token_store
        .store_credential_values(job_id, vec![secrecy::SecretString::from(value.to_string())])
        .await;
    token_store.revoke(job_id).await;

    let deps = PromotionDeps {
        containers: Arc::new(RwLock::new(HashMap::new())),
        token_store,
        workspace: None,
        store: None,
    };
    let summary = run_promotion(
        &deps,
        job_id,
        "owner",
        &staging,
        &harness::WriteBackPolicy::default(),
    )
    .await;
    assert!(!summary.skipped, "the scan itself must run: {summary:?}");
    assert!(
        summary
            .rejections
            .iter()
            .any(|rejection| rejection.relative_path == "projects/leak.md"
                && rejection.reason.contains("granted credential")),
        "a staged file with a served credential value must be rejected: {:?}",
        summary.rejections
    );
}

#[cfg(all(test, feature = "libsql"))]
mod promotion {
    use super::*;
    use crate::error::WorkspaceError;
    use crate::testing::FaultInjectingTestDb;
    use crate::tools::builtin::memory::FixedWorkspaceResolver;
    use crate::workspace::Workspace;

    struct Fixture {
        db: FaultInjectingTestDb,
        workspace: Arc<Workspace>,
        staging: PathBuf,
        job_id: Uuid,
    }

    impl Fixture {
        async fn new() -> Self {
            let temp = tempfile::tempdir().unwrap();
            let staging = temp.path().join("staging");
            std::fs::create_dir_all(staging.join("projects")).unwrap();
            std::fs::write(staging.join("projects/out.md"), "replacement").unwrap();
            let db = FaultInjectingTestDb::new_in(temp).await;
            let workspace = Arc::new(
                Workspace::new_with_db("owner", db.database())
                    .with_additional_read_scopes(vec!["shared".to_string()]),
            );
            Self {
                db,
                workspace,
                staging,
                job_id: Uuid::new_v4(),
            }
        }

        async fn run(&self) -> harness::PromotionSummary {
            let deps = PromotionDeps {
                containers: Arc::new(RwLock::new(HashMap::new())),
                token_store: TokenStore::new(),
                workspace: Some(Arc::new(FixedWorkspaceResolver::new(
                    self.workspace.clone(),
                ))),
                store: None,
            };
            run_promotion(
                &deps,
                self.job_id,
                "owner",
                &self.staging,
                &harness::WriteBackPolicy::default(),
            )
            .await
        }

        fn backup_path(&self) -> String {
            format!("backups/harness/{}/projects/out.md", self.job_id)
        }
    }

    #[tokio::test]
    async fn replacement_snapshot_is_recoverable_but_not_searchable() {
        let fixture = Fixture::new().await;
        let prior = "harnessrollbacksentinel prior project notes";
        fixture
            .workspace
            .write("projects/out.md", prior)
            .await
            .unwrap();
        assert!(
            !fixture
                .workspace
                .search("harnessrollbacksentinel", 10)
                .await
                .unwrap()
                .is_empty()
        );
        let summary = fixture.run().await;
        assert!(summary.rejections.is_empty());
        assert_eq!(summary.records.len(), 1);
        let record = &summary.records[0];
        assert_eq!(
            record.previous_sha256,
            Some(harness::sha256_hex(prior.as_bytes()))
        );
        assert_eq!(
            record.backup_path.as_deref(),
            Some(fixture.backup_path().as_str())
        );
        let backup = fixture
            .workspace
            .read(&fixture.backup_path())
            .await
            .unwrap();
        assert_eq!(backup.content, prior);
        assert_eq!(
            fixture
                .workspace
                .read("projects/out.md")
                .await
                .unwrap()
                .content,
            "replacement"
        );
        assert!(
            fixture
                .workspace
                .search("harnessrollbacksentinel", 10)
                .await
                .unwrap()
                .is_empty()
        );
        assert_eq!(
            fixture
                .db
                .query_scalar_i64(
                    "SELECT COUNT(*) FROM memory_chunks WHERE document_id = ?1",
                    &backup.id.to_string(),
                )
                .await,
            0
        );
    }

    #[tokio::test]
    async fn missing_primary_document_does_not_snapshot_an_inherited_document() {
        let fixture = Fixture::new().await;
        let shared = Workspace::new_with_db("shared", fixture.db.database());
        shared
            .write("projects/out.md", "inherited project notes")
            .await
            .unwrap();
        let summary = fixture.run().await;
        assert_eq!(summary.records.len(), 1);
        assert!(summary.records[0].previous_sha256.is_none());
        assert!(summary.records[0].backup_path.is_none());
        assert_eq!(
            shared
                .read_primary("projects/out.md")
                .await
                .unwrap()
                .content,
            "inherited project notes"
        );
        assert_eq!(
            fixture
                .workspace
                .read_primary("projects/out.md")
                .await
                .unwrap()
                .content,
            "replacement"
        );
    }

    #[tokio::test]
    async fn source_read_failure_rejects_instead_of_treating_document_as_missing() {
        let fixture = Fixture::new().await;
        fixture
            .workspace
            .write("projects/out.md", "prior notes")
            .await
            .unwrap();
        fixture
            .db
            .execute_batch("ALTER TABLE memory_documents RENAME TO unavailable_documents")
            .await;
        let summary = fixture.run().await;
        assert!(summary.records.is_empty());
        assert_eq!(summary.rejections.len(), 1);
        assert!(
            summary.rejections[0]
                .reason
                .starts_with("rollback source read failed:")
        );
        assert_eq!(
            fixture
                .db
                .query_scalar_string(
                    "SELECT content FROM unavailable_documents WHERE path = 'projects/out.md'",
                )
                .await,
            "prior notes"
        );
    }

    #[tokio::test]
    async fn snapshot_failure_leaves_original_untouched() {
        let fixture = Fixture::new().await;
        fixture
            .workspace
            .write("projects/out.md", "prior notes")
            .await
            .unwrap();
        fixture
            .db
            .execute_batch(
                "CREATE TRIGGER reject_backup BEFORE INSERT ON memory_documents
             WHEN NEW.path LIKE 'backups/harness/%'
             BEGIN SELECT RAISE(ABORT, 'snapshot fault'); END;",
            )
            .await;
        let summary = fixture.run().await;
        assert!(summary.records.is_empty());
        assert!(
            summary.rejections[0]
                .reason
                .starts_with("rollback snapshot failed:")
        );
        assert_eq!(
            fixture
                .workspace
                .read("projects/out.md")
                .await
                .unwrap()
                .content,
            "prior notes"
        );
    }

    #[tokio::test]
    async fn failed_replacement_removes_unused_snapshot() {
        let fixture = Fixture::new().await;
        fixture
            .workspace
            .write("projects/out.md", "prior notes")
            .await
            .unwrap();
        fixture
            .db
            .execute_batch(
                "CREATE TRIGGER reject_replacement BEFORE UPDATE ON memory_documents
             WHEN NEW.path = 'projects/out.md' AND NEW.content = 'replacement'
             BEGIN SELECT RAISE(ABORT, 'write fault'); END;",
            )
            .await;
        let summary = fixture.run().await;
        assert!(summary.records.is_empty());
        assert!(
            summary.rejections[0]
                .reason
                .starts_with("workspace write rejected:")
        );
        assert_eq!(
            fixture
                .workspace
                .read("projects/out.md")
                .await
                .unwrap()
                .content,
            "prior notes"
        );
        assert!(matches!(
            fixture.workspace.read(&fixture.backup_path()).await,
            Err(WorkspaceError::DocumentNotFound { .. })
        ));
    }

    /// OA-16 (run-217 review): the `scrub_promotion_summary` call inside
    /// `finalize_harness_job` is the backstop that keeps a value which slipped
    /// past the path/content scans out of the persisted `harness_write_back`
    /// audit event and the `wait=true` result. `scrub_promotion_summary` is
    /// unit-tested, but nothing pinned the CALL. Here a workspace write failure
    /// embeds a mounted secret in its reason, and the finalizer must scrub it
    /// before persisting or attaching the summary.
    #[tokio::test]
    async fn finalize_harness_job_scrubs_summary_before_persisting() {
        let sentinel = "harness-finalize-scrub-sentinel";
        let fixture = Fixture::new().await;
        // Mirror the proven `failed_replacement_removes_unused_snapshot` shape:
        // a prior document exists, so the replacement is a real UPDATE and the
        // rollback snapshot runs first.
        fixture
            .workspace
            .write("projects/out.md", "prior notes")
            .await
            .unwrap();

        // Fail the write-back replacement with a trigger whose message embeds
        // the sentinel — the workspace error surfaces it verbatim in the
        // rejection reason produced by `promote_write`, which appends to
        // `summary.rejections` WITHOUT source scrubbing (the backstop gap this
        // pin closes).
        fixture
            .db
            .execute_batch(&format!(
                "CREATE TRIGGER reject_replace_for_sentinel BEFORE UPDATE ON memory_documents
                 WHEN NEW.path = 'projects/out.md' AND NEW.content = 'replacement'
                 BEGIN SELECT RAISE(ABORT, 'write fault: {sentinel}'); END;"
            ))
            .await;

        let job_id = fixture.job_id;
        // The container handle must carry harness write-back state pointing at
        // the real staging dir so the finalizer runs the promotion pipeline.
        let mut handle = running_handle(job_id);
        if let Some(harness_state) = handle.harness.as_mut() {
            harness_state.staging_dir = Some(fixture.staging.clone());
        }
        let containers: HashMap<Uuid, ContainerHandle> = [(job_id, handle)].into_iter().collect();
        let containers = Arc::new(RwLock::new(containers));

        // Mount the sentinel as a harness secret so the finalizer's redactor is
        // armed and scrubs it.
        let token_store = TokenStore::new();
        token_store
            .store_harness_secrets(
                job_id,
                vec![(
                    "API_KEY".to_string(),
                    secrecy::SecretString::from(sentinel.to_string()),
                )],
            )
            .await;

        let deps = PromotionDeps {
            containers: Arc::clone(&containers),
            token_store,
            workspace: Some(Arc::new(FixedWorkspaceResolver::new(
                fixture.workspace.clone(),
            ))),
            store: Some(fixture.db.database()),
        };

        // `save_job_event` inserts into `job_events` (FK -> `agent_jobs`), so
        // seed a minimal row for this job id.
        fixture
            .db
            .execute_batch(&format!(
                "INSERT INTO agent_jobs (id, title, description, status, source, user_id, job_mode)
                 VALUES ('{job_id}', 'OA-16', 'finalize scrub pin', 'running', 'sandbox', 'owner', 'harness');"
            ))
            .await;

        finalize_harness_job(deps, job_id, true, true).await;

        // The handle's promotion summary must not carry the sentinel.
        let handle = containers.read().await.get(&job_id).unwrap().clone();
        let summary = handle
            .harness
            .as_ref()
            .and_then(|h| h.promotion.as_ref())
            .expect("finalize attaches the promotion summary");
        let serialized = serde_json::to_string(summary).unwrap();
        assert!(
            !serialized.contains(sentinel),
            "promotion summary still carries the secret: {serialized}"
        );
        // Non-vacuous: the sentinel reached the summary and the scrub replaced
        // it, rather than the summary simply never carrying it.
        assert!(
            serialized.contains("[redacted-secret]"),
            "the scrubbed summary must carry the redaction marker: {serialized}"
        );
        assert_eq!(
            summary.records.len(),
            0,
            "the rejected replacement must not be recorded as promoted: {summary:?}"
        );

        // The persisted `harness_write_back` audit event must not carry it either.
        let events = fixture
            .db
            .database()
            .list_job_events(job_id, None)
            .await
            .unwrap();
        let write_back = events
            .iter()
            .find(|e| e.event_type == "harness_write_back")
            .expect("finalize persists the write-back audit event");
        assert!(
            !write_back.data.to_string().contains(sentinel),
            "audit event still carries the secret: {}",
            write_back.data
        );
    }
}

// ---------------------------------------------------------------------------
// WI#1270: an unreported container exit must reach the stored job row.
// ---------------------------------------------------------------------------

/// A stored row that is still live: the dispatch path inserted it and the
/// guarded `running` mark may or may not have landed yet.
#[cfg(feature = "libsql")]
fn live_sandbox_record(job_id: Uuid, mode: JobMode) -> crate::history::SandboxJobRecord {
    crate::history::SandboxJobRecord {
        id: job_id,
        task: "watcher regression".to_string(),
        status: "running".to_string(),
        user_id: "owner".to_string(),
        project_dir: String::new(),
        success: None,
        failure_reason: None,
        created_at: Utc::now(),
        started_at: Some(Utc::now()),
        completed_at: None,
        credential_grants_json: "[]".to_string(),
        job_mode: mode.db_value(),
    }
}

/// WI#1270 acceptance 1+2: the watcher closes the row for both a plain worker
/// and a harness job, and the failure survives startup cleanup instead of
/// being rewritten as `interrupted` / "Process restarted".
#[cfg(feature = "libsql")]
#[tokio::test]
async fn watcher_persists_unreported_exit_and_survives_startup_cleanup() {
    use crate::db::recording::RecordingDb;

    for mode in [JobMode::Worker, JobMode::Harness] {
        let (inner, _dir) = crate::testing::test_db().await;
        let store = Arc::new(RecordingDb::new(inner));
        let job_id = Uuid::new_v4();
        store
            .save_sandbox_job(&live_sandbox_record(job_id, mode.clone()))
            .await
            .unwrap(); // safety: test

        // Exactly the watcher-only sequence: claim the exit, then persist.
        let containers = Arc::new(RwLock::new(HashMap::new()));
        containers
            .write()
            .await
            .insert(job_id, running_handle(job_id));
        assert!(claim_unreported_exit(&containers, job_id, "exit code 1").await);
        persist_unreported_exit(
            Some(&(store.clone() as Arc<dyn Database>)),
            job_id,
            "exit code 1",
        )
        .await;

        let record = store.get_sandbox_job(job_id).await.unwrap().unwrap(); // safety: test
        assert_eq!(record.status, "failed", "mode {mode:?}");
        assert_eq!(record.success, Some(false), "mode {mode:?}");
        assert!(record.completed_at.is_some(), "mode {mode:?}");
        let reason = record.failure_reason.unwrap(); // safety: test
        assert!(reason.contains("Container exited without reporting completion"));
        assert!(reason.contains("exit code 1"));

        // The owner's list and summary now agree with the live result.
        let listed = store.list_sandbox_jobs_for_user("owner").await.unwrap(); // safety: test
        assert_eq!(listed.len(), 1, "mode {mode:?}");
        assert_eq!(listed[0].status, "failed", "mode {mode:?}");
        let summary = store.sandbox_job_summary_for_user("owner").await.unwrap(); // safety: test
        assert_eq!(summary.failed, 1, "mode {mode:?}");
        assert_eq!(summary.running, 0, "mode {mode:?}");
        assert_eq!(summary.interrupted, 0, "mode {mode:?}");

        // The failure survives the next daemon start.
        assert_eq!(store.cleanup_stale_sandbox_jobs().await.unwrap(), 0); // safety: test
        let after = store.get_sandbox_job(job_id).await.unwrap().unwrap(); // safety: test
        assert_eq!(after.status, "failed", "mode {mode:?}");
        assert_eq!(after.success, Some(false), "mode {mode:?}");
        assert!(after.failure_reason.unwrap().contains("exit code 1"));

        // Exactly one terminal write landed.
        assert_eq!(store.terminal_status_attempts().len(), 1, "mode {mode:?}");
    }
}

/// WI#1270 acceptance 3: the guarded write is first-writer-wins, so a prior
/// completion, cancellation or finalization claim is preserved, and a late
/// `running` mark or callback cannot reverse the failure.
#[cfg(feature = "libsql")]
#[tokio::test]
async fn watcher_failure_cannot_reverse_a_prior_terminal_row() {
    for prior in ["completed", "cancelled", "failed"] {
        let (store, _dir) = crate::testing::test_db().await;
        let job_id = Uuid::new_v4();
        store
            .save_sandbox_job(&live_sandbox_record(job_id, JobMode::Worker))
            .await
            .unwrap(); // safety: test
        store
            .update_sandbox_job_status_if_active(
                job_id,
                prior,
                Some(prior == "completed"),
                Some("first writer"),
                None,
                Some(Utc::now()),
            )
            .await
            .unwrap(); // safety: test

        // The watcher arrives second: its write must be skipped entirely.
        persist_unreported_exit(Some(&store), job_id, "exit code 137").await;

        let record = store.get_sandbox_job(job_id).await.unwrap().unwrap(); // safety: test
        assert_eq!(record.status, prior);
        assert_eq!(record.failure_reason.as_deref(), Some("first writer"));

        // And a late guarded `running` mark cannot resurrect it either.
        assert!(
            !store
                .update_sandbox_job_status_if_active(
                    job_id,
                    "running",
                    None,
                    None,
                    Some(Utc::now()),
                    None,
                )
                .await
                .unwrap() // safety: test
        );
        let after = store.get_sandbox_job(job_id).await.unwrap().unwrap(); // safety: test
        assert_eq!(after.status, prior);
    }
}

/// WI#1270 acceptance 3, reverse direction: once the watcher has written the
/// failure, a late callback / deferred waiter / inline waiter cannot replace it
/// with `completed`, and no second terminal write lands.
#[cfg(feature = "libsql")]
#[tokio::test]
async fn late_terminal_writers_cannot_replace_the_watcher_failure() {
    use crate::db::recording::RecordingDb;

    let (inner, _dir) = crate::testing::test_db().await;
    let store = Arc::new(RecordingDb::new(inner));
    let job_id = Uuid::new_v4();
    store
        .save_sandbox_job(&live_sandbox_record(job_id, JobMode::Worker))
        .await
        .unwrap(); // safety: test

    persist_unreported_exit(
        Some(&(store.clone() as Arc<dyn Database>)),
        job_id,
        "exit code 1",
    )
    .await;

    // A late /complete, cancel and deferred waiter all lose the guard.
    for (status, success) in [
        ("completed", true),
        ("cancelled", false),
        ("completed", true),
    ] {
        assert!(
            !store
                .update_sandbox_job_status_if_active(
                    job_id,
                    status,
                    Some(success),
                    Some("late writer"),
                    None,
                    Some(Utc::now()),
                )
                .await
                .unwrap() // safety: test
        );
    }

    let record = store.get_sandbox_job(job_id).await.unwrap().unwrap(); // safety: test
    assert_eq!(record.status, "failed");
    assert_eq!(record.success, Some(false));
    assert!(
        record
            .failure_reason
            .unwrap() // safety: test
            .contains("Container exited without reporting completion")
    );
    // Only the watcher's write changed the row — no duplicate terminal writes.
    assert_eq!(store.terminal_status_attempts().len(), 1);
}

/// WI#1270 acceptance 4: the watcher write needs no workspace resolver, and no
/// store is a clean no-op rather than a panic.
#[cfg(feature = "libsql")]
#[tokio::test]
async fn watcher_write_needs_no_resolver_and_tolerates_a_missing_store() {
    let (store, _dir) = crate::testing::test_db().await;
    let job_id = Uuid::new_v4();

    // No store at all: nothing to write, nothing to panic on.
    persist_unreported_exit(None, job_id, "exit code 1").await;

    // A manager configured with a store and no workspace resolver still has
    // the writer available to the watcher.
    let mgr = ContainerJobManager::new(ContainerJobConfig::default(), TokenStore::new())
        .with_status_store(Some(store));
    assert!(mgr.write_back_workspace.is_none());
    assert!(mgr.store.is_some());
}

/// WI#1270 acceptance 4: drive the real exit watcher against a controlled
/// container exit with an isolated store, then compare the row before and
/// after dropping the in-memory context and running startup cleanup.
///
/// The worker image is the one thing this needs; without a container runtime
/// or the image it skips rather than failing, matching the sibling runtime
/// tests in this file.
#[cfg(feature = "libsql")]
#[tokio::test]
async fn watcher_closes_the_row_for_a_real_unreported_exit() {
    let (store, _dir) = crate::testing::test_db().await;
    let mgr = ContainerJobManager::new(ContainerJobConfig::default(), TokenStore::new())
        .with_status_store(Some(Arc::clone(&store)));

    let Ok(docker) = mgr.docker().await else {
        eprintln!("skipping: no container runtime available");
        return;
    };
    let image = mgr.config.image.clone();
    if docker.inspect_image(&image).await.is_err() {
        eprintln!("skipping: worker image '{image}' not present");
        return;
    }

    let job_id = Uuid::new_v4();
    store
        .save_sandbox_job(&live_sandbox_record(job_id, JobMode::Worker))
        .await
        .unwrap(); // safety: test

    // A container that exits immediately without ever calling /complete.
    let created = docker
        .create_container(
            Some(bollard::container::CreateContainerOptions {
                name: format!("lunarwing-wi1270-{}", Uuid::new_v4()),
                ..Default::default()
            }),
            bollard::container::Config {
                image: Some(image),
                cmd: Some(vec![
                    "sh".to_string(),
                    "-c".to_string(),
                    "exit 1".to_string(),
                ]),
                user: Some("1000:1000".to_string()),
                ..Default::default()
            },
        )
        .await
        .unwrap(); // safety: test — the image was just inspected
    docker
        .start_container::<String>(&created.id, None)
        .await
        .unwrap(); // safety: test

    // Watcher body, verbatim from create_job_inner: wait, grace period, claim,
    // then persist. There is no event subscriber and no context manager here.
    let containers = Arc::new(RwLock::new(HashMap::new()));
    containers
        .write()
        .await
        .insert(job_id, running_handle(job_id));
    let wait_result = docker
        .wait_container::<String>(&created.id, None)
        .next()
        .await;
    let exit_info = match wait_result {
        Some(Ok(resp)) => format!("exit code {}", resp.status_code),
        Some(Err(e)) => format!("docker wait error: {}", e),
        None => "container vanished".to_string(),
    };
    assert!(claim_unreported_exit(&containers, job_id, &exit_info).await);
    persist_unreported_exit(mgr.store.as_ref(), job_id, &exit_info).await;
    let _ = docker
        .remove_container(
            &created.id,
            Some(bollard::container::RemoveContainerOptions {
                force: true,
                ..Default::default()
            }),
        )
        .await;

    // Before: the stored row already carries the failure.
    let before = store.get_sandbox_job(job_id).await.unwrap().unwrap(); // safety: test
    assert_eq!(before.status, "failed");
    assert_eq!(before.success, Some(false));
    assert!(before.completed_at.is_some());

    // After dropping the in-memory context and running startup cleanup, the
    // failure is still the stored outcome — not `interrupted`.
    containers.write().await.remove(&job_id);
    assert_eq!(store.cleanup_stale_sandbox_jobs().await.unwrap(), 0); // safety: test
    let after = store.get_sandbox_job(job_id).await.unwrap().unwrap(); // safety: test
    assert_eq!(after.status, "failed");
    assert_eq!(after.success, Some(false));
    assert!(
        after
            .failure_reason
            .unwrap() // safety: test
            .contains("Container exited without reporting completion")
    );
    let summary = store.sandbox_job_summary_for_user("owner").await.unwrap(); // safety: test
    assert_eq!(summary.failed, 1);
    assert_eq!(summary.running, 0);
}

/// WI#1262 (checklist item 4): a worker result that already owns the handle
/// must survive a stop. `stop_job` must refuse before claiming the terminal
/// path, so the caller's cancellation cannot mark the genuine result as a
/// synthetic stop and no second terminal status is written.
#[tokio::test]
async fn stop_refuses_a_handle_a_worker_result_already_owns() {
    let mgr = ContainerJobManager::new(ContainerJobConfig::default(), TokenStore::new());
    let job_id = Uuid::new_v4();
    // A plain worker handle: no harness write-back, so `/complete` settles
    // straight to `Stopped` instead of parking in `Finalizing` behind a
    // detached promotion.
    let mut handle = running_handle(job_id);
    handle.harness = None;
    mgr.containers.write().await.insert(job_id, handle);
    // The worker reported a genuine approval requirement through `/complete`.
    mgr.complete_job(
        job_id,
        CompletionResult {
            success: false,
            message: Some("Awaiting approval".to_string()),
        },
    )
    .await
    .unwrap(); // safety: test-only

    assert!(
        matches!(
            mgr.stop_job(job_id).await,
            Err(OrchestratorError::JobAlreadyCompleted { .. })
        ),
        "stop must refuse a handle a worker result already owns"
    );

    let handle = mgr.get_handle(job_id).await.unwrap(); // safety: test-only
    assert!(
        !handle.stop_claimed,
        "the worker's result must not be reclassified as a claimed stop"
    );
    assert_eq!(
        handle
            .completion_result
            .as_ref()
            .unwrap()
            .message
            .as_deref(), // safety: test-only
        Some("Awaiting approval"),
        "the genuine worker result must be preserved"
    );
}

/// WI#1262 (checklist item 4): the live-worker control. A running handle with
/// no worker result is still stoppable, and stop still claims the terminal
/// path before any container I/O.
#[tokio::test]
async fn stop_still_claims_a_running_handle_without_a_worker_result() {
    let mgr = ContainerJobManager::new(ContainerJobConfig::default(), TokenStore::new());
    let job_id = Uuid::new_v4();
    mgr.containers
        .write()
        .await
        .insert(job_id, running_handle(job_id));
    // Pause stop at its first container-I/O await, without a Docker runtime.
    let _docker_guard = mgr.docker.write().await;
    let stop = mgr.stop_job(job_id);
    tokio::pin!(stop);
    assert!(futures::poll!(&mut stop).is_pending());

    let handle = mgr.get_handle(job_id).await.unwrap(); // safety: test-only
    assert_eq!(handle.state, ContainerState::Stopped);
    assert!(handle.stop_claimed);
}

/// WI#1262 BIU: after report_complete's owner lookup, the deferred deadline
/// can remove a claimed handle. complete_job must refuse the now-missing
/// handle instead of accepting a late result and its side effects.
#[tokio::test]
async fn completion_after_handle_removal_is_not_accepted() {
    let mgr = ContainerJobManager::new(ContainerJobConfig::default(), TokenStore::new());
    let job_id = Uuid::new_v4();
    let mut handle = running_handle(job_id);
    handle.harness = None;
    handle.container_id = String::new();
    handle.state = ContainerState::Stopped;
    handle.stop_claimed = true;
    handle.completion_result = Some(CompletionResult {
        success: false,
        message: Some(CLAIMED_STOP_BEFORE_COMPLETION.to_string()),
    });
    mgr.containers.write().await.insert(job_id, handle);
    mgr.cleanup_job(job_id).await;

    assert!(matches!(
        mgr.complete_job(
            job_id,
            CompletionResult {
                success: true,
                message: Some("late success".to_string()),
            },
        )
        .await,
        Err(OrchestratorError::ContainerNotFound { .. })
    ));
    assert!(mgr.get_handle(job_id).await.is_none());
}

#[tokio::test]
async fn inline_timeout_claim_refuses_a_later_cancellation() {
    let mgr = ContainerJobManager::new(ContainerJobConfig::default(), TokenStore::new());
    let id = Uuid::new_v4();
    let mut handle = running_handle(id);
    handle.harness = None;
    mgr.containers.write().await.insert(id, handle);
    let _guard = mgr.docker.write().await;
    let timeout = mgr.stop_job_for_timeout(id);
    tokio::pin!(timeout);
    assert!(futures::poll!(&mut timeout).is_pending());
    assert!(matches!(
        mgr.stop_job(id).await,
        Err(OrchestratorError::JobAlreadyCompleted { .. })
    ));
    let handle = mgr.get_handle(id).await.unwrap();
    assert!(!handle.stop_claimed);
    let result = handle.completion_result.unwrap();
    assert!(!result.success);
    assert_eq!(result.message.as_deref(), Some(INLINE_TIMEOUT_REASON));
}
