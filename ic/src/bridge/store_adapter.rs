//! Hybrid store adapter — workspace-backed persistence for engine state.
//!
//! Knowledge docs use frontmatter+markdown for human readability.
//! Runtime state uses JSON under `.runtime/` to stay out of the way.
//!
//! ## Workspace layout
//!
//! ```text
//! engine/
//! ├── README.md                            (auto-generated index)
//! ├── knowledge/{type}/{slug}--{id8}.md    (frontmatter + content)
//! ├── orchestrator/v{N}.py                 (Python orchestrator versions)
//! ├── orchestrator/failures.json
//! ├── orchestrator/codeact-preamble-overlay.md  (runtime prompt patches)
//! ├── orchestrator/fix-patterns--{project8}.md (fix pattern database, stable per-project path)
//! ├── missions/{slug}--{id8}.json
//! ├── projects/{slug}--{id8}.json
//! └── .runtime/                            (internal, not for browsing)
//!     ├── threads/active/{id}.json
//!     ├── threads/archive/{slug}.json      (compacted summaries)
//!     ├── conversations/{id}.json
//!     ├── leases/{id}.json
//!     ├── events/{thread_id}.json
//!     └── steps/{thread_id}.json
//! ```

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use serde::de::DeserializeOwned;
use subtle::ConstantTimeEq;
use tokio::sync::{Mutex, RwLock};
use tracing::{debug, info, warn};
use uuid::Uuid;

use lunarwing_engine::{
    CapabilityLease, ConversationId, ConversationSurface, DocId, DocType, EngineError, LeaseId,
    MemoryDoc, Project, ProjectId, Step, Store, Thread, ThreadEvent, ThreadId, ThreadState,
    types::mission::{Mission, MissionCadence, MissionId, MissionStatus},
    types::shared_owner_id,
};

use crate::secrets::{CreateSecretParams, SecretsStore};
use crate::workspace::{Workspace, WorkspaceEntry};

// ── Path constants ──────────────────────────────────────────

const KNOWLEDGE_PREFIX: &str = "engine/knowledge";
const ORCHESTRATOR_PREFIX: &str = "engine/orchestrator";
const PROJECTS_PREFIX: &str = "engine/projects";

const THREADS_PREFIX: &str = "engine/.runtime/threads/active";
const THREAD_ARCHIVE_PREFIX: &str = "engine/.runtime/threads/archive";
const STEPS_PREFIX: &str = "engine/.runtime/steps";
const EVENTS_PREFIX: &str = "engine/.runtime/events";
const LEASES_PREFIX: &str = "engine/.runtime/leases";
const CONVERSATIONS_PREFIX: &str = "engine/.runtime/conversations";

/// Operator alerts for mission records that failed to deserialize (WI#1185).
///
/// `engine/.runtime/**` is engine-owned runtime state: excluded from search
/// indexing, hidden from the agent-facing memory tree and rejected by the
/// memory tools, but still readable by an authenticated operator through the
/// web memory read route and the CLI. That is the point — the alert has to be
/// reachable without log access, and it must not be something a steered agent
/// can read, rewrite, or inject into its own context.
const MISSION_QUARANTINE_ALERT_DIR: &str = "engine/.runtime/mission-quarantine";

/// Boots over unchanged quarantined bytes before the drop is escalated.
///
/// WI#1185: a record that fails to deserialize is dropped at every boot, and
/// the per-record WARN scrolls away with the rest of the boot log. Once the
/// same bytes have been quarantined this many times the repair clearly has not
/// happened, so one escalated line names the alert and says the record has not
/// changed since quarantine.
const MISSION_QUARANTINE_ESCALATION_BOOTS: u64 = 8;

/// Owner stamped by `#[serde(default)]` onto pre-multi-tenancy thread records.
///
/// Must match `lunarwing_engine::types`'s private `default_user_id`; the boot
/// `migrate_legacy_user_ids` pass rewrites these to the real owner, so
/// `save_thread` must still allow overwriting them (WI#502).
const LEGACY_THREAD_OWNER: &str = "legacy";

// Well-known titles for special-case routing (must match engine crate constants)
const ORCHESTRATOR_MAIN_TITLE: &str = "orchestrator:main";
const ORCHESTRATOR_FAILURES_TITLE: &str = "orchestrator:failures";
const PREAMBLE_OVERLAY_TITLE: &str = "prompt:codeact_preamble";
const ORCHESTRATOR_CODE_TAG: &str = "orchestrator_code";
const FIX_PATTERN_TITLE: &str = "fix_pattern_database";
const FIX_PATTERN_TAG: &str = "fix_patterns";
const MISSION_WEBHOOK_SECRET_PROVIDER: &str = "lunarwing_engine_webhook";

#[derive(Clone, Debug, PartialEq, Eq)]
struct MissionSecretRef {
    user_id: String,
    name: String,
}

/// Workspace-backed engine store.
pub struct HybridStore {
    threads: RwLock<HashMap<ThreadId, Thread>>,
    steps: RwLock<HashMap<ThreadId, Vec<Step>>>,
    events: RwLock<HashMap<ThreadId, Vec<ThreadEvent>>>,
    projects: RwLock<HashMap<ProjectId, Project>>,
    /// Serialize preservation, persistence and publication of project records.
    project_write_lock: Mutex<()>,
    conversations: RwLock<HashMap<ConversationId, ConversationSurface>>,
    leases: RwLock<HashMap<LeaseId, CapabilityLease>>,
    missions: RwLock<HashMap<MissionId, Mission>>,
    /// Tracks every workspace path found for each mission, including legacy duplicates.
    mission_paths: RwLock<HashMap<MissionId, HashSet<String>>>,
    mission_secret_refs: RwLock<HashMap<MissionId, MissionSecretRef>>,
    docs: RwLock<HashMap<DocId, MemoryDoc>>,
    /// Tracks current workspace path for each doc so renames can delete the old file.
    doc_paths: RwLock<HashMap<DocId, String>>,
    /// Serialize persistence and cache publication, including path-changing updates.
    doc_write_lock: Mutex<()>,
    workspace: Option<Arc<Workspace>>,
    secrets_store: Option<Arc<dyn SecretsStore + Send + Sync>>,
    /// Test-only hook: when set, the next `save_memory_doc` fails once, forcing
    /// the consolidation migration to prove it never deletes legacy sources
    /// before the canonical write has succeeded (MR !885 review).
    #[cfg(test)]
    fail_next_doc_save: std::sync::atomic::AtomicBool,
    /// Test-only paths whose workspace reads fail, to pin boot read warnings.
    #[cfg(test)]
    fail_workspace_reads: Mutex<HashSet<String>>,
    /// Test-only directories whose workspace listings fail (primary-scope and
    /// multi-scope listings alike), to pin boot list warnings.
    #[cfg(test)]
    fail_workspace_lists: Mutex<HashSet<String>>,
}

impl HybridStore {
    #[cfg(test)]
    pub fn new(workspace: Option<Arc<Workspace>>) -> Self {
        Self::new_with_secrets_store(workspace, None)
    }

    pub fn new_with_secrets_store(
        workspace: Option<Arc<Workspace>>,
        secrets_store: Option<Arc<dyn SecretsStore + Send + Sync>>,
    ) -> Self {
        Self {
            threads: RwLock::new(HashMap::new()),
            steps: RwLock::new(HashMap::new()),
            events: RwLock::new(HashMap::new()),
            projects: RwLock::new(HashMap::new()),
            project_write_lock: Mutex::new(()),
            conversations: RwLock::new(HashMap::new()),
            leases: RwLock::new(HashMap::new()),
            missions: RwLock::new(HashMap::new()),
            mission_paths: RwLock::new(HashMap::new()),
            mission_secret_refs: RwLock::new(HashMap::new()),
            docs: RwLock::new(HashMap::new()),
            doc_paths: RwLock::new(HashMap::new()),
            doc_write_lock: Mutex::new(()),
            workspace,
            secrets_store,
            #[cfg(test)]
            fail_next_doc_save: std::sync::atomic::AtomicBool::new(false),
            #[cfg(test)]
            fail_workspace_reads: Mutex::new(HashSet::new()),
            #[cfg(test)]
            fail_workspace_lists: Mutex::new(HashSet::new()),
        }
    }

    /// Load persisted engine state from the workspace on startup.
    pub async fn load_state_from_workspace(&self) -> Result<(), EngineError> {
        let Some(ws) = self.workspace.as_ref() else {
            return Ok(());
        };

        self.load_knowledge_docs(ws).await;
        self.load_map(ws, PROJECTS_PREFIX, "project", |project: Project| async {
            self.projects.write().await.insert(project.id, project);
        })
        .await;
        // WI#321: report existing duplicate defaults before resolution picks
        // between them. WI#490 makes new defaults deterministic; WI#535
        // preserves an unloadable record before recreating it at the same path.
        self.warn_duplicate_default_projects().await;
        // Consolidation runs after projects load so legacy-identity duplicates
        // (nil project) can be adopted by the sole known project when one
        // exists — otherwise the seeder would never find the canonical doc.
        self.consolidate_fix_pattern_docs(ws).await;
        self.load_map(
            ws,
            CONVERSATIONS_PREFIX,
            "conversation",
            |conversation: ConversationSurface| async {
                self.conversations
                    .write()
                    .await
                    .insert(conversation.id, conversation);
            },
        )
        .await;
        self.load_map(ws, THREADS_PREFIX, "thread", |thread: Thread| async {
            self.threads.write().await.insert(thread.id, thread);
        })
        .await;
        self.load_map(
            ws,
            STEPS_PREFIX,
            "thread step batch",
            |steps: Vec<Step>| async {
                if let Some(thread_id) = steps.first().map(|step| step.thread_id) {
                    self.steps.write().await.insert(thread_id, steps);
                }
            },
        )
        .await;
        self.load_map(
            ws,
            EVENTS_PREFIX,
            "thread event batch",
            |events: Vec<ThreadEvent>| async {
                if let Some(thread_id) = events.first().map(|event| event.thread_id) {
                    self.events.write().await.insert(thread_id, events);
                }
            },
        )
        .await;
        self.load_map(ws, LEASES_PREFIX, "lease", |lease: CapabilityLease| async {
            self.leases.write().await.insert(lease.id, lease);
        })
        .await;
        // Missions live under each project: engine/projects/{slug}/missions/{slug}/mission.json
        let missions_dropped = self.load_missions_from_projects(ws).await?;

        // Backfill archived threads referenced by missions but missing from the
        // active threads map (threads archived before the fix that preserves
        // stripped Thread objects in the active path).
        self.backfill_archived_threads(ws).await;

        let projects = self.projects.read().await.len();
        let conversations = self.conversations.read().await.len();
        let threads = self.threads.read().await.len();
        let steps = self.steps.read().await.len();
        let events = self.events.read().await.len();
        let leases = self.leases.read().await.len();
        let missions = self.missions.read().await.len();
        let docs = self.docs.read().await.len();

        debug!(
            projects,
            conversations,
            threads,
            steps,
            events,
            leases,
            missions,
            missions_dropped,
            docs,
            "loaded engine state from workspace"
        );
        Ok(())
    }

    /// Warn once per user holding more than one `"default"` project (WI#321).
    ///
    /// Pre-WI#490 creation races or unloadable legacy (random-id) records can
    /// leave several defaults. Missions and conversations are then attached to
    /// whichever project the shared picker chose, which reads as "the mission
    /// disappeared". Boot is the earliest
    /// point where every loaded project is visible, and the only place that
    /// reports the duplicate — the picker itself runs per message and stays
    /// silent (NY-19).
    async fn warn_duplicate_default_projects(&self) {
        let projects: Vec<Project> = self.projects.read().await.values().cloned().collect();
        let mut by_user: HashMap<&str, Vec<&Project>> = HashMap::new();
        for project in projects.iter().filter(|p| p.name == "default") {
            by_user
                .entry(project.user_id.as_str())
                .or_default()
                .push(project);
        }
        for (user_id, defaults) in by_user {
            let ordered = sorted_default_projects(&defaults);
            if ordered.len() < 2 {
                continue;
            }
            let project_ids: Vec<String> = ordered.iter().map(|p| p.id.0.to_string()).collect();
            warn!(
                user_id = %user_id,
                count = ordered.len(),
                project_ids = ?project_ids,
                "multiple \"default\" projects for one user; using the oldest"
            );
        }
    }

    /// Evict terminal (Done/Failed) threads from in-memory caches.
    ///
    /// Full thread data (messages, events, steps) is **always preserved on
    /// disk** — LLM output is never deleted.  This method only removes old
    /// terminal threads from the in-memory maps to keep RAM bounded.
    /// `load_thread()` will lazy-reload from disk on the next access.
    ///
    /// Also writes a compact archive summary for human-browsable indexing
    /// and reconciles leases owned by terminal or missing threads before
    /// cleaning dead leases from memory. Lease files stay on disk for audit
    /// history — reconciliation persists `revoked`, so they reload as revoked
    /// and are filtered out rather than counted active again.
    ///
    /// The orphan predicate treats a lease whose thread is absent from the
    /// in-memory map as dead, which is only sound because the sole caller runs
    /// this immediately after `load_state_from_workspace()` has eagerly loaded
    /// every thread. Do not move this call after lazy eviction.
    pub async fn cleanup_terminal_state(&self, min_age: chrono::Duration) -> usize {
        let mut cleaned = 0;
        let now = chrono::Utc::now();

        let (known_thread_ids, terminal_thread_ids, referenced_lease_ids) = {
            let threads = self.threads.read().await;
            let known = threads.keys().copied().collect::<HashSet<_>>();
            let terminal = threads
                .values()
                .filter(|thread| {
                    matches!(
                        thread.state,
                        ThreadState::Done | ThreadState::Failed | ThreadState::Completed
                    )
                })
                .map(|thread| thread.id)
                .collect::<HashSet<_>>();
            let referenced = threads
                .values()
                .flat_map(|thread| thread.capability_leases.iter().copied())
                .collect::<HashSet<_>>();
            (known, terminal, referenced)
        };

        // Older versions left non-expiring leases valid after their owning
        // thread finished. Revoke those durably before evicting thread state.
        let (terminal_lease_ids, orphaned_lease_ids) = {
            let leases = self.leases.read().await;
            let mut terminal = Vec::new();
            let mut orphaned = Vec::new();
            for lease in leases.values().filter(|lease| lease.is_valid()) {
                if !known_thread_ids.contains(&lease.thread_id)
                    || !referenced_lease_ids.contains(&lease.id)
                {
                    orphaned.push(lease.id);
                } else if terminal_thread_ids.contains(&lease.thread_id) {
                    terminal.push(lease.id);
                }
            }
            (terminal, orphaned)
        };
        for lease_id in &terminal_lease_ids {
            if let Err(error) = self
                .revoke_lease(*lease_id, "owning thread reached terminal state")
                .await
            {
                warn!(?lease_id, %error, "failed to reconcile terminal thread lease");
            }
        }
        for lease_id in &orphaned_lease_ids {
            if let Err(error) = self
                .revoke_lease(
                    *lease_id,
                    "owning thread is missing or does not reference lease",
                )
                .await
            {
                warn!(?lease_id, %error, "failed to reconcile orphaned lease");
            }
        }

        // 1. Evict terminal threads from in-memory maps (disk files stay)
        let terminal: Vec<Thread> = self
            .threads
            .read()
            .await
            .values()
            .filter(|t| {
                matches!(
                    t.state,
                    ThreadState::Done | ThreadState::Failed | ThreadState::Completed
                ) && t
                    .completed_at
                    .or(Some(t.updated_at))
                    .is_some_and(|at| (now - at) > min_age)
            })
            .cloned()
            .collect();

        for thread in &terminal {
            // Write compact archive summary (for human-readable browsing)
            let slug = slugify(&thread.goal, &thread.id.0.to_string());
            let archive_path = format!("{THREAD_ARCHIVE_PREFIX}/{slug}.json");
            let summary = compact_thread_summary(thread);
            self.persist_json(archive_path, &summary).await;

            // Evict from in-memory maps only — disk files are never deleted.
            self.threads.write().await.remove(&thread.id);
            self.events.write().await.remove(&thread.id);
            self.steps.write().await.remove(&thread.id);
            cleaned += 1;
        }

        // 2. Evict dead leases from memory. Leases are granted without TTL and
        //    historically were never revoked, so without this they accumulate
        //    forever (the "active leases" leak). The reconciliation above has
        //    already persisted `revoked` for terminal/orphaned leases, so this
        //    is a memory-only eviction and the disk copy stays as audit history.
        let live_threads: std::collections::HashSet<ThreadId> = self
            .threads
            .read()
            .await
            .values()
            .filter(|t| {
                !matches!(
                    t.state,
                    ThreadState::Done | ThreadState::Failed | ThreadState::Completed
                )
            })
            .map(|t| t.id)
            .collect();
        let dead_leases: Vec<LeaseId> = self
            .leases
            .read()
            .await
            .iter()
            .filter(|(_, l)| l.revoked || !l.is_valid() || !live_threads.contains(&l.thread_id))
            .map(|(id, _)| *id)
            .collect();
        for lid in &dead_leases {
            self.leases.write().await.remove(lid);
            cleaned += 1;
        }

        if cleaned > 0 {
            debug!(
                threads_evicted = terminal.len(),
                leases_cleaned = dead_leases.len(),
                "evicted terminal state from memory (disk preserved)"
            );
        }

        cleaned
    }

    /// Generate `engine/README.md` with a summary of current engine state.
    pub async fn generate_engine_readme(&self) {
        let docs = self.docs.read().await;
        let threads = self.threads.read().await;
        let missions = self.missions.read().await;
        let leases = self.leases.read().await;

        let count_by_type = |dt: DocType| docs.values().filter(|d| d.doc_type == dt).count();
        let active_threads = threads
            .values()
            .filter(|t| !matches!(t.state, ThreadState::Done | ThreadState::Failed))
            .count();
        let active_leases = leases.values().filter(|l| l.is_valid()).count();

        // Count orchestrator versions
        let orch_versions = docs
            .values()
            .filter(|d| {
                d.title == ORCHESTRATOR_MAIN_TITLE
                    && d.tags.contains(&ORCHESTRATOR_CODE_TAG.to_string())
            })
            .count();

        let mut readme = format!(
            "# Engine State\n\n\
             Last updated: {}\n\n",
            chrono::Utc::now().format("%Y-%m-%dT%H:%M:%SZ")
        );

        readme.push_str("## Knowledge (`engine/knowledge/`)\n\n");
        readme.push_str(&format!(
            "- **{} lessons** — learned rules\n",
            count_by_type(DocType::Lesson)
        ));
        readme.push_str(&format!(
            "- **{} skills** — extracted procedures\n",
            count_by_type(DocType::Skill)
        ));
        readme.push_str(&format!(
            "- **{} summaries** — thread completion records\n",
            count_by_type(DocType::Summary)
        ));
        readme.push_str(&format!(
            "- **{} specs** — specifications\n",
            count_by_type(DocType::Spec)
        ));
        readme.push_str(&format!(
            "- **{} issues** — known problems\n",
            count_by_type(DocType::Issue)
        ));

        readme.push_str(&format!(
            "\n## Orchestrator (`engine/orchestrator/`)\n\n\
             - {} version(s) stored\n",
            orch_versions
        ));

        readme.push_str("\n## Missions (`engine/missions/`)\n\n");
        for m in missions.values() {
            readme.push_str(&format!(
                "- **{}** ({:?}) — {}\n",
                m.name,
                m.status,
                truncate_for_readme(&m.goal, 80)
            ));
        }

        readme.push_str(&format!(
            "\n## Runtime (`engine/.runtime/`)\n\n\
             - {} active thread(s)\n\
             - {} active lease(s)\n",
            active_threads, active_leases,
        ));

        self.persist_text("engine/README.md".to_string(), &readme)
            .await;
    }

    // ── Internal helpers ────────────────────────────────────

    async fn load_knowledge_docs(&self, ws: &Workspace) {
        // Knowledge docs can be .md (frontmatter) or .json (legacy).
        // Also load special docs from orchestrator/ and prompts/ paths.
        let search_prefixes = [KNOWLEDGE_PREFIX, ORCHESTRATOR_PREFIX];

        for prefix in search_prefixes {
            let (entries, _) = self
                .file_entries(ws, prefix, &[".md", ".json", ".py"])
                .await;
            for entry in entries {
                match ws.read(&entry.path).await {
                    Ok(doc) => {
                        // Try frontmatter format first, then JSON
                        let parsed = deserialize_knowledge_doc(&doc.content)
                            .or_else(|| serde_json::from_str::<MemoryDoc>(&doc.content).ok());
                        if let Some(memory_doc) = parsed {
                            self.doc_paths
                                .write()
                                .await
                                .insert(memory_doc.id, entry.path.clone());
                            self.docs.write().await.insert(memory_doc.id, memory_doc);
                        } else {
                            debug!(path = ?entry.path, "skipped non-doc file in engine");
                        }
                    }
                    Err(e) => debug!(path = ?entry.path, "failed to read engine doc: {e}"),
                }
            }
        }
    }

    /// Collapse legacy fix-pattern duplicates onto the newest doc.
    ///
    /// Goal #30 tracker item (c): re-seeding bugs left tenants with several
    /// `fix_pattern_database` docs under distinct DocIds. Keep the most
    /// recently updated one, fold the others' pattern rows into it, write it
    /// to the stable per-project `engine/orchestrator/fix-patterns--{project8}.md`
    /// path, and delete the legacy files. Runs only when duplicates exist; a
    /// healthy tenant pays one listing check.
    ///
    /// Ownership normalization (MR !876 review): legacy files written before
    /// ownership was persisted reload as user `legacy` under the nil project,
    /// which `list_shared_memory_docs` cannot see — preserving that ownership
    /// would leave the seeder free to reseed and overwrite the merged rows.
    /// The fix-pattern database is always a shared doc (the engine seeds it
    /// under `__shared__`), so duplicates in the legacy identity are
    /// normalized to the shared owner before consolidation. When several
    /// distinct real projects own duplicates, consolidation is skipped —
    /// merging across project boundaries cannot pick a safe winner.
    ///
    /// MR !885 review — persist before delete: the canonical doc is written
    /// and verified first; only a successful canonical save removes legacy
    /// files and map entries, so a write failure leaves every legacy source
    /// intact for the next startup to retry.
    async fn consolidate_fix_pattern_docs(&self, ws: &Workspace) {
        let (all_docs, doc_paths) = {
            let docs = self.docs.read().await;
            let paths = self.doc_paths.read().await;
            (
                docs.values()
                    .filter(|d| is_fix_pattern_doc(d))
                    .cloned()
                    .collect::<Vec<_>>(),
                paths.clone(),
            )
        };
        if all_docs.len() < 2 {
            return;
        }

        let real_projects: HashSet<ProjectId> = all_docs
            .iter()
            .filter(|d| !is_legacy_doc_identity(d))
            .map(|d| d.project_id)
            .collect();
        let mut project_iter = real_projects.iter().copied();
        let canonical_project = match (project_iter.next(), project_iter.next()) {
            (Some(only), None) => Some(only),
            (Some(_), Some(_)) => {
                warn!(
                    projects = real_projects.len(),
                    "fix pattern duplicates span multiple projects; skipping consolidation"
                );
                return;
            }
            // All duplicates carry the legacy identity: adopt the sole known
            // project (multi-tenant hosts load one project per store). With no
            // known project there is nothing to anchor the doc to — skip.
            (None, _) => {
                let known: Vec<ProjectId> = self.projects.read().await.keys().copied().collect();
                match known.len() {
                    1 => Some(known[0]),
                    _ => {
                        warn!(
                            known_projects = known.len(),
                            "fix pattern duplicates carry no project identity; skipping consolidation"
                        );
                        return;
                    }
                }
            }
        };

        let mut ordered = all_docs;
        ordered.sort_by_key(|doc| std::cmp::Reverse(doc.updated_at));
        let Some(mut canonical) = ordered.first().cloned() else {
            warn!("fix pattern consolidation found no canonical doc");
            return;
        };
        let Some(canonical_project) = canonical_project else {
            warn!("fix pattern consolidation has no anchor project");
            return;
        };
        canonical.user_id = shared_owner_id().to_string();
        canonical.project_id = canonical_project;
        for legacy in &ordered[1..] {
            // Merge rows the canonical copy may be missing; content is a
            // markdown table, so append wholesale — duplicate rows are
            // harmless for recall and this is a one-time migration.
            for line in legacy.content.lines() {
                let row = line.trim();
                if row.starts_with('|') && !canonical.content.contains(row) {
                    canonical.content.push('\n');
                    canonical.content.push_str(row);
                }
            }
        }
        canonical.updated_at = chrono::Utc::now();

        // Persist before delete: if the canonical write fails, every legacy
        // file and map entry stays intact so the next startup can retry.
        if let Err(error) = self.save_memory_doc(&canonical).await {
            warn!(%error, "failed to persist consolidated fix pattern database");
            return;
        }
        let Some(canonical_path) = self.doc_paths.read().await.get(&canonical.id).cloned() else {
            warn!("consolidated fix pattern database has no workspace path");
            return;
        };
        if let Err(error) = ws.read(&canonical_path).await {
            warn!(path = %canonical_path, %error, "failed to verify consolidated fix pattern database");
            return;
        }

        for legacy in &ordered[1..] {
            if let Some(path) = doc_paths.get(&legacy.id) {
                self.delete_workspace_file(path).await;
            }
            self.docs.write().await.remove(&legacy.id);
            self.doc_paths.write().await.remove(&legacy.id);
            debug!(doc_id = %legacy.id.0, "removed duplicate fix pattern doc");
        }
        info!(
            merged = ordered.len() - 1,
            "consolidated duplicate fix pattern database docs onto stable path"
        );
    }

    async fn read_workspace(
        &self,
        ws: &Workspace,
        path: &str,
    ) -> Result<crate::workspace::MemoryDocument, crate::error::WorkspaceError> {
        #[cfg(test)]
        if self.fail_workspace_reads.lock().await.contains(path) {
            return Err(crate::error::WorkspaceError::IoError {
                reason: "injected workspace read failure".to_owned(),
            });
        }
        ws.read(path).await
    }

    async fn read_workspace_primary(
        &self,
        ws: &Workspace,
        path: &str,
    ) -> Result<crate::workspace::MemoryDocument, crate::error::WorkspaceError> {
        #[cfg(test)]
        if self.fail_workspace_reads.lock().await.contains(path) {
            return Err(crate::error::WorkspaceError::IoError {
                reason: "injected workspace read failure".to_owned(),
            });
        }
        ws.read_primary(path).await
    }

    async fn list_workspace_primary(
        &self,
        ws: &Workspace,
        directory: &str,
    ) -> Result<Vec<WorkspaceEntry>, crate::error::WorkspaceError> {
        #[cfg(test)]
        if self.fail_workspace_lists.lock().await.contains(directory) {
            return Err(crate::error::WorkspaceError::IoError {
                reason: "injected workspace listing failure".to_owned(),
            });
        }
        ws.list_primary(directory).await
    }

    async fn list_workspace(
        &self,
        ws: &Workspace,
        directory: &str,
    ) -> Result<Vec<WorkspaceEntry>, crate::error::WorkspaceError> {
        #[cfg(test)]
        if self.fail_workspace_lists.lock().await.contains(directory) {
            return Err(crate::error::WorkspaceError::SearchFailed {
                reason: "injected workspace listing failure".to_owned(),
            });
        }
        ws.list(directory).await
    }

    /// Load every persisted record under `directory` into the in-memory maps.
    ///
    /// A record whose file cannot be read or parsed is dropped from the map, so
    /// the warnings below are the only trace that it ever existed (WI#321): at
    /// debug it was invisible under the default log filter and the record then
    /// also vanished from every listing and schedule. `kind` names the record
    /// family so the warning reads without a stack of surrounding context. One
    /// aggregate warning per kind reports the total dropped (WI#964), counting
    /// each failed directory listing once (WI#979).
    ///
    /// The per-file warning carries UUID-validated identifiers, the operator-facing path
    /// and a static error class. Directory slugs in that path can derive from
    /// user-authored names. The raw serde error quotes the stored value it choked
    /// on — message text or tool output for thread, step and event records — so
    /// it stays at `debug!` (WI#321 NY-18/OA-8).
    async fn load_map<T, F, Fut>(
        &self,
        ws: &Workspace,
        directory: &str,
        kind: &'static str,
        on_value: F,
    ) where
        T: DeserializeOwned,
        F: Fn(T) -> Fut,
        Fut: std::future::Future<Output = ()>,
    {
        let (entries, listing_failures) = self.file_entries(ws, directory, &[".json"]).await;
        let mut dropped_records = listing_failures;
        for entry in entries {
            match self.read_workspace(ws, &entry.path).await {
                Ok(doc) => match serde_json::from_str::<T>(&doc.content) {
                    Ok(value) => on_value(value).await,
                    Err(e) => {
                        dropped_records += 1;
                        let record_id = record_id_hint(&doc.content).describe();
                        warn!(
                            kind = %kind,
                            path = ?entry.path,
                            record_id = %record_id,
                            error_kind = %parse_error_kind(&e),
                            line = e.line(),
                            column = e.column(),
                            "dropping {kind} record: failed to parse"
                        );
                        debug!(
                            kind = %kind,
                            path = ?entry.path,
                            record_id = %record_id,
                            "dropping {kind} record: parse error: {e}"
                        );
                    }
                },
                Err(e) => {
                    dropped_records += 1;
                    warn!(
                        kind = %kind,
                        path = ?entry.path,
                        record_id = "unknown",
                        "dropping {kind} record: failed to read"
                    );
                    debug!(kind = %kind, path = ?entry.path, "dropping {kind} record: read error: {e}");
                }
            }
        }
        if dropped_records > 0 {
            warn!(
                kind = %kind,
                dropped_records,
                "engine boot: dropped {kind} records after read, parse, or listing failures; \
                 repair the stored files or restore directory access to recover them"
            );
        }
    }

    /// List files under a directory, recursing one level into subdirectories.
    /// Listing failures warn with a static error class; full backend errors stay
    /// at debug. The second return value counts failed listings, not an unreliable
    /// estimate of the records hidden by them.
    async fn file_entries(
        &self,
        ws: &Workspace,
        directory: &str,
        extensions: &[&str],
    ) -> (Vec<WorkspaceEntry>, usize) {
        let top = match self.list_workspace(ws, directory).await {
            Ok(entries) => entries,
            Err(error) => {
                warn_workspace_listing_failure(directory, &error);
                return (Vec::new(), 1);
            }
        };

        let mut files = Vec::new();
        let mut listing_failures = 0usize;
        for entry in top {
            if entry.is_directory {
                match self.list_workspace(ws, &entry.path).await {
                    Ok(children) => files.extend(children.into_iter().filter(|child| {
                        !child.is_directory
                            && extensions.iter().any(|ext| child.path.ends_with(ext))
                    })),
                    Err(error) => {
                        listing_failures += 1;
                        warn_workspace_listing_failure(&entry.path, &error);
                    }
                }
            } else if extensions.iter().any(|ext| entry.path.ends_with(ext)) {
                files.push(entry);
            }
        }
        (files, listing_failures)
    }

    async fn persist_json<T: serde::Serialize>(&self, path: String, value: &T) {
        if let Err(error) = self.persist_json_result(&path, value).await {
            debug!(path = %path, %error, "failed to persist engine state");
        }
    }

    /// Preserve an unloadable default before replacement (WI#535). Workspace
    /// paths are DB documents, so copy first rather than deleting the source:
    /// a failed replacement must leave the original available at its old path.
    /// The reserved backup namespace keeps evidence out of search/model writes
    /// and the project boot scan. Called under `project_write_lock`.
    async fn preserve_unloadable_default_project(
        &self,
        path: &str,
        project_id: ProjectId,
    ) -> Result<Option<String>, EngineError> {
        let Some(ws) = self.workspace.as_ref() else {
            return Ok(None);
        };
        // Only preserve the scope that the subsequent write will replace.
        let existing = match self.read_workspace_primary(ws, path).await {
            Ok(doc) => doc,
            Err(crate::error::WorkspaceError::DocumentNotFound { .. }) => return Ok(None),
            Err(_) => {
                return Err(EngineError::Store {
                    reason: format!("cannot read default project before replacement at {path:?}"),
                });
            }
        };
        // A transient boot-read failure can leave a now-readable record out
        // of the map too. Preserve that evidence instead of overwriting its
        // custom metadata just because the second read succeeded.
        if self.projects.read().await.contains_key(&project_id)
            && serde_json::from_str::<Project>(&existing.content).is_ok()
        {
            return Ok(None);
        }

        // A UUID suffix prevents a second recovery (even in the same clock
        // tick or after a clock rollback) from overwriting earlier evidence.
        let backup_path = format!(
            "backups/{path}.unloadable-{}-{}",
            chrono::Utc::now().format("%Y%m%dT%H%M%S%.9fZ"),
            Uuid::new_v4()
        );
        ws.write_backup_snapshot(&backup_path, &existing.content)
            .await
            .map_err(|_| EngineError::Store {
                reason: format!(
                    "cannot preserve unloadable default project at {path:?} in {backup_path:?}"
                ),
            })?;
        Ok(Some(backup_path))
    }

    async fn persist_json_result<T: serde::Serialize>(
        &self,
        path: &str,
        value: &T,
    ) -> Result<(), EngineError> {
        let Some(ws) = self.workspace.as_ref() else {
            return Ok(());
        };
        let json = serde_json::to_string_pretty(value).map_err(|error| EngineError::Store {
            reason: format!("failed to serialize engine state at {path}: {error}"),
        })?;
        ws.write(path, &json)
            .await
            .map(|_| ())
            .map_err(|error| EngineError::Store {
                reason: format!("failed to persist engine state at {path}: {error}"),
            })
    }

    async fn persist_text(&self, path: String, content: &str) {
        let Some(ws) = self.workspace.as_ref() else {
            return;
        };
        if let Err(e) = ws.write(&path, content).await {
            debug!(path = %path, "failed to persist engine text: {e}");
        }
    }

    fn mission_secret_prefix(id: MissionId) -> String {
        format!("engine_v2_mission_webhook_{}_", id.0.simple())
    }

    fn mission_secret_ref_from_json(value: &serde_json::Value) -> Option<String> {
        value
            .pointer("/cadence/Webhook/secret_ref")
            .and_then(serde_json::Value::as_str)
            .map(str::to_string)
    }

    fn validate_mission_secret_ref(id: MissionId, name: &str) -> Result<(), EngineError> {
        if name.starts_with(&Self::mission_secret_prefix(id)) {
            return Ok(());
        }
        Err(EngineError::Store {
            reason: format!("invalid webhook secret reference for mission {id}"),
        })
    }

    fn mission_webhook_secret(mission: &Mission) -> Option<&str> {
        match &mission.cadence {
            lunarwing_engine::MissionCadence::Webhook { secret, .. } => secret.as_deref(),
            _ => None,
        }
    }

    fn mission_json(
        mission: &Mission,
        secret_ref: Option<&MissionSecretRef>,
    ) -> Result<String, EngineError> {
        let mut value = serde_json::to_value(mission).map_err(|error| EngineError::Store {
            reason: format!("failed to serialize mission {}: {error}", mission.id),
        })?;
        if let Some(secret_ref) = secret_ref {
            let webhook = value
                .pointer_mut("/cadence/Webhook")
                .and_then(serde_json::Value::as_object_mut)
                .ok_or_else(|| EngineError::Store {
                    reason: format!(
                        "mission {} secret reference has no webhook cadence",
                        mission.id
                    ),
                })?;
            webhook.remove("secret");
            webhook.insert(
                "secret_ref".to_string(),
                serde_json::Value::String(secret_ref.name.clone()),
            );
        }
        serde_json::to_string_pretty(&value).map_err(|error| EngineError::Store {
            reason: format!("failed to serialize mission {}: {error}", mission.id),
        })
    }

    async fn create_mission_secret(
        &self,
        mission: &Mission,
        plaintext: &str,
    ) -> Result<MissionSecretRef, EngineError> {
        let store = self
            .secrets_store
            .as_ref()
            .ok_or_else(|| EngineError::Store {
                reason: format!(
                    "secure secrets storage is required for webhook mission {}",
                    mission.id
                ),
            })?;
        let name = format!(
            "{}{}",
            Self::mission_secret_prefix(mission.id),
            Uuid::new_v4().simple()
        );
        store
            .create(
                &mission.user_id,
                CreateSecretParams::new(&name, plaintext)
                    .with_provider(MISSION_WEBHOOK_SECRET_PROVIDER),
            )
            .await
            .map_err(|error| EngineError::Store {
                reason: format!(
                    "failed to encrypt webhook secret for mission {}: {error}",
                    mission.id
                ),
            })?;
        Ok(MissionSecretRef {
            user_id: mission.user_id.clone(),
            name,
        })
    }

    async fn remove_mission_secret(&self, mission_id: MissionId, secret_ref: &MissionSecretRef) {
        let Some(store) = self.secrets_store.as_ref() else {
            return;
        };
        if let Err(error) = store.delete(&secret_ref.user_id, &secret_ref.name).await {
            warn!(%mission_id, %error, "failed to remove obsolete encrypted mission secret");
        }
    }

    async fn prepare_mission_secret(
        &self,
        mission: &Mission,
        previous: Option<&MissionSecretRef>,
    ) -> Result<(Option<MissionSecretRef>, Option<MissionSecretRef>), EngineError> {
        let Some(plaintext) = Self::mission_webhook_secret(mission) else {
            return Ok((None, None));
        };
        if self.workspace.is_none() {
            return Ok((None, None));
        }
        if let Some(previous) = previous
            && previous.user_id == mission.user_id
        {
            Self::validate_mission_secret_ref(mission.id, &previous.name)?;
            let decrypted = self
                .secrets_store
                .as_ref()
                .ok_or_else(|| EngineError::Store {
                    reason: format!(
                        "secure secrets storage is required for webhook mission {}",
                        mission.id
                    ),
                })?
                .get_decrypted(&previous.user_id, &previous.name)
                .await
                .map_err(|error| EngineError::Store {
                    reason: format!(
                        "failed to read webhook secret for mission {}: {error}",
                        mission.id
                    ),
                })?;
            if bool::from(decrypted.expose().as_bytes().ct_eq(plaintext.as_bytes())) {
                return Ok((Some(previous.clone()), None));
            }
        }
        let created = self.create_mission_secret(mission, plaintext).await?;
        Ok((Some(created.clone()), Some(created)))
    }

    async fn persist_mission_json(
        &self,
        path: &str,
        mission: &Mission,
        secret_ref: Option<&MissionSecretRef>,
    ) -> Result<(), EngineError> {
        let Some(ws) = self.workspace.as_ref() else {
            return Ok(());
        };
        let json = Self::mission_json(mission, secret_ref)?;
        ws.write(path, &json)
            .await
            .map_err(|error| EngineError::Store {
                reason: format!("failed to persist mission {}: {error}", mission.id),
            })?;
        Ok(())
    }

    async fn hydrate_mission_secret(
        &self,
        path: &str,
        raw: &serde_json::Value,
        mut mission: Mission,
    ) -> Result<(Mission, Option<MissionSecretRef>), EngineError> {
        if !matches!(
            &mission.cadence,
            lunarwing_engine::MissionCadence::Webhook { .. }
        ) {
            return Ok((mission, None));
        }

        if let Some(name) = Self::mission_secret_ref_from_json(raw) {
            Self::validate_mission_secret_ref(mission.id, &name)?;
            let secret_ref = MissionSecretRef {
                user_id: mission.user_id.clone(),
                name,
            };
            let decrypted = self
                .secrets_store
                .as_ref()
                .ok_or_else(|| EngineError::Store {
                    reason: format!(
                        "secure secrets storage is required to load webhook mission {}",
                        mission.id
                    ),
                })?
                .get_decrypted(&secret_ref.user_id, &secret_ref.name)
                .await
                .map_err(|error| EngineError::Store {
                    reason: format!(
                        "failed to decrypt webhook secret for mission {}: {error}",
                        mission.id
                    ),
                })?;
            if let lunarwing_engine::MissionCadence::Webhook { secret, .. } = &mut mission.cadence {
                *secret = Some(decrypted.expose().to_string());
            }
            if raw.pointer("/cadence/Webhook/secret").is_some() {
                self.persist_mission_json(path, &mission, Some(&secret_ref))
                    .await?;
            }
            return Ok((mission, Some(secret_ref)));
        }

        let Some(plaintext) = Self::mission_webhook_secret(&mission).map(str::to_string) else {
            return Ok((mission, None));
        };
        let secret_ref = self.create_mission_secret(&mission, &plaintext).await?;
        if let Err(error) = self
            .persist_mission_json(path, &mission, Some(&secret_ref))
            .await
        {
            self.remove_mission_secret(mission.id, &secret_ref).await;
            return Err(error);
        }
        Ok((mission, Some(secret_ref)))
    }

    async fn cleanup_stale_mission(
        &self,
        ws: &Workspace,
        path: &str,
        mut mission: Mission,
    ) -> Result<bool, EngineError> {
        match ws.delete(path).await {
            Ok(()) => Ok(true),
            Err(delete_error) => {
                // If stale deletion is unavailable, fail the duplicate closed and
                // overwrite it without plaintext or a secret reference.
                mission.status = MissionStatus::Failed;
                self.persist_mission_json(path, &mission, None)
                    .await
                    .map_err(|scrub_error| EngineError::Store {
                        reason: format!(
                            "failed to delete stale mission {path}: {delete_error}; \
                             failed to scrub stale mission: {scrub_error}"
                        ),
                    })?;
                warn!(
                    %path,
                    %delete_error,
                    "stale mission could not be deleted; scrubbed and disabled instead"
                );
                Ok(false)
            }
        }
    }

    /// Preserve an unparseable `mission.json` in the reserved `backups/`
    /// namespace (WI#576, note 17058 point 3).
    ///
    /// A record that fails to deserialize as `Mission` is dropped from the
    /// loaded set, but the document itself stays in the workspace and is read
    /// again at every boot, so the loss repeats with no material an operator
    /// can inspect. The copy keeps the exact bytes that failed. It lands under
    /// `backups/` — reserved and chunk-free, same namespace as the
    /// unloadable-default-project snapshot — so the project boot scan
    /// (`engine/projects/*/missions/*`) never revisits it.
    ///
    /// The copy is named by the SHA-256 of those bytes. A record whose bytes
    /// stay the same from boot to boot therefore keeps one copy, rewritten in
    /// place, instead of gaining one per boot; nothing prunes these copies,
    /// so a per-boot name would grow without bound. A record that changed
    /// and still fails gets a copy of its own.
    ///
    /// Evidence collection must never fail a boot: a failed copy warns and
    /// returns `None`, and the caller still drops the record.
    async fn quarantine_unparseable_mission(
        &self,
        ws: &Workspace,
        path: &str,
        content: &str,
    ) -> Option<String> {
        let quarantine_path = unparseable_mission_copy_path(path, content);
        match ws.write_backup_snapshot(&quarantine_path, content).await {
            Ok(()) => Some(quarantine_path),
            Err(error) => {
                warn!(
                    path = ?path,
                    %error,
                    "could not quarantine unparseable mission.json"
                );
                None
            }
        }
    }

    /// Record one quarantined mission and publish an operator alert
    /// (WI#1185).
    ///
    /// The record is never repaired here: inventing a `cadence` would silently
    /// stop scheduled work, and the drop itself stays a drop. What this adds
    /// is the missing escalation half — a per-boot tally of how long the same
    /// bytes have been quarantined, plus a user-facing alert an operator can
    /// read without log access.
    ///
    /// Every step is best-effort. A failed tally write or alert publish warns
    /// and returns; the caller still drops the record and still counts it.
    async fn publish_mission_quarantine_alert(
        &self,
        ws: &Workspace,
        path: &str,
        content: &str,
        diagnosis: &MissionQuarantineDiagnosis,
    ) {
        let digest = content_sha256(content);
        let tally_path = mission_quarantine_tally_path(path);
        let previous = match self.read_workspace_primary(ws, &tally_path).await {
            Ok(document) => mission_quarantine_tally(&document.content),
            Err(crate::error::WorkspaceError::DocumentNotFound { .. }) => None,
            Err(_) => {
                warn!(
                    path = ?tally_path,
                    "could not read mission quarantine tally; preserving prior evidence"
                );
                return;
            }
        };
        let unchanged = previous
            .as_ref()
            .is_some_and(|tally| tally.content_sha256 == digest);
        let boots = if unchanged {
            previous
                .as_ref()
                .map_or(1, |tally| tally.boots.saturating_add(1))
        } else {
            1
        };
        let first_seen = if unchanged {
            previous.as_ref().map_or_else(
                || chrono::Utc::now().to_rfc3339(),
                |tally| tally.first_seen.clone(),
            )
        } else {
            chrono::Utc::now().to_rfc3339()
        };
        let tally = MissionQuarantineTally {
            content_sha256: digest.clone(),
            boots,
            first_seen: first_seen.clone(),
        };
        if let Err(error) = self.persist_json_result(&tally_path, &tally).await {
            warn!(
                path = ?tally_path,
                %error,
                "could not persist mission quarantine tally; escalation will not advance"
            );
        }

        let alert_path = mission_quarantine_alert_path(path);
        let alert = MissionQuarantineAlert {
            kind: "mission.quarantined".to_owned(),
            mission_id: diagnosis.mission_id.clone(),
            mission_path: path.to_owned(),
            quarantine_path: diagnosis.quarantine_path.clone(),
            error_kind: diagnosis.error_kind.to_owned(),
            field: diagnosis.field.to_owned(),
            missing_field: diagnosis.missing_field.to_owned(),
            absent_required_fields: diagnosis
                .absent_required_fields
                .iter()
                .map(|field| (*field).to_owned())
                .collect(),
            line: diagnosis.position.0,
            column: diagnosis.position.1,
            content_bytes: content.len(),
            content_sha256: digest,
            boots_quarantined: boots,
            first_seen,
            unchanged_since_first_quarantine: unchanged,
        };
        match self.persist_json_result(&alert_path, &alert).await {
            Ok(()) => warn!(
                path = ?path,
                alert = %alert_path,
                boots_quarantined = boots,
                unchanged_since_first_quarantine = unchanged,
                "mission record quarantined again; its scheduled work is not running"
            ),
            Err(error) => warn!(
                path = ?path,
                %error,
                "could not publish mission quarantine alert; the drop is log-only"
            ),
        }

        // Once per escalation window rather than every boot: the alert
        // document already carries the standing count, so repeating the
        // escalation line on each boot only adds noise to the same log the
        // per-record drop WARN already occupies. The count itself is unbounded
        // and saturating, so a record that never gets repaired keeps its real
        // age in the alert.
        if unchanged && boots.is_multiple_of(MISSION_QUARANTINE_ESCALATION_BOOTS) {
            warn!(
                path = ?path,
                alert = %alert_path,
                boots_quarantined = boots,
                "mission record unchanged since quarantine; no repair has happened"
            );
        }
    }

    /// Publish the alert for a quarantined record, or record its retirement.
    ///
    /// A retired record keeps being dropped — retirement is a decision about
    /// the record, never a licence to invent one — but it stops escalating: no
    /// alert, no tally, no per-window escalation line (WI#1185).
    async fn record_quarantined_mission(
        &self,
        ws: &Workspace,
        path: &str,
        content: &str,
        diagnosis: &MissionQuarantineDiagnosis,
        published: &HashSet<String>,
        retired: &HashSet<String>,
    ) {
        if retired.contains(path) {
            self.retire_quarantined_mission(ws, path, published, "quarantined")
                .await;
            return;
        }
        self.publish_mission_quarantine_alert(ws, path, content, diagnosis)
            .await;
    }

    /// File names in the quarantine namespace, including candidate retirement
    /// markers. Only validated markers can affect a record (WI#1185).
    ///
    /// One listing per boot, taken before the project scan, so the recovery
    /// check below costs nothing for a tenant that has never quarantined a
    /// mission instead of two existence probes per loaded mission.
    async fn mission_quarantine_documents(&self, ws: &Workspace) -> HashSet<String> {
        match self
            .list_workspace_primary(ws, MISSION_QUARANTINE_ALERT_DIR)
            .await
        {
            Ok(entries) => entries
                .into_iter()
                .filter(|entry| !entry.is_directory)
                .map(|entry| entry.name().to_owned())
                .collect(),
            Err(error) => {
                debug!(
                    directory = ?MISSION_QUARANTINE_ALERT_DIR,
                    %error,
                    "could not list mission quarantine alerts; recovery checks are skipped"
                );
                HashSet::new()
            }
        }
    }

    /// A parseable replacement can still fail selection or secret hydration.
    /// Keep the original tally and backup, but don't report the old parse
    /// diagnosis as current. Never copy a secret reference or an error string.
    ///
    /// For a retired record, withdraw any prior diagnosis and tally before
    /// stale duplicate cleanup can remove the record from future scans.
    async fn mark_mission_recovery_pending(
        &self,
        ws: &Workspace,
        path: &str,
        published: &HashSet<String>,
        retired: &HashSet<String>,
        reason: &'static str,
    ) {
        if retired.contains(path) {
            self.retire_quarantined_mission(ws, path, published, reason)
                .await;
            return;
        }
        if !published.contains(&mission_quarantine_alert_name(path))
            && !published.contains(&mission_quarantine_tally_name(path))
        {
            return;
        }
        let alert = serde_json::json!({
            "kind": "mission.recovery_pending",
            "mission_path": path,
            "reason": reason,
        });
        if self
            .persist_json_result(&mission_quarantine_alert_path(path), &alert)
            .await
            .is_err()
        {
            warn!(?path, "could not update outstanding mission recovery alert");
        }
    }

    /// Mission record paths an operator has deliberately retired (WI#1185).
    ///
    /// Match the exact name recovery will withdraw, using the normalized
    /// mission path. Leave unrelated documents and backup copies alone.
    async fn retired_mission_paths(
        &self,
        ws: &Workspace,
        published: &HashSet<String>,
    ) -> HashSet<String> {
        let mut retired = HashSet::new();
        for name in published.iter().filter(|name| name.starts_with("retired-")) {
            let marker = format!("{MISSION_QUARANTINE_ALERT_DIR}/{name}");
            match self.read_workspace_primary(ws, &marker).await {
                Ok(document) => match mission_retirement_target(&document.content) {
                    Some(path) if *name == mission_quarantine_retirement_name(&path) => {
                        retired.insert(path);
                    }
                    Some(_) => warn!(
                        path = ?marker,
                        "ignoring mission retirement marker whose filename does not match mission_path"
                    ),
                    None => warn!(
                        path = ?marker,
                        "ignoring mission retirement marker without a valid mission_path"
                    ),
                },
                Err(error) => warn!(
                    path = ?marker,
                    %error,
                    "could not read mission retirement marker; the record keeps its quarantine"
                ),
            }
        }
        retired
    }

    /// Stop escalating a record an operator retired (WI#1185).
    ///
    /// Retirement is a decision about the *record*, so the alert and tally that
    /// would otherwise escalate forever are withdrawn here. The quarantine copy
    /// under `backups/` is evidence and is never touched. A record that later
    /// loads again withdraws its own retirement instead.
    async fn retire_quarantined_mission(
        &self,
        ws: &Workspace,
        path: &str,
        published: &HashSet<String>,
        reason: &'static str,
    ) {
        let mut withdrawn = 0usize;
        let mut failed = 0usize;
        for name in mission_quarantine_escalation_names(path) {
            if !published.contains(&name) {
                continue;
            }
            let stale = format!("{MISSION_QUARANTINE_ALERT_DIR}/{name}");
            match ws.delete(&stale).await {
                Ok(()) => withdrawn += 1,
                Err(error) => {
                    failed += 1;
                    warn!(
                        path = ?stale,
                        %error,
                        "could not withdraw mission quarantine evidence for a retired record"
                    );
                }
            }
        }
        if failed > 0 {
            warn!(
                path = ?path,
                reason,
                withdrawn,
                failed,
                "mission record is retired; quarantine cleanup incomplete"
            );
        } else if withdrawn > 0 {
            warn!(
                path = ?path,
                reason,
                documents = withdrawn,
                "mission record is retired; outstanding quarantine diagnostics withdrawn"
            );
        } else {
            info!(
                path = ?path,
                reason,
                "mission record is retired; it stays dropped and no longer escalates"
            );
        }
    }

    /// Only withdraw a decision validated for the record that loaded. A
    /// matching filename alone does not establish which record it retires.
    async fn withdraw_mission_retirement(
        &self,
        ws: &Workspace,
        path: &str,
        retired: &HashSet<String>,
    ) {
        if !retired.contains(path) {
            return;
        }
        let name = mission_quarantine_retirement_name(path);
        let stale = format!("{MISSION_QUARANTINE_ALERT_DIR}/{name}");
        match ws.delete(&stale).await {
            Ok(()) => info!(
                path = ?stale,
                "mission retirement withdrawn; the record loads again"
            ),
            Err(error) => warn!(
                path = ?stale,
                %error,
                "could not withdraw mission retirement marker; the record still loads"
            ),
        }
    }

    /// Withdraw the alert and tally for a mission record that now loads
    /// (WI#1185).
    ///
    /// The recovery check only runs for paths that have a record at all, so
    /// deleting a still-broken file (operator or hygiene) leaves the alert
    /// standing with its quarantine copy rather than silently clearing it.
    ///
    /// A document that is not in `published` is a no-op; a delete failure
    /// warns and leaves the alert in place, because a stale alert is far
    /// cheaper than a false "repaired".
    async fn clear_mission_quarantine_alert(
        &self,
        ws: &Workspace,
        path: &str,
        published: &HashSet<String>,
    ) {
        for name in [
            mission_quarantine_alert_name(path),
            mission_quarantine_tally_name(path),
        ] {
            if !published.contains(&name) {
                continue;
            }
            let stale = format!("{MISSION_QUARANTINE_ALERT_DIR}/{name}");
            match ws.delete(&stale).await {
                Ok(()) => info!(
                    path = ?stale,
                    "mission quarantine alert withdrawn; the record loads again"
                ),
                Err(error) => warn!(
                    path = ?stale,
                    %error,
                    "could not withdraw mission quarantine alert; it stays as a stale alert"
                ),
            }
        }
    }

    /// Load missions from within each project directory.
    ///
    /// Scans `engine/projects/*/missions/*/mission.json`. Returns the number
    /// of mission records or listings dropped for a read, parse or hydration failure so
    /// the caller can surface a boot-level alert (WI#930, WI#963).
    async fn load_missions_from_projects(&self, ws: &Workspace) -> Result<usize, EngineError> {
        let mut dropped = 0usize;
        // Taken before the scan so a record that loads can be told apart from
        // one that never had an alert, without probing per mission (WI#1185).
        let published_alerts = self.mission_quarantine_documents(ws).await;
        // Read only when the namespace holds a retirement marker, so a tenant
        // that never retired anything pays nothing.
        let retired = self.retired_mission_paths(ws, &published_alerts).await;
        let project_dirs = match self.list_workspace_primary(ws, PROJECTS_PREFIX).await {
            Ok(entries) => entries,
            Err(e) => {
                dropped += 1;
                warn!(
                    path = ?PROJECTS_PREFIX,
                    "dropping missions: failed to list project directories"
                );
                debug!(path = ?PROJECTS_PREFIX, "dropping missions: project listing error: {e}");
                Vec::new()
            }
        };

        let mut candidates = Vec::new();
        for proj_entry in project_dirs {
            if !proj_entry.is_directory {
                continue;
            }
            let missions_dir = format!("{}/missions", proj_entry.path);
            let mission_dirs = match self.list_workspace_primary(ws, &missions_dir).await {
                Ok(entries) => entries,
                Err(e) => {
                    dropped += 1;
                    warn!(
                        path = ?missions_dir,
                        "dropping missions: failed to list mission directories"
                    );
                    debug!(path = ?missions_dir, "dropping missions: mission listing error: {e}");
                    continue;
                }
            };
            for mission_entry in mission_dirs {
                if !mission_entry.is_directory {
                    continue;
                }
                let mission_file = format!("{}/mission.json", mission_entry.path);
                let doc = match self.read_workspace_primary(ws, &mission_file).await {
                    Ok(doc) => doc,
                    Err(e) => {
                        dropped += 1;
                        warn!(
                            path = ?mission_file,
                            record_id = "unknown",
                            "dropping mission: failed to read mission.json"
                        );
                        debug!(path = ?mission_file, "dropping mission: read error: {e}");
                        continue;
                    }
                };
                match serde_json::from_str::<serde_json::Value>(&doc.content) {
                    Ok(raw) => match parse_mission_document(&doc.content, &raw) {
                        Ok(mission) => candidates.push((mission_file, raw, mission)),
                        Err(e) => {
                            // No explicit mission-name field is logged on this
                            // failure path; the raw serde error stays at `debug!`
                            // (WI#321 NY-18). The operator-facing path stays at
                            // `warn!`; its directory slugs can carry user-authored
                            // project and mission names (OA-8). Validate the
                            // stored id too: corrupt ids can contain arbitrary
                            // text or newlines (OF-1).
                            dropped += 1;
                            let mission_id = record_uuid_field(&raw, "id")
                                .unwrap_or_else(|| "unknown".to_owned());
                            let quarantine = self
                                .quarantine_unparseable_mission(ws, &mission_file, &doc.content)
                                .await;
                            let diagnosis = MissionQuarantineDiagnosis {
                                mission_id,
                                error_kind: parse_error_kind(&e),
                                field: mission_parse_field(&raw, &e).unwrap_or("unknown"),
                                missing_field: mission_missing_field(&e).unwrap_or("unknown"),
                                absent_required_fields: mission_absent_required_fields(&raw),
                                position: (e.line(), e.column()),
                                quarantine_path: quarantine,
                            };
                            warn!(
                                path = ?mission_file,
                                mission_id = %diagnosis.mission_id,
                                error_kind = %diagnosis.error_kind,
                                field = diagnosis.field,
                                missing_field = diagnosis.missing_field,
                                absent_required_fields = ?diagnosis.absent_required_fields,
                                content_bytes = doc.content.len(),
                                quarantine = ?diagnosis.quarantine_path,
                                line = e.line(),
                                column = e.column(),
                                "dropping mission: failed to parse"
                            );
                            debug!(
                                path = ?mission_file,
                                mission_id = %diagnosis.mission_id,
                                "dropping mission: parse error: {e}"
                            );
                            self.record_quarantined_mission(
                                ws,
                                &mission_file,
                                &doc.content,
                                &diagnosis,
                                &published_alerts,
                                &retired,
                            )
                            .await;
                        }
                    },
                    Err(e) => {
                        dropped += 1;
                        let quarantine = self
                            .quarantine_unparseable_mission(ws, &mission_file, &doc.content)
                            .await;
                        let diagnosis = MissionQuarantineDiagnosis {
                            mission_id: "unknown".to_owned(),
                            error_kind: parse_error_kind(&e),
                            field: "unknown",
                            missing_field: "unknown",
                            absent_required_fields: Vec::new(),
                            position: (e.line(), e.column()),
                            quarantine_path: quarantine,
                        };
                        warn!(
                            path = ?mission_file,
                            record_id = "unknown",
                            error_kind = %diagnosis.error_kind,
                            content_bytes = doc.content.len(),
                            quarantine = ?diagnosis.quarantine_path,
                            line = e.line(),
                            column = e.column(),
                            "dropping mission: failed to parse mission.json"
                        );
                        debug!(
                            path = ?mission_file,
                            "dropping mission: mission.json parse error: {e}"
                        );
                        self.record_quarantined_mission(
                            ws,
                            &mission_file,
                            &doc.content,
                            &diagnosis,
                            &published_alerts,
                            &retired,
                        )
                        .await;
                    }
                }
            }
        }

        // Select the authoritative document before secret hydration. A broken
        // newest secret must not reactivate an older duplicate mission.
        candidates.sort_by(|(left, _, _), (right, _, _)| left.cmp(right));
        let mut selected: HashMap<MissionId, (String, serde_json::Value, Mission)> = HashMap::new();
        let mut discovered_paths: HashMap<MissionId, HashSet<String>> = HashMap::new();
        let mut stale_candidates = Vec::new();
        for (path, raw, mission) in candidates {
            discovered_paths
                .entry(mission.id)
                .or_default()
                .insert(path.clone());
            let replace = selected
                .get(&mission.id)
                .is_none_or(|(_, _, current)| mission.updated_at >= current.updated_at);
            if replace {
                if let Some(previous) = selected.insert(mission.id, (path, raw, mission)) {
                    stale_candidates.push(previous);
                }
            } else {
                stale_candidates.push((path, raw, mission));
            }
        }

        for (path, _, mission) in stale_candidates {
            let mission_id = mission.id;
            self.mark_mission_recovery_pending(
                ws,
                &path,
                &published_alerts,
                &retired,
                "superseded",
            )
            .await;
            if self.cleanup_stale_mission(ws, &path, mission).await?
                && let Some(paths) = discovered_paths.get_mut(&mission_id)
            {
                paths.remove(&path);
            }
        }

        let mut loaded = Vec::new();
        for (path, raw, mission) in selected.into_values() {
            match self.hydrate_mission_secret(&path, &raw, mission).await {
                Ok((mission, secret_ref)) => loaded.push((path, mission, secret_ref)),
                Err(_) => {
                    dropped += 1;
                    warn!(%path, "skipping mission whose webhook secret could not be loaded");
                    self.mark_mission_recovery_pending(
                        ws,
                        &path,
                        &published_alerts,
                        &retired,
                        "hydration_failed",
                    )
                    .await;
                }
            }
        }

        let mut recovered = Vec::new();
        {
            let mut missions = self.missions.write().await;
            let mut paths = self.mission_paths.write().await;
            let mut secret_refs = self.mission_secret_refs.write().await;
            for (path, mission, secret_ref) in loaded {
                if let Some(mission_paths) = discovered_paths.remove(&mission.id) {
                    paths.insert(mission.id, mission_paths);
                }
                if let Some(secret_ref) = secret_ref {
                    secret_refs.insert(mission.id, secret_ref);
                } else {
                    secret_refs.remove(&mission.id);
                }
                missions.insert(mission.id, mission);
                if !published_alerts.is_empty() {
                    recovered.push(path);
                }
            }
        }
        // Workspace I/O must not run under the in-memory mission locks.
        for path in recovered {
            self.clear_mission_quarantine_alert(ws, &path, &published_alerts)
                .await;
            // A retired record that loads again is no longer retired: the
            // marker must not silently suppress a future quarantine of the
            // same path (WI#1185).
            self.withdraw_mission_retirement(ws, &path, &retired).await;
        }
        if dropped > 0 {
            // WI#930/WI#963: a dropped mission keeps no schedule, so its work
            // silently stops. One boot-level alert names the loss explicitly
            // instead of leaving it to per-file warns that scroll away.
            warn!(
                mission_records = dropped,
                "engine boot: mission records were dropped; \
                 their scheduled work will not run until the stored files are repaired"
            );
        }
        Ok(dropped)
    }

    /// Backfill threads referenced by missions but not yet in the in-memory map.
    ///
    /// Tries the full thread file first (active path in DB), then falls back to
    /// archive summaries for threads that were deleted before data-retention was
    /// fixed.
    async fn backfill_archived_threads(&self, ws: &Workspace) {
        // Collect thread IDs referenced by missions but missing from threads map
        let missions = self.missions.read().await.clone();
        let threads = self.threads.read().await;
        let missing: Vec<ThreadId> = missions
            .values()
            .flat_map(|m| m.thread_history.iter().copied())
            .filter(|tid| !threads.contains_key(tid))
            .collect();
        drop(threads);

        if missing.is_empty() {
            return;
        }

        let mut backfilled = 0usize;

        // First pass: try loading full Thread from active path in DB
        let mut still_missing = Vec::new();
        for tid in &missing {
            if let Ok(doc) = ws.read(&thread_path(*tid)).await
                && let Ok(thread) = serde_json::from_str::<Thread>(&doc.content)
            {
                self.threads.write().await.insert(thread.id, thread);
                backfilled += 1;
            } else {
                still_missing.push(tid.0.to_string());
            }
        }

        // Second pass: fall back to archive summaries for legacy-deleted threads
        if !still_missing.is_empty() {
            let missing_set: std::collections::HashSet<String> =
                still_missing.into_iter().collect();
            if let Ok(archive_entries) = ws.list(THREAD_ARCHIVE_PREFIX).await {
                for entry in archive_entries {
                    if entry.is_directory {
                        continue;
                    }
                    let Ok(doc) = ws.read(&entry.path).await else {
                        continue;
                    };
                    if let Ok(summary) = serde_json::from_str::<ThreadArchiveSummary>(&doc.content)
                        && missing_set.contains(&summary.thread_id)
                        && let Some(thread) = thread_from_archive(&summary)
                    {
                        self.threads.write().await.insert(thread.id, thread);
                        backfilled += 1;
                    }
                }
            }
        }

        if backfilled > 0 {
            debug!(backfilled, "backfilled mission threads from database");
        }
    }

    /// Get the project slug for a project_id, falling back to a short UUID.
    async fn project_slug(&self, project_id: ProjectId) -> String {
        self.projects
            .read()
            .await
            .get(&project_id)
            .map(|p| slugify(&p.name, &p.id.0.to_string()))
            .unwrap_or_else(|| {
                let short = &project_id.0.to_string()[..8];
                format!("unknown--{short}")
            })
    }

    async fn delete_workspace_file(&self, path: &str) {
        let Some(ws) = self.workspace.as_ref() else {
            return;
        };
        if let Err(e) = ws.delete(path).await {
            debug!(path = %path, "failed to delete engine file: {e}");
        }
    }

    /// Persist a MemoryDoc to workspace. Knowledge docs use frontmatter+markdown,
    /// special docs (orchestrator, prompts) use their native format, and internal
    /// docs use JSON.
    async fn persist_doc(&self, doc: &MemoryDoc) -> Result<(), EngineError> {
        let new_path = doc_workspace_path(doc);

        // Choose serialization format based on path
        let content = if is_orchestrator_code_path(&new_path) {
            // Orchestrator Python: store raw content (the Python source code)
            doc.content.clone()
        } else if new_path.ends_with(".md") {
            // Knowledge docs and prompt overlays: frontmatter + content
            serialize_knowledge_doc(doc)
        } else {
            // Everything else: JSON
            serde_json::to_string_pretty(doc).map_err(|error| EngineError::Store {
                reason: format!("failed to serialize memory document at {new_path}: {error}"),
            })?
        };

        if let Some(ws) = &self.workspace {
            ws.write(&new_path, &content)
                .await
                .map_err(|error| EngineError::Store {
                    reason: format!("failed to persist memory document at {new_path}: {error}"),
                })?;
        }

        // Preserve the old durable document and its path if the new write fails.
        if let Some(old) = self.doc_paths.read().await.get(&doc.id).cloned()
            && old != new_path
        {
            self.delete_workspace_file(&old).await;
        }
        self.doc_paths.write().await.insert(doc.id, new_path);
        Ok(())
    }

    async fn save_doc(&self, doc: &MemoryDoc) -> Result<(), EngineError> {
        let _guard = self.doc_write_lock.lock().await;
        self.save_doc_locked(doc).await
    }

    async fn save_doc_locked(&self, doc: &MemoryDoc) -> Result<(), EngineError> {
        #[cfg(test)]
        if self
            .fail_next_doc_save
            .swap(false, std::sync::atomic::Ordering::Relaxed)
        {
            return Err(EngineError::Store {
                reason: "injected doc save failure".to_string(),
            });
        }

        self.persist_doc(doc).await?;
        self.docs.write().await.insert(doc.id, doc.clone());
        Ok(())
    }

    async fn save_model_memory_doc(
        &self,
        doc: &MemoryDoc,
        allow_self_modify: bool,
    ) -> Result<(), EngineError> {
        if doc.is_engine_control() && !allow_self_modify {
            return Err(EngineError::AccessDenied {
                user_id: doc.user_id.clone(),
                entity: format!(
                    "engine-control doc '{}' (self-modification disabled)",
                    doc.title
                ),
            });
        }
        self.save_doc(doc).await
    }
}

// ── Path helpers ────────────────────────────────────────────

/// Map a MemoryDoc to its workspace path based on title and type.
fn doc_workspace_path(doc: &MemoryDoc) -> String {
    let id_str = doc.id.0.to_string();

    // Orchestrator code versions → engine/orchestrator/v{N}.py
    if doc.title == ORCHESTRATOR_MAIN_TITLE && doc.tags.contains(&ORCHESTRATOR_CODE_TAG.to_string())
    {
        let version = doc
            .metadata
            .get("version")
            .and_then(|v| v.as_u64())
            .unwrap_or(0);
        return format!("{ORCHESTRATOR_PREFIX}/v{version}.py");
    }

    // Orchestrator failure tracker → engine/orchestrator/failures.json
    if doc.title == ORCHESTRATOR_FAILURES_TITLE {
        return format!("{ORCHESTRATOR_PREFIX}/failures.json");
    }

    // Prompt overlays → engine/prompts/{slug}.md
    if doc.title == PREAMBLE_OVERLAY_TITLE {
        return format!("{ORCHESTRATOR_PREFIX}/codeact-preamble-overlay.md");
    }

    // Fix pattern database → engine/orchestrator/fix-patterns--{project8}.md
    // Stable path per project (no doc-id suffix): the doc is updated in place
    // under one DocId, so a re-seed or rename can never fork a second file.
    // Goal #30 observed three distinct duplicates accumulating from
    // id-suffixed paths. Project-scoped so multiple projects on one store
    // cannot overwrite each other's file.
    if doc.title == FIX_PATTERN_TITLE {
        let project8 = &doc.project_id.0.to_string()[..8];
        return format!("{ORCHESTRATOR_PREFIX}/fix-patterns--{project8}.md");
    }

    // Knowledge docs → engine/knowledge/{type}/{slug}.md
    let type_dir = match doc.doc_type {
        DocType::Summary => "summaries",
        DocType::Lesson => "lessons",
        DocType::Issue => "issues",
        DocType::Spec => "specs",
        DocType::Note => "notes",
        DocType::Skill => "skills",
        DocType::Plan => "plans",
    };
    let slug = slugify(&doc.title, &id_str);
    format!("{KNOWLEDGE_PREFIX}/{type_dir}/{slug}.md")
}

fn is_orchestrator_code_path(path: &str) -> bool {
    path.starts_with(ORCHESTRATOR_PREFIX) && path.ends_with(".py")
}

fn project_dir(name: &str, project_id: ProjectId) -> String {
    let slug = slugify(name, &project_id.0.to_string());
    format!("{PROJECTS_PREFIX}/{slug}")
}

fn project_path(name: &str, project_id: ProjectId) -> String {
    format!("{}/project.json", project_dir(name, project_id))
}

/// Best-effort identifiers from a document that failed to deserialize (WI#321).
///
/// Re-parses only on the failure path, so the happy path pays nothing.
/// `id` is the record's own UUID `id`; `thread_id` is the thread a `Vec<_>`
/// batch record (steps, events) is keyed by — that is the identifier an
/// operator needs, while the element's own step/event id is not (WI#321
/// NY-21). Both contain only canonical UUIDs or the static `"invalid"` marker
/// (OF-1). They are `None` when the document is not JSON at all or the field is
/// absent; the warning still names the path.
#[derive(Default)]
struct RecordIds {
    id: Option<String>,
    thread_id: Option<String>,
}

impl RecordIds {
    /// Bounded UUID identifiers for a `warn!` field, with static `invalid` or
    /// `unknown` markers instead of malformed or unavailable stored values.
    fn describe(&self) -> String {
        match (self.id.as_deref(), self.thread_id.as_deref()) {
            (Some(id), Some(thread)) => format!("{id} (thread {thread})"),
            (Some(id), None) => id.to_owned(),
            (None, Some(thread)) => format!("thread {thread}"),
            (None, None) => "unknown".to_owned(),
        }
    }
}

fn record_id_hint(content: &str) -> RecordIds {
    let Ok(raw) = serde_json::from_str::<serde_json::Value>(content) else {
        return RecordIds::default();
    };
    let (record, batch) = match &raw {
        serde_json::Value::Array(items) => match items.first() {
            Some(first) => (first, true),
            None => return RecordIds::default(),
        },
        other => (other, false),
    };
    RecordIds {
        id: record_uuid_field(record, "id"),
        thread_id: batch
            .then(|| record_uuid_field(record, "thread_id"))
            .flatten(),
    }
}

/// Workspace path of the quarantine copy of an unparseable `mission.json`
/// (WI#576): the same bytes always map to the same path, so a record that
/// keeps failing keeps one copy.
fn unparseable_mission_copy_path(path: &str, content: &str) -> String {
    format!("backups/{path}.unparseable-{}", content_sha256(content))
}

/// SHA-256 of a stored mission document, hex-encoded (WI#1185).
fn content_sha256(content: &str) -> String {
    use sha2::{Digest, Sha256};
    hex::encode(Sha256::digest(content.as_bytes()))
}

/// File name shared by a mission record's alert and its boot tally (WI#1185).
///
/// Derived from the record's own path, so two distinct records never share an
/// alert. A record that is repaired in place keeps its path and has its alert
/// withdrawn by the recovery check; a record whose *path* changes leaves the
/// old alert behind, which an operator removes by hand.
fn mission_quarantine_stem(path: &str) -> String {
    let digest = content_sha256(path);
    let suffix: String = digest.chars().take(16).collect();
    format!("{suffix}.json")
}

/// File name of the operator alert for a quarantined mission record.
fn mission_quarantine_alert_name(path: &str) -> String {
    format!("alert-{}", mission_quarantine_stem(path))
}

/// File name of the boot tally for a quarantined mission record.
fn mission_quarantine_tally_name(path: &str) -> String {
    format!("tally-{}", mission_quarantine_stem(path))
}

/// File name of the operator retirement marker for a quarantined record.
///
/// Shares the record path's stem, so an operator derives it from the alert
/// file name (`alert-<stem>.json` → `retired-<stem>.json`) without recomputing
/// a digest. The engine reads one field out of the document and never logs its
/// contents, so nothing an operator writes there can reach a log line.
fn mission_quarantine_retirement_name(path: &str) -> String {
    format!("retired-{}", mission_quarantine_stem(path))
}

/// The escalation documents for one record path: operator alert and boot tally.
fn mission_quarantine_escalation_names(path: &str) -> [String; 2] {
    [
        mission_quarantine_alert_name(path),
        mission_quarantine_tally_name(path),
    ]
}

/// Workspace path of the operator alert for a quarantined mission record.
fn mission_quarantine_alert_path(path: &str) -> String {
    format!(
        "{MISSION_QUARANTINE_ALERT_DIR}/{}",
        mission_quarantine_alert_name(path)
    )
}

/// Workspace path of the boot tally for a quarantined mission record.
fn mission_quarantine_tally_path(path: &str) -> String {
    format!(
        "{MISSION_QUARANTINE_ALERT_DIR}/{}",
        mission_quarantine_tally_name(path)
    )
}

/// Allowlisted diagnostics for one quarantined mission record (WI#1185).
///
/// Carries only schema names, a validated identifier, a position and the
/// quarantine path — never stored content — so it is safe to hand to the
/// alert document and to `warn!` alike.
struct MissionQuarantineDiagnosis {
    mission_id: String,
    error_kind: &'static str,
    field: &'static str,
    missing_field: &'static str,
    /// Required keys missing from the JSON object, possibly including `field`.
    absent_required_fields: Vec<&'static str>,
    position: (usize, usize),
    quarantine_path: Option<String>,
}

/// How many consecutive boots the same mission bytes have been quarantined.
///
/// The tally is read back on the next boot, so it has to survive a rewrite;
/// malformed contents restart the count. A read failure leaves it untouched.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
struct MissionQuarantineTally {
    content_sha256: String,
    boots: u64,
    first_seen: String,
}

fn mission_quarantine_tally(content: &str) -> Option<MissionQuarantineTally> {
    let mut tally = serde_json::from_str::<MissionQuarantineTally>(content).ok()?;
    tally.first_seen = chrono::DateTime::parse_from_rfc3339(&tally.first_seen)
        .ok()?
        .to_rfc3339();
    Some(tally)
}

/// The mission record path an operator retirement marker retires (WI#1185).
///
/// Only `mission_path` is read: nothing else in the document is used, logged or
/// copied, so an operator may add their own decision fields freely. The value
/// must name exactly a record the boot scan reads —
/// `engine/projects/{project}/missions/{mission}/mission.json` — so a marker
/// can never suppress a quarantine for anything else. Traversal is resolved
/// first, so a marker cannot reach a document outside that layout.
fn mission_retirement_target(content: &str) -> Option<String> {
    let document: serde_json::Value = serde_json::from_str(content).ok()?;
    let normalized = crate::workspace::normalize_path(document.get("mission_path")?.as_str()?);
    let segments: Vec<&str> = normalized.split('/').collect();
    let names_a_scanned_record = segments.len() == 6
        && segments[0] == "engine"
        && segments[1] == "projects"
        && !segments[2].is_empty()
        && segments[3] == "missions"
        && !segments[4].is_empty()
        && segments[5] == "mission.json";
    names_a_scanned_record.then_some(normalized)
}

/// Operator-facing record of a quarantined mission (WI#1185).
///
/// Carries only schema names, validated identifiers, counts and positions —
/// never stored content, so it is safe to leave readable in the workspace.
/// `field`/`missing_field`/`error_kind` come from the same allowlisted
/// helpers the boot WARN uses.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
struct MissionQuarantineAlert {
    kind: String,
    mission_id: String,
    mission_path: String,
    quarantine_path: Option<String>,
    error_kind: String,
    field: String,
    missing_field: String,
    /// Missing required keys, which may overlap `field` and `missing_field`.
    /// Empty for malformed JSON, non-objects and objects with all keys present.
    absent_required_fields: Vec<String>,
    line: usize,
    column: usize,
    content_bytes: usize,
    content_sha256: String,
    boots_quarantined: u64,
    first_seen: String,
    unchanged_since_first_quarantine: bool,
}

/// Never echo an unvalidated stored identifier at `warn!` (WI#321 OF-1).
fn record_uuid_field(record: &serde_json::Value, field: &str) -> Option<String> {
    let raw = record.get(field)?;
    match raw.as_str().and_then(|id| Uuid::parse_str(id).ok()) {
        Some(id) => Some(id.to_string()),
        None => {
            debug!(field, value = ?raw, "invalid stored record identifier");
            Some("invalid".to_owned())
        }
    }
}

fn warn_workspace_listing_failure(directory: &str, error: &crate::error::WorkspaceError) {
    use crate::error::WorkspaceError;

    let error_kind = match error {
        WorkspaceError::DocumentNotFound { .. } => "document_not_found",
        WorkspaceError::SearchFailed { .. } => "search",
        WorkspaceError::InvalidPath { .. } => "invalid_path",
        WorkspaceError::NotInitialized { .. } => "not_initialized",
        WorkspaceError::IoError { .. } => "io",
        _ => "other",
    };
    warn!(
        directory = ?directory,
        error_kind = %error_kind,
        "engine boot: failed to list workspace directory; affected records will not be loaded"
    );
    debug!(
        directory = ?directory,
        "engine boot: workspace directory listing error: {error}"
    );
}

/// Static class of a JSON parse failure, safe to log at `warn!` (WI#321 NY-18).
///
/// `serde_json`'s `Display` quotes the offending *value* (`unknown variant
/// \`<value>\``, `invalid type: string "<value>"`), so echoing the error at
/// `warn!` publishes stored content — message text or tool output for thread,
/// step and event records. The category and source position locate syntax
/// failures without the value; the full error stays at `debug!`.
fn parse_error_kind(error: &serde_json::Error) -> &'static str {
    match error.classify() {
        serde_json::error::Category::Io => "io",
        serde_json::error::Category::Syntax => "syntax",
        serde_json::error::Category::Data => "data",
        serde_json::error::Category::Eof => "eof",
    }
}

const MISSION_SCHEMA_FIELDS: &[&str] = &[
    "id",
    "project_id",
    "user_id",
    "name",
    "goal",
    "status",
    "cadence",
    "current_focus",
    "approach_history",
    "thread_history",
    "pending_interrupted_threads",
    "success_criteria",
    "notify_channels",
    "max_threads_per_day",
    "threads_today",
    "threads_today_date",
    "last_trigger_payload",
    "processed_trigger_keys",
    "insight_cursor",
    "deleted_at",
    "insight_generation",
    "metadata",
    "created_at",
    "updated_at",
    "next_fire_at",
    "last_fired_at",
    "retry_policy",
    "expression",
    "timezone",
    "event_pattern",
    "source",
    "event_type",
    "path",
    "secret",
    "max_retries",
    "initial_delay_secs",
    "backoff_multiplier",
    "max_delay_secs",
];

/// Top-level `Mission` fields with no `#[serde(default)]` (WI#1185).
///
/// `mission_absent_required_fields_matches_the_schema` checks that these keys
/// suffice. The engine test `legacy_defaults_do_not_fabricate_required_mission_fields`
/// checks that each is necessary.
const MISSION_REQUIRED_FIELDS: &[&str] = &[
    "id",
    "project_id",
    "name",
    "goal",
    "status",
    "cadence",
    "created_at",
    "updated_at",
];

/// Required top-level `Mission` fields the stored document does not carry.
///
/// [`mission_parse_field`] uses the name from [`mission_missing_field`] when
/// available, then falls back to probing present values. This independent
/// presence check returns only names from the required schema, never values.
fn mission_absent_required_fields(raw: &serde_json::Value) -> Vec<&'static str> {
    let Some(stored) = raw.as_object() else {
        return Vec::new();
    };
    MISSION_REQUIRED_FIELDS
        .iter()
        .copied()
        .filter(|field| !stored.contains_key(*field))
        .collect()
}

/// An allowlisted missing-field name from a data error, safe to expose.
///
/// Unknown variants and invalid values name stored content, so they remain
/// unreported. `serde_json` appends ` at line N column M` when the input came
/// from source text (WI#930), so the name is delimited by its backticks rather
/// than by the end of the message.
fn mission_missing_field(error: &serde_json::Error) -> Option<&'static str> {
    let message = error.to_string();
    let rest = message.strip_prefix("missing field `")?;
    let field = &rest[..rest.find('`')?];
    MISSION_SCHEMA_FIELDS
        .iter()
        .copied()
        .find(|candidate| *candidate == field)
}

/// Parse a stored mission document from its source text (WI#930).
///
/// The raw value is parsed first so quarantine and identifier extraction keep
/// the document, but `from_value` has no source position: every data error it
/// reports is `line=0 column=0`. Parsing the text carries the real line and
/// column. `from_value` remains a compatibility fallback because `Value`
/// resolves duplicate JSON keys last-wins while a direct struct parse rejects
/// them; such a record loaded before this split and must keep loading.
fn parse_mission_document(
    content: &str,
    raw: &serde_json::Value,
) -> Result<Mission, serde_json::Error> {
    serde_json::from_str::<Mission>(content)
        .or_else(|error| serde_json::from_value::<Mission>(raw.clone()).map_err(|_| error))
}

/// The top-level mission field the stored document gets wrong (WI#930).
///
/// serde names a field only for `missing field`/`unknown field`/`duplicate
/// field`; `unknown variant` and type errors name the offending *value*
/// instead, which must not reach `warn!` (WI#321 NY-18). Re-inject one stored
/// field at a time into a known-good baseline and deserialize: the first
/// substitution that fails alone is the offender. Every returned name comes
/// from the schema, never from the document, so it is safe to log.
fn mission_parse_field(raw: &serde_json::Value, error: &serde_json::Error) -> Option<&'static str> {
    if let Some(field) = mission_missing_field(error) {
        return Some(field);
    }
    let stored = raw.as_object()?;
    let baseline = serde_json::to_value(Mission::new(
        ProjectId::new(),
        "baseline",
        "baseline",
        "baseline",
        MissionCadence::Manual,
    ))
    .ok()?;
    let baseline = baseline.as_object()?;
    for (field, placeholder) in baseline {
        let Some(stored_value) = stored.get(field) else {
            continue;
        };
        if stored_value == placeholder {
            continue;
        }
        let mut probe = baseline.clone();
        probe.insert(field.clone(), stored_value.clone());
        if serde_json::from_value::<Mission>(serde_json::Value::Object(probe)).is_err() {
            return MISSION_SCHEMA_FIELDS
                .iter()
                .copied()
                .find(|known| *known == field.as_str());
        }
    }
    None
}

/// The user's `"default"` projects in canonical order: oldest first, ties
/// broken by id.
fn sorted_default_projects<'a>(projects: &[&'a Project]) -> Vec<&'a Project> {
    let mut defaults: Vec<&Project> = projects
        .iter()
        .copied()
        .filter(|project| project.name == "default")
        .collect();
    defaults.sort_by_key(|project| (project.created_at, project.id.0));
    defaults
}

/// Pick a user's canonical `"default"` project out of one listing.
///
/// WI#321: two unlocked check-then-create windows can leave more than one
/// `"default"` project for the same user, and a map-backed listing makes
/// "first" arbitrary — so a conversation could land in a different project on
/// each call and its missions look like they vanished. Always return the
/// oldest (ties broken by id) so repeated resolutions agree.
///
/// Deliberately silent: this runs on every message and on each mission
/// listing, so warning here would repeat once per message for an affected
/// user (WI#321 NY-19). Boot-time `warn_duplicate_default_projects` is the
/// one place that reports duplicates.
pub(crate) fn canonical_default_project<'a>(projects: &[&'a Project]) -> Option<&'a Project> {
    sorted_default_projects(projects).first().copied()
}

fn thread_path(thread_id: ThreadId) -> String {
    format!("{THREADS_PREFIX}/{}.json", thread_id.0)
}

/// Whether `save_thread` may replace a record owned by `existing_owner` with
/// one owned by `incoming_owner`.
///
/// Only a *distinct real user* is a collision. Two rewrites are legitimate:
/// pre-multi-tenancy data still carrying the serde default owner (the
/// `migrate_legacy_user_ids` boot pass stamps the real owner onto it), and
/// shared-owner records, which are global by construction.
fn thread_owners_compatible(existing_owner: &str, incoming_owner: &str) -> bool {
    existing_owner == incoming_owner
        || existing_owner == LEGACY_THREAD_OWNER
        || lunarwing_engine::types::is_shared_owner(existing_owner)
}

fn conversation_path(conversation_id: ConversationId) -> String {
    format!("{CONVERSATIONS_PREFIX}/{}.json", conversation_id.0)
}

fn step_path(thread_id: ThreadId) -> String {
    format!("{STEPS_PREFIX}/{}.json", thread_id.0)
}

fn event_path(thread_id: ThreadId) -> String {
    format!("{EVENTS_PREFIX}/{}.json", thread_id.0)
}

fn lease_path(lease_id: LeaseId) -> String {
    format!("{LEASES_PREFIX}/{}.json", lease_id.0)
}

fn mission_dir(project_slug: &str, name: &str, mission_id: MissionId) -> String {
    let slug = slugify(name, &mission_id.0.to_string());
    format!("{PROJECTS_PREFIX}/{project_slug}/missions/{slug}")
}

fn mission_path(project_slug: &str, name: &str, mission_id: MissionId) -> String {
    format!(
        "{}/mission.json",
        mission_dir(project_slug, name, mission_id)
    )
}

// ── Slugify ─────────────────────────────────────────────────

/// Create a human-readable filename slug from a title with a short ID suffix.
///
/// `"Validate tool names before first call"` + `"65c9f5cd-..."` →
/// `"validate-tool-names-before-first-call--65c9f5cd"`
fn slugify(title: &str, id: &str) -> String {
    let slug: String = title
        .to_lowercase()
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' {
                c
            } else {
                '-'
            }
        })
        .collect();

    // Collapse runs of dashes and trim
    let mut collapsed = String::with_capacity(slug.len());
    let mut prev_dash = false;
    for c in slug.chars() {
        if c == '-' {
            if !prev_dash && !collapsed.is_empty() {
                collapsed.push('-');
            }
            prev_dash = true;
        } else {
            collapsed.push(c);
            prev_dash = false;
        }
    }
    let collapsed = collapsed.trim_end_matches('-');

    // Truncate slug to 60 chars, append 8-char ID suffix
    let max_slug = 60;
    let truncated = if collapsed.len() > max_slug {
        // Don't cut in the middle of a word — find last dash before limit
        match collapsed[..max_slug].rfind('-') {
            Some(pos) if pos > 20 => &collapsed[..pos],
            _ => &collapsed[..max_slug],
        }
    } else {
        collapsed
    };

    let short_id = if id.len() >= 8 { &id[..8] } else { id };
    format!("{truncated}--{short_id}")
}

// ── Frontmatter serialization ───────────────────────────────

/// Serialize a MemoryDoc as YAML frontmatter + markdown content.
fn serialize_knowledge_doc(doc: &MemoryDoc) -> String {
    let mut frontmatter = String::from("---\n");
    frontmatter.push_str(&format!("id: \"{}\"\n", doc.id.0));
    frontmatter.push_str(&format!("doc_type: \"{:?}\"\n", doc.doc_type));
    frontmatter.push_str(&format!("title: \"{}\"\n", doc.title.replace('"', "\\\"")));
    // Ownership must round-trip. Goal #30 tracker item (c): without these,
    // every reload rehydrated docs as user "legacy" under the nil project,
    // so `list_shared_memory_docs` never found the fix pattern database and
    // `ensure_self_improvement_mission` re-seeded it under a fresh DocId —
    // each re-seed writing a new {slug}--{id8}.md duplicate.
    frontmatter.push_str(&format!(
        "owner: \"{}\"\n",
        doc.user_id.replace('"', "\\\"")
    ));
    frontmatter.push_str(&format!("project: \"{}\"\n", doc.project_id.0));
    if !doc.tags.is_empty() {
        frontmatter.push_str(&format!(
            "tags: [{}]\n",
            doc.tags
                .iter()
                .map(|t| format!("\"{t}\""))
                .collect::<Vec<_>>()
                .join(", ")
        ));
    }
    if let Some(ref tid) = doc.source_thread_id {
        frontmatter.push_str(&format!("source_thread: \"{}\"\n", tid.0));
    }
    frontmatter.push_str(&format!("created: \"{}\"\n", doc.created_at.to_rfc3339()));
    frontmatter.push_str(&format!("updated: \"{}\"\n", doc.updated_at.to_rfc3339()));
    if doc.metadata != serde_json::json!({})
        && let Ok(meta_str) = serde_json::to_string(&doc.metadata)
    {
        frontmatter.push_str(&format!("metadata: {meta_str}\n"));
    }
    if let Some(record) = &doc.insight {
        // Host-minted evidence record. Round-trips as JSON so recalled docs
        // keep their explicit/inferred classification and source citations.
        let record = serde_json::json!({
            "version": record.version,
            "kind": record.kind,
            "sources": record.sources,
            "generated_by": record.generated_by.0,
            "runs": record.runs.iter().map(|id| id.0).collect::<Vec<_>>(),
        });
        if let Ok(record_str) = serde_json::to_string(&record) {
            frontmatter.push_str(&format!("insight: {record_str}\n"));
        }
    }
    frontmatter.push_str("---\n\n");
    frontmatter.push_str(&doc.content);
    frontmatter
}

#[cfg(test)]
pub(super) fn reload_knowledge_doc(doc: &MemoryDoc) -> MemoryDoc {
    deserialize_knowledge_doc(&serialize_knowledge_doc(doc)).expect("reload knowledge document")
}

/// Whether a doc carries the pre-ownership-persistence identity rehydrated
/// from files written before `owner`/`project` frontmatter existed.
///
/// Such docs reload as user `legacy` under the nil project, invisible to
/// `list_shared_memory_docs` — they must not anchor consolidation decisions.
fn is_legacy_doc_identity(doc: &MemoryDoc) -> bool {
    doc.user_id == "legacy" && doc.project_id == ProjectId(Uuid::nil())
}

/// Whether a doc is a fix-pattern database candidate for consolidation.
///
/// Title alone is too loose (MR !885 review): a user-authored note that
/// happens to be named `fix_pattern_database` must not be absorbed into the
/// shared database and have its file deleted. The engine seeds the doc as
/// `DocType::Note`, tagged [`FIX_PATTERN_TAG`], owned by `__shared__` — so a
/// candidate must carry the tag, or title + shared/legacy ownership.
fn is_fix_pattern_doc(doc: &MemoryDoc) -> bool {
    if doc.title != FIX_PATTERN_TITLE {
        return false;
    }
    doc.tags.iter().any(|tag| tag == FIX_PATTERN_TAG)
        || doc.owner_id().is_shared()
        || is_legacy_doc_identity(doc)
}

/// Deserialize a frontmatter+markdown string back to a MemoryDoc.
fn deserialize_knowledge_doc(content: &str) -> Option<MemoryDoc> {
    let content = content.trim_start();
    if !content.starts_with("---") {
        return None;
    }

    // Find closing ---
    // All slice points are at ASCII boundaries (---, \n) so UTF-8 safe.
    let after_first = content.get(3..)?;
    let nl_pos = after_first.find('\n')?;
    let after_first_line = after_first.get(nl_pos + 1..)?;
    let yaml_end = after_first_line.find("\n---")?;
    let yaml_str = after_first_line.get(..yaml_end)?;
    let body_start = yaml_end + 4; // skip \n---
    let body = after_first_line.get(body_start..)?.trim_start_matches('\n');

    // Parse YAML frontmatter
    let yaml: serde_json::Value = serde_norway::from_str(yaml_str).ok()?;

    let id_str = yaml.get("id")?.as_str()?;
    let id = uuid::Uuid::parse_str(id_str).ok()?;
    let title = yaml.get("title")?.as_str()?.to_string();

    // Ownership round-trips when present. Docs written before this field
    // existed keep the legacy defaults ("legacy" user, nil project) — the
    // same values they were previously rehydrated with unconditionally.
    let user_id = yaml
        .get("owner")
        .and_then(|v| v.as_str())
        .unwrap_or("legacy")
        .to_string();
    let project_id = yaml
        .get("project")
        .and_then(|v| v.as_str())
        .and_then(|s| uuid::Uuid::parse_str(s).ok())
        .map(ProjectId)
        .unwrap_or(ProjectId(uuid::Uuid::nil()));

    let doc_type_str = yaml
        .get("doc_type")
        .and_then(|v| v.as_str())
        .unwrap_or("Note");
    let doc_type = match doc_type_str {
        "Summary" => DocType::Summary,
        "Lesson" => DocType::Lesson,
        "Issue" => DocType::Issue,
        "Spec" => DocType::Spec,
        "Skill" => DocType::Skill,
        "Plan" => DocType::Plan,
        _ => DocType::Note,
    };

    let tags: Vec<String> = yaml
        .get("tags")
        .and_then(|v| v.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|v| v.as_str().map(String::from))
                .collect()
        })
        .unwrap_or_default();

    let source_thread_id = yaml
        .get("source_thread")
        .and_then(|v| v.as_str())
        .and_then(|s| uuid::Uuid::parse_str(s).ok())
        .map(ThreadId);

    let created_at = yaml
        .get("created")
        .and_then(|v| v.as_str())
        .and_then(|s| chrono::DateTime::parse_from_rfc3339(s).ok())
        .map(|dt| dt.with_timezone(&chrono::Utc))
        .unwrap_or_else(chrono::Utc::now);

    let updated_at = yaml
        .get("updated")
        .and_then(|v| v.as_str())
        .and_then(|s| chrono::DateTime::parse_from_rfc3339(s).ok())
        .map(|dt| dt.with_timezone(&chrono::Utc))
        .unwrap_or_else(chrono::Utc::now);

    let metadata = yaml
        .get("metadata")
        .cloned()
        .unwrap_or(serde_json::json!({}));

    // project_id is not in frontmatter on legacy docs — nil UUID is only a
    // fallback for files written before the field was persisted.
    Some(MemoryDoc {
        id: DocId(id),
        project_id,
        user_id,
        doc_type,
        title,
        content: body.to_string(),
        source_thread_id,
        tags,
        metadata,
        insight: yaml
            .get("insight")
            .cloned()
            .map(serde_json::from_value)
            .and_then(Result::ok),
        created_at,
        updated_at,
    })
}

// ── Thread archival ─────────────────────────────────────────

/// Compact summary of a completed thread for archival.
#[derive(serde::Serialize, serde::Deserialize)]
struct ThreadArchiveSummary {
    thread_id: String,
    goal: String,
    state: String,
    created_at: String,
    completed_at: Option<String>,
    step_count: usize,
    total_tokens: u64,
    #[serde(default)]
    outcome_preview: String,
}

fn compact_thread_summary(thread: &Thread) -> ThreadArchiveSummary {
    // Extract last assistant message as outcome preview
    let outcome = thread
        .messages
        .iter()
        .rev()
        .find(|m| matches!(m.role, lunarwing_engine::MessageRole::Assistant))
        .map(|m| truncate_for_readme(&m.content, 200))
        .unwrap_or_default();

    ThreadArchiveSummary {
        thread_id: thread.id.0.to_string(),
        goal: truncate_for_readme(&thread.goal, 200),
        state: format!("{:?}", thread.state),
        created_at: thread.created_at.to_rfc3339(),
        completed_at: thread.completed_at.map(|dt| dt.to_rfc3339()),
        step_count: thread.step_count,
        total_tokens: thread.total_tokens_used,
        outcome_preview: outcome,
    }
}

/// Reconstruct a minimal Thread from an archive summary (for mission detail pages).
fn thread_from_archive(summary: &ThreadArchiveSummary) -> Option<Thread> {
    let id = uuid::Uuid::parse_str(&summary.thread_id).ok()?;
    let created_at = chrono::DateTime::parse_from_rfc3339(&summary.created_at)
        .ok()?
        .with_timezone(&chrono::Utc);
    let completed_at = summary
        .completed_at
        .as_deref()
        .and_then(|s| chrono::DateTime::parse_from_rfc3339(s).ok())
        .map(|dt| dt.with_timezone(&chrono::Utc));
    let state = match summary.state.as_str() {
        "Done" => ThreadState::Done,
        "Failed" => ThreadState::Failed,
        "Completed" => ThreadState::Completed,
        _ => ThreadState::Done,
    };
    Some(Thread {
        id: ThreadId(id),
        goal: summary.goal.clone(),
        thread_type: lunarwing_engine::ThreadType::Mission,
        state,
        project_id: lunarwing_engine::ProjectId(uuid::Uuid::nil()),
        user_id: "default".to_string(),
        parent_id: None,
        config: lunarwing_engine::ThreadConfig::default(),
        messages: Vec::new(),
        insight_inputs: Vec::new(),
        internal_messages: Vec::new(),
        events: Vec::new(),
        capability_leases: Vec::new(),
        metadata: serde_json::Value::Object(serde_json::Map::new()),
        created_at,
        updated_at: completed_at.unwrap_or(created_at),
        completed_at,
        step_count: summary.step_count,
        total_tokens_used: summary.total_tokens,
        total_cost_usd: 0.0,
    })
}

fn truncate_for_readme(s: &str, max: usize) -> String {
    let trimmed = s.trim().replace('\n', " ");
    if trimmed.chars().count() <= max {
        trimmed
    } else {
        let truncated: String = trimmed.chars().take(max).collect();
        format!("{truncated}...")
    }
}

// ── Store trait implementation ───────────────────────────────

#[async_trait::async_trait]
impl Store for HybridStore {
    async fn save_thread(&self, thread: &Thread) -> Result<(), EngineError> {
        // WI#502: `save_thread` is a keyed write — it replaces whatever record
        // occupies `thread_path(thread.id)`. Refuse to overwrite a thread that
        // belongs to a different owner, so a forged/colliding ThreadId can never
        // replace another user's persisted record (the engine-trait contract
        // gap; every `Store` impl keyed by ThreadId has the same shape).
        if let Some(existing) = self.load_thread(thread.id).await?
            && !thread_owners_compatible(&existing.user_id, &thread.user_id)
        {
            warn!(
                thread_id = %thread.id,
                existing_owner = %existing.user_id,
                incoming_owner = %thread.user_id,
                "refusing to overwrite a thread owned by another user"
            );
            return Err(EngineError::AccessDenied {
                user_id: thread.user_id.clone(),
                entity: format!("thread {}", thread.id),
            });
        }
        self.persist_json_result(&thread_path(thread.id), thread)
            .await?;
        self.threads.write().await.insert(thread.id, thread.clone());
        Ok(())
    }

    async fn load_thread(&self, id: ThreadId) -> Result<Option<Thread>, EngineError> {
        // Fast path: check in-memory cache
        if let Some(thread) = self.threads.read().await.get(&id).cloned() {
            return Ok(Some(thread));
        }
        // Slow path: reload from database (thread may have been evicted from memory)
        if let Some(ws) = self.workspace.as_ref()
            && let Ok(doc) = ws.read(&thread_path(id)).await
            && let Ok(thread) = serde_json::from_str::<Thread>(&doc.content)
        {
            self.threads.write().await.insert(thread.id, thread.clone());
            return Ok(Some(thread));
        }
        Ok(None)
    }

    async fn list_threads(
        &self,
        project_id: ProjectId,
        user_id: &str,
    ) -> Result<Vec<Thread>, EngineError> {
        Ok(self
            .threads
            .read()
            .await
            .values()
            .filter(|thread| thread.project_id == project_id && thread.user_id == user_id)
            .cloned()
            .collect())
    }

    async fn update_thread_state(
        &self,
        id: ThreadId,
        state: ThreadState,
    ) -> Result<(), EngineError> {
        let updated = {
            let mut threads = self.threads.write().await;
            if let Some(thread) = threads.get_mut(&id) {
                thread.state = state;
                Some(thread.clone())
            } else {
                None
            }
        };
        if let Some(thread) = updated.as_ref() {
            self.persist_json(thread_path(id), thread).await;
        }
        Ok(())
    }

    async fn save_step(&self, step: &Step) -> Result<(), EngineError> {
        let snapshot = {
            let mut steps = self.steps.write().await;
            let thread_steps = steps.entry(step.thread_id).or_default();
            if let Some(existing) = thread_steps
                .iter_mut()
                .find(|existing| existing.id == step.id)
            {
                *existing = step.clone();
            } else {
                thread_steps.push(step.clone());
                thread_steps.sort_by_key(|saved| saved.sequence);
            }
            thread_steps.clone()
        };
        self.persist_json(step_path(step.thread_id), &snapshot)
            .await;
        Ok(())
    }

    async fn load_steps(&self, thread_id: ThreadId) -> Result<Vec<Step>, EngineError> {
        if let Some(steps) = self.steps.read().await.get(&thread_id).cloned() {
            return Ok(steps);
        }
        // Reload from database (may have been evicted from memory)
        if let Some(ws) = self.workspace.as_ref()
            && let Ok(doc) = ws.read(&step_path(thread_id)).await
            && let Ok(steps) = serde_json::from_str::<Vec<Step>>(&doc.content)
        {
            self.steps.write().await.insert(thread_id, steps.clone());
            return Ok(steps);
        }
        Ok(Vec::new())
    }

    async fn append_events(&self, events: &[ThreadEvent]) -> Result<(), EngineError> {
        let mut grouped: HashMap<ThreadId, Vec<ThreadEvent>> = HashMap::new();
        for event in events {
            grouped
                .entry(event.thread_id)
                .or_default()
                .push(event.clone());
        }

        for (thread_id, new_events) in grouped {
            let snapshot = {
                let mut stored = self.events.write().await;
                let thread_events = stored.entry(thread_id).or_default();
                for event in new_events {
                    if !thread_events.iter().any(|existing| existing.id == event.id) {
                        thread_events.push(event);
                    }
                }
                thread_events.sort_by_key(|event| event.timestamp);
                thread_events.clone()
            };
            self.persist_json(event_path(thread_id), &snapshot).await;
        }
        Ok(())
    }

    async fn load_events(&self, thread_id: ThreadId) -> Result<Vec<ThreadEvent>, EngineError> {
        if let Some(events) = self.events.read().await.get(&thread_id).cloned() {
            return Ok(events);
        }
        // Reload from database (may have been evicted from memory)
        if let Some(ws) = self.workspace.as_ref()
            && let Ok(doc) = ws.read(&event_path(thread_id)).await
            && let Ok(events) = serde_json::from_str::<Vec<ThreadEvent>>(&doc.content)
        {
            self.events.write().await.insert(thread_id, events.clone());
            return Ok(events);
        }
        Ok(Vec::new())
    }

    async fn save_project(&self, project: &Project) -> Result<(), EngineError> {
        let _guard = self.project_write_lock.lock().await;
        let path = project_path(&project.name, project.id);
        let backup_path = if project.name == "default" {
            self.preserve_unloadable_default_project(&path, project.id)
                .await
                .inspect_err(|error| {
                    warn!(path = ?path, project_id = %project.id, %error,
                        "refusing default project replacement: preservation failed");
                })?
        } else {
            None
        };
        self.persist_json_result(&path, project)
            .await
            .inspect_err(|_| {
                warn!(path = ?path, project_id = %project.id, backup_path = ?backup_path,
                    "failed to persist project; cached project unchanged");
            })?;
        self.projects
            .write()
            .await
            .insert(project.id, project.clone());
        if let Some(backup_path) = backup_path {
            warn!(path = ?path, project_id = %project.id, backup_path = ?backup_path,
                "re-created default project; unloadable record preserved");
        }
        Ok(())
    }

    async fn load_project(&self, id: ProjectId) -> Result<Option<Project>, EngineError> {
        Ok(self.projects.read().await.get(&id).cloned())
    }

    async fn list_projects(&self, user_id: &str) -> Result<Vec<Project>, EngineError> {
        Ok(self
            .projects
            .read()
            .await
            .values()
            .filter(|p| p.user_id == user_id)
            .cloned()
            .collect())
    }

    async fn list_all_projects(&self) -> Result<Vec<Project>, EngineError> {
        Ok(self.projects.read().await.values().cloned().collect())
    }

    async fn save_conversation(
        &self,
        conversation: &ConversationSurface,
    ) -> Result<(), EngineError> {
        self.conversations
            .write()
            .await
            .insert(conversation.id, conversation.clone());
        self.persist_json(conversation_path(conversation.id), conversation)
            .await;
        Ok(())
    }

    async fn load_conversation(
        &self,
        id: ConversationId,
    ) -> Result<Option<ConversationSurface>, EngineError> {
        Ok(self.conversations.read().await.get(&id).cloned())
    }

    async fn list_conversations(
        &self,
        user_id: &str,
    ) -> Result<Vec<ConversationSurface>, EngineError> {
        Ok(self
            .conversations
            .read()
            .await
            .values()
            .filter(|conversation| conversation.user_id == user_id)
            .cloned()
            .collect())
    }

    async fn save_memory_doc(&self, doc: &MemoryDoc) -> Result<(), EngineError> {
        self.save_model_memory_doc(
            doc,
            lunarwing_engine::executor::orchestrator::self_modification_enabled(),
        )
        .await
    }

    async fn save_internal_memory_doc(&self, doc: &MemoryDoc) -> Result<(), EngineError> {
        // Only compiled host callers use this entry point. No metadata field,
        // special title, or model-facing argument can select it.
        self.save_doc(doc).await
    }

    async fn load_memory_doc(&self, id: DocId) -> Result<Option<MemoryDoc>, EngineError> {
        Ok(self.docs.read().await.get(&id).cloned())
    }

    async fn save_conversation_insight(
        &self,
        thread: &Thread,
        requested: &MemoryDoc,
    ) -> Result<DocId, EngineError> {
        let _guard = self.doc_write_lock.lock().await;
        let doc =
            lunarwing_engine::memory::insights::prepare_upsert(self, thread, requested).await?;
        self.save_doc_locked(&doc).await?;
        Ok(doc.id)
    }

    async fn purge_conversation_insights(
        &self,
        project_id: ProjectId,
        user_id: &str,
    ) -> Result<usize, EngineError> {
        let _guard = self.doc_write_lock.lock().await;
        let docs = self.list_memory_docs(project_id, user_id).await?;
        let mut deleted = 0;
        // Only host-minted records are purged. The broad title/tag predicate
        // is deliberately not used here: `purge_insights` is model-invocable,
        // and a user-authored doc titled `insight:` or tagged `insight` must
        // not be destroyed by it (MR !1043 finding 1).
        for doc in docs.into_iter().filter(|doc| doc.insight.is_some()) {
            let path = self
                .doc_paths
                .read()
                .await
                .get(&doc.id)
                .cloned()
                .unwrap_or_else(|| doc_workspace_path(&doc));
            if let Some(ws) = &self.workspace {
                ws.delete(&path).await.map_err(|error| EngineError::Store {
                    reason: format!("failed to purge insight {}: {error}", doc.id.0),
                })?;
            }
            self.docs.write().await.remove(&doc.id);
            self.doc_paths.write().await.remove(&doc.id);
            deleted += 1;
        }
        Ok(deleted)
    }

    async fn list_memory_docs(
        &self,
        project_id: ProjectId,
        user_id: &str,
    ) -> Result<Vec<MemoryDoc>, EngineError> {
        Ok(self
            .docs
            .read()
            .await
            .values()
            .filter(|doc| doc.project_id == project_id && doc.user_id == user_id)
            .cloned()
            .collect())
    }

    async fn save_lease(&self, lease: &CapabilityLease) -> Result<(), EngineError> {
        self.persist_json_result(&lease_path(lease.id), lease)
            .await?;
        self.leases.write().await.insert(lease.id, lease.clone());
        Ok(())
    }

    async fn load_active_leases(
        &self,
        thread_id: ThreadId,
    ) -> Result<Vec<CapabilityLease>, EngineError> {
        Ok(self
            .leases
            .read()
            .await
            .values()
            .filter(|lease| lease.thread_id == thread_id && lease.is_valid())
            .cloned()
            .collect())
    }

    async fn revoke_lease(&self, lease_id: LeaseId, reason: &str) -> Result<(), EngineError> {
        let Some(mut lease) = self.leases.read().await.get(&lease_id).cloned() else {
            return Ok(());
        };
        lease.revoked = true;
        lease.revoked_reason = Some(reason.to_string());
        self.persist_json_result(&lease_path(lease_id), &lease)
            .await?;
        self.leases.write().await.insert(lease_id, lease);
        Ok(())
    }

    async fn save_mission(&self, mission: &Mission) -> Result<(), EngineError> {
        // Serialize lifecycle revocation with insight validation/publication.
        let _guard = self.doc_write_lock.lock().await;
        let proj_slug = self.project_slug(mission.project_id).await;
        let new_path = mission_path(&proj_slug, &mission.name, mission.id);
        let previous_secret_ref = self
            .mission_secret_refs
            .read()
            .await
            .get(&mission.id)
            .cloned();
        let (next_secret_ref, created_secret_ref) = self
            .prepare_mission_secret(mission, previous_secret_ref.as_ref())
            .await?;
        if let Err(error) = self
            .persist_mission_json(&new_path, mission, next_secret_ref.as_ref())
            .await
        {
            if let Some(created_secret_ref) = created_secret_ref.as_ref() {
                self.remove_mission_secret(mission.id, created_secret_ref)
                    .await;
            }
            return Err(error);
        }

        let stale_paths = {
            let mut paths = self.mission_paths.write().await;
            let tracked = paths.entry(mission.id).or_default();
            tracked.insert(new_path.clone());
            tracked
                .iter()
                .filter(|path| path.as_str() != new_path)
                .cloned()
                .collect::<Vec<_>>()
        };
        self.missions
            .write()
            .await
            .insert(mission.id, mission.clone());
        {
            let mut secret_refs = self.mission_secret_refs.write().await;
            if let Some(secret_ref) = next_secret_ref.as_ref() {
                secret_refs.insert(mission.id, secret_ref.clone());
            } else {
                secret_refs.remove(&mission.id);
            }
        }

        let mut stale_cleanup_failed = false;
        if let Some(ws) = self.workspace.as_ref() {
            for stale_path in stale_paths {
                let result = match ws.exists(&stale_path).await {
                    Ok(true) => ws.delete(&stale_path).await,
                    Ok(false) => Ok(()),
                    Err(error) => Err(error),
                };
                match result {
                    Ok(()) => {
                        if let Some(paths) = self.mission_paths.write().await.get_mut(&mission.id) {
                            paths.remove(&stale_path);
                        }
                    }
                    Err(error) => {
                        stale_cleanup_failed = true;
                        warn!(
                            mission_id = %mission.id,
                            path = %stale_path,
                            %error,
                            "failed to remove stale mission path; retaining it for retry"
                        );
                    }
                }
            }
        }
        if let Some(previous_secret_ref) = previous_secret_ref.as_ref()
            && Some(previous_secret_ref) != next_secret_ref.as_ref()
            && !stale_cleanup_failed
        {
            self.remove_mission_secret(mission.id, previous_secret_ref)
                .await;
        }
        Ok(())
    }

    async fn load_mission(&self, id: MissionId) -> Result<Option<Mission>, EngineError> {
        Ok(self.missions.read().await.get(&id).cloned())
    }

    async fn list_missions(
        &self,
        project_id: ProjectId,
        user_id: &str,
    ) -> Result<Vec<Mission>, EngineError> {
        Ok(self
            .missions
            .read()
            .await
            .values()
            .filter(|mission| mission.project_id == project_id && mission.user_id == user_id)
            .cloned()
            .collect())
    }

    async fn list_all_threads(&self, project_id: ProjectId) -> Result<Vec<Thread>, EngineError> {
        Ok(self
            .threads
            .read()
            .await
            .values()
            .filter(|thread| thread.project_id == project_id)
            .cloned()
            .collect())
    }

    async fn list_all_missions(&self, project_id: ProjectId) -> Result<Vec<Mission>, EngineError> {
        Ok(self
            .missions
            .read()
            .await
            .values()
            .filter(|mission| mission.project_id == project_id)
            .cloned()
            .collect())
    }

    /// Global thread listings must enumerate the threads map directly.
    ///
    /// The trait default derives the global listing from
    /// `list_all_projects()`, but threads are discovered by directory scan
    /// and a thread whose `project.json` is missing or unparseable still
    /// loads into the map — its project does not. Such a thread must stay
    /// visible to the boot-time recovery sweep (WI#301): a per-project
    /// sweep leaves every non-owner project's in-flight threads as
    /// permanent `Running` zombies.
    async fn list_all_threads_global(&self) -> Result<Vec<Thread>, EngineError> {
        Ok(self.threads.read().await.values().cloned().collect())
    }

    /// Global mission listings must enumerate the missions map directly.
    ///
    /// The trait default derives both globals from `list_all_projects()`, but
    /// missions are discovered by directory scan (`engine/projects/*/missions/
    /// */mission.json`) and a mission whose `project.json` is missing or
    /// unparseable still loads into the map — its project does not. Such a
    /// mission was invisible to every global listing, so it never entered the
    /// active index: no startup/tick daily-budget rollover, no event or webhook
    /// dispatch, and `threads_today_date` pinned at its creation date forever
    /// (WI#243 recurrence after the goal-54 rollover fix).
    async fn list_all_missions_global(&self) -> Result<Vec<Mission>, EngineError> {
        Ok(self.missions.read().await.values().cloned().collect())
    }

    async fn list_all_active_missions_global(&self) -> Result<Vec<Mission>, EngineError> {
        Ok(self
            .missions
            .read()
            .await
            .values()
            .filter(|mission| mission.status == MissionStatus::Active)
            .cloned()
            .collect())
    }

    async fn update_mission_status(
        &self,
        id: MissionId,
        status: MissionStatus,
    ) -> Result<(), EngineError> {
        let updated = self.missions.read().await.get(&id).cloned();
        if let Some(mut mission) = updated {
            mission.status = status;
            mission.updated_at = chrono::Utc::now();
            self.save_mission(&mission).await?;
        }
        Ok(())
    }

    async fn delete_mission(&self, id: MissionId) -> Result<(), EngineError> {
        let Some(mission) = self.missions.read().await.get(&id).cloned() else {
            return Ok(());
        };
        let proj_slug = self.project_slug(mission.project_id).await;
        let current_path = mission_path(&proj_slug, &mission.name, id);
        let mut paths = self
            .mission_paths
            .read()
            .await
            .get(&id)
            .cloned()
            .unwrap_or_default();
        paths.remove(&current_path);
        let mut first_error = None;
        if let Some(ws) = self.workspace.as_ref() {
            for path in paths {
                let result = match ws.exists(&path).await {
                    Ok(true) => ws.delete(&path).await,
                    Ok(false) => Ok(()),
                    Err(error) => Err(error),
                };
                match result {
                    Ok(()) => {
                        if let Some(paths) = self.mission_paths.write().await.get_mut(&id) {
                            paths.remove(&path);
                        }
                    }
                    Err(error) if first_error.is_none() => first_error = Some(error),
                    Err(_) => {}
                }
            }
            if let Some(error) = first_error {
                return Err(EngineError::Store {
                    reason: format!("failed to delete stale persisted mission {id}: {error}"),
                });
            }

            let current_result = match ws.exists(&current_path).await {
                Ok(true) => ws.delete(&current_path).await,
                Ok(false) => Ok(()),
                Err(error) => Err(error),
            };
            if let Err(error) = current_result {
                return Err(EngineError::Store {
                    reason: format!("failed to delete persisted mission {id}: {error}"),
                });
            }
        }
        let secret_ref = self.mission_secret_refs.write().await.remove(&id);
        self.missions.write().await.remove(&id);
        self.mission_paths.write().await.remove(&id);
        if let Some(secret_ref) = secret_ref.as_ref() {
            self.remove_mission_secret(id, secret_ref).await;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tracing_test::traced_test;

    #[test]
    fn mission_delete_path_targets_persisted_document() {
        let id = MissionId::new();
        let path = mission_path("default--project", "Daily report", id);
        assert!(path.ends_with("/mission.json"));
        assert_eq!(
            path,
            format!(
                "{}/mission.json",
                mission_dir("default--project", "Daily report", id)
            )
        );
    }

    /// True when a captured line was emitted at `level`.
    ///
    /// `tracing-subscriber`'s full formatter right-aligns levels to five
    /// columns (`" WARN "`, `" INFO "`) but not `"DEBUG "`/`"TRACE "`, so both
    /// the padded and unpadded shapes are accepted.
    fn line_has_level(line: &str, level: &str) -> bool {
        line.starts_with(&format!("{level} ")) || line.contains(&format!(" {level} "))
    }

    /// Assert exactly one log line at `level` carries every `fragments`.
    ///
    /// Returns `Err` rather than panicking: `tracing-test` holds its
    /// process-global buffer lock while the `logs_assert` closure runs, so a
    /// panic would poison the buffer and fail every other test in the binary.
    fn assert_logged_at(lines: &[&str], level: &str, fragments: &[&str]) -> Result<(), String> {
        let matches: Vec<&&str> = lines
            .iter()
            .filter(|line| {
                line_has_level(line, level) && fragments.iter().all(|needle| line.contains(needle))
            })
            .collect();
        if matches.len() == 1 {
            return Ok(());
        }
        Err(format!(
            "expected exactly one {level} line carrying {fragments:?}, got {} ({matches:?}); lines: {lines:?}",
            matches.len()
        ))
    }

    /// Assert exactly `expected` captured lines at `level` carry `needle`.
    fn assert_logged_count(
        lines: &[&str],
        level: &str,
        needle: &str,
        expected: usize,
    ) -> Result<(), String> {
        let matches: Vec<&&str> = lines
            .iter()
            .filter(|line| line_has_level(line, level) && line.contains(needle))
            .collect();
        if matches.len() == expected {
            return Ok(());
        }
        Err(format!(
            "expected {expected} {level} line(s) carrying {needle:?}, got {} ({matches:?})",
            matches.len()
        ))
    }

    /// Assert no captured line at `level` or above carries `needle`.
    ///
    /// Debug lines may legitimately echo the full error text; the content that
    /// must stay clean is what the default filter shows (WI#321 NY-18).
    fn assert_no_log_carries_at_or_above(
        lines: &[&str],
        needle: &str,
        level: &str,
    ) -> Result<(), String> {
        const LEVELS: [&str; 5] = ["ERROR", "WARN", "INFO", "DEBUG", "TRACE"];
        let threshold = LEVELS
            .iter()
            .position(|candidate| *candidate == level)
            .unwrap_or(0);
        let offending = lines
            .iter()
            .filter(|line| {
                if !line.contains(needle) {
                    return false;
                }
                LEVELS
                    .iter()
                    .position(|candidate| line_has_level(line, candidate))
                    .map(|position| position <= threshold)
                    .unwrap_or(false)
            })
            .collect::<Vec<_>>();
        if offending.is_empty() {
            return Ok(());
        }
        Err(format!(
            "{needle:?} reached the log at {level} or above: {offending:?}"
        ))
    }

    #[test]
    fn record_id_hint_reads_object_and_batch_ids() {
        // The dropped-record warning names the id when the document is valid
        // JSON with a UUID `id`. For the `Vec<_>` step/event batches the
        // thread the batch is keyed by is the identifier an operator needs, so
        // it is reported next to the element's own id (WI#321 NY-21).
        let id = Uuid::new_v4();
        let thread = Uuid::new_v4();
        assert_eq!(
            record_id_hint(&serde_json::json!({"id": id.to_string().to_uppercase()}).to_string())
                .describe(),
            id.to_string(),
            "valid identifiers must be printed in canonical UUID form"
        );
        assert_eq!(
            record_id_hint(&serde_json::json!([{"id": id, "thread_id": thread}]).to_string())
                .describe(),
            format!("{id} (thread {thread})")
        );
        assert_eq!(
            record_id_hint(&serde_json::json!([{"thread_id": thread}]).to_string()).describe(),
            format!("thread {thread}")
        );
        assert_eq!(record_id_hint("{not json").describe(), "unknown");
        assert_eq!(record_id_hint(r#"{}"#).describe(), "unknown");
        assert_eq!(record_id_hint(r#"[]"#).describe(), "unknown");
    }

    #[test]
    fn record_id_hint_replaces_invalid_ids_with_static_markers() {
        let thread = Uuid::new_v4();
        for invalid in [
            serde_json::json!("stored text\nFORGED LOG LINE"),
            serde_json::json!("x".repeat(10_000)),
            serde_json::json!(7),
            serde_json::Value::Null,
        ] {
            assert_eq!(
                record_id_hint(&serde_json::json!({"id": invalid}).to_string()).describe(),
                "invalid"
            );
            assert_eq!(
                record_id_hint(
                    &serde_json::json!([{"id": invalid, "thread_id": thread}]).to_string()
                )
                .describe(),
                format!("invalid (thread {thread})")
            );
            assert_eq!(
                record_id_hint(
                    &serde_json::json!([{"id": thread, "thread_id": invalid}]).to_string()
                )
                .describe(),
                format!("{thread} (thread invalid)")
            );
            assert_eq!(
                record_id_hint(&serde_json::json!([{"thread_id": invalid}]).to_string()).describe(),
                "thread invalid"
            );
        }
    }

    #[test]
    fn mission_absent_required_fields_matches_the_schema() {
        // WI#1185: check the allowlist against a serialized mission, then
        // verify that the diagnosis reports each omitted key.
        let mut complete = baseline_mission_value();
        assert!(
            mission_absent_required_fields(&complete).is_empty(),
            "a complete mission document omits no required field"
        );
        for field in MISSION_REQUIRED_FIELDS {
            assert!(
                complete.get(*field).is_some(),
                "required field {field} must exist on a serialized mission"
            );
        }

        let object = complete
            .as_object_mut()
            .expect("mission should be an object");
        for field in ["id", "cadence", "created_at"] {
            object.remove(field);
        }
        assert_eq!(
            mission_absent_required_fields(&complete),
            vec!["id", "cadence", "created_at"],
            "every omitted required field is reported, not just the first"
        );

        // The list must stay a subset of the schema allowlist, so nothing it
        // prints can name stored content.
        for field in MISSION_REQUIRED_FIELDS {
            assert!(
                MISSION_SCHEMA_FIELDS.contains(field),
                "required field {field} must be allowlisted"
            );
        }

        // A document that is not an object has no top-level fields to report.
        assert!(mission_absent_required_fields(&serde_json::json!([1, 2, 3])).is_empty());

        // Pin against the type: a document carrying only the required fields
        // must deserialize, so a field added without a default breaks this
        // test instead of silently changing what the diagnosis reports.
        let mut required_only = baseline_mission_value();
        let object = required_only
            .as_object_mut()
            .expect("mission should be an object");
        object.retain(|key, _| MISSION_REQUIRED_FIELDS.contains(&key.as_str()));
        assert!(
            serde_json::from_value::<Mission>(required_only).is_ok(),
            "a document with only the required fields must still load"
        );
    }

    #[test]
    fn parse_error_kind_is_static_and_never_quotes_the_value() {
        // NY-18: the Display text of a serde error quotes the stored value on
        // a data mismatch. The classify() class does not, which is why it is
        // what `warn!` carries.
        let data = serde_json::from_str::<Vec<u32>>(r#""LEAKED""#).expect_err("data error");
        assert_eq!(parse_error_kind(&data), "data");
        assert!(data.to_string().contains("LEAKED"));
        assert!(!parse_error_kind(&data).contains("LEAKED"));

        let syntax = serde_json::from_str::<Vec<u32>>("[}").expect_err("syntax error");
        assert_eq!(parse_error_kind(&syntax), "syntax");
        let eof = serde_json::from_str::<Vec<u32>>("[1,").expect_err("eof error");
        assert_eq!(parse_error_kind(&eof), "eof");
    }

    #[test]
    fn mission_missing_field_is_allowlisted_and_never_quotes_values() {
        let mission = Mission::new(
            ProjectId::new(),
            "test-user",
            "incomplete",
            "keep working",
            lunarwing_engine::MissionCadence::Manual,
        );
        let mut raw = serde_json::json!(mission);
        raw.as_object_mut()
            .expect("mission should be an object")
            .remove("goal");
        let missing = serde_json::from_value::<Mission>(raw).expect_err("missing goal");
        assert_eq!(mission_missing_field(&missing), Some("goal"));

        // WI#930: a source-text parse appends ` at line N column M`, which
        // must not hide the field name.
        let mut positioned_raw = serde_json::to_value(Mission::new(
            ProjectId::new(),
            "test-user",
            "incomplete",
            "keep working",
            lunarwing_engine::MissionCadence::Manual,
        ))
        .expect("mission json");
        positioned_raw
            .as_object_mut()
            .expect("mission should be an object")
            .remove("goal");
        let positioned =
            serde_json::from_str::<Mission>(&positioned_raw.to_string()).expect_err("missing goal");
        assert!(positioned.to_string().contains(" at line "));
        assert_eq!(mission_missing_field(&positioned), Some("goal"));

        let forged =
            <serde_json::Error as serde::de::Error>::custom("missing field `stored_user_content`");
        assert_eq!(mission_missing_field(&forged), None);
    }

    fn baseline_mission_value() -> serde_json::Value {
        serde_json::to_value(Mission::new(
            ProjectId::new(),
            "test-user",
            "probe",
            "keep working",
            lunarwing_engine::MissionCadence::Manual,
        ))
        .expect("mission json")
    }

    fn parse_failure(raw: &serde_json::Value) -> serde_json::Error {
        serde_json::from_value::<Mission>(raw.clone()).expect_err("mission must not parse")
    }

    #[test]
    fn mission_parse_field_locates_the_failing_schema_field() {
        // WI#930: `unknown variant` and type errors name the value, never the
        // field. The probe must identify the top-level field without quoting
        // anything from the document (NY-18).
        let mut unknown_variant = baseline_mission_value();
        unknown_variant["cadence"] = serde_json::json!("not-a-cadence");
        let error = parse_failure(&unknown_variant);
        assert_eq!(
            mission_parse_field(&unknown_variant, &error),
            Some("cadence")
        );

        let mut wrong_type = baseline_mission_value();
        wrong_type["max_threads_per_day"] = serde_json::json!("many");
        let error = parse_failure(&wrong_type);
        assert_eq!(
            mission_parse_field(&wrong_type, &error),
            Some("max_threads_per_day")
        );

        let mut bad_id = baseline_mission_value();
        bad_id["id"] = serde_json::json!("not-a-uuid");
        let error = parse_failure(&bad_id);
        assert_eq!(mission_parse_field(&bad_id, &error), Some("id"));

        let mut bad_pending = baseline_mission_value();
        bad_pending["pending_interrupted_threads"] = serde_json::json!(["not-a-uuid"]);
        let error = parse_failure(&bad_pending);
        assert_eq!(
            mission_parse_field(&bad_pending, &error),
            Some("pending_interrupted_threads")
        );

        // A missing required field is named by serde itself.
        let mut missing = baseline_mission_value();
        missing.as_object_mut().expect("object").remove("goal");
        let error = parse_failure(&missing);
        assert_eq!(mission_parse_field(&missing, &error), Some("goal"));

        // Nothing locatable (the document is not even an object) and a valid
        // document at a forged error both stay silent instead of guessing.
        let error = parse_failure(&serde_json::json!([1, 2, 3]));
        assert_eq!(
            mission_parse_field(&serde_json::json!([1, 2, 3]), &error),
            None
        );
        let valid = baseline_mission_value();
        let forged = <serde_json::Error as serde::de::Error>::custom("forged");
        assert_eq!(mission_parse_field(&valid, &forged), None);
    }

    #[test]
    fn parse_mission_document_reports_positions_and_keeps_duplicate_keys_loadable() {
        // WI#930: the two-pass load reported line=0 column=0 for every data
        // error because `from_value` has no source position.
        let mut raw = baseline_mission_value();
        raw["cadence"] = serde_json::json!("not-a-cadence");
        let content = raw.to_string();
        let raw: serde_json::Value = serde_json::from_str(&content).expect("value");
        let error = parse_mission_document(&content, &raw).expect_err("invalid cadence");
        assert_eq!(error.line(), 1, "one-line document: {error}");
        assert!(
            error.column() > 0,
            "the parser must report a column: {error}"
        );

        // `Value` resolves duplicate keys last-wins while a direct struct
        // parse rejects them. Such a record loaded before this split, so the
        // compatibility fallback must keep accepting it.
        let content = serde_json::to_string(&baseline_mission_value()).expect("mission json");
        let duplicated = content.replacen("{", "{\"name\":\"duplicate\",", 1);
        let raw: serde_json::Value = serde_json::from_str(&duplicated).expect("value");
        assert!(
            serde_json::from_str::<Mission>(&duplicated).is_err(),
            "the fixture must be rejected by a direct parse"
        );
        assert!(parse_mission_document(&duplicated, &raw).is_ok());
    }

    #[test]
    fn canonical_default_project_ignores_non_default_projects() {
        // The picker is fed the caller's whole project list, so only projects
        // actually named "default" may compete — an older custom project must
        // never be returned as the default (WI#321).
        let mut research = Project::new("u", "research", "r");
        research.created_at = chrono::Utc::now() - chrono::Duration::hours(5);
        let default = Project::new("u", "default", "d");
        let refs = [&research, &default];
        assert_eq!(
            canonical_default_project(&refs).map(|project| project.id),
            Some(default.id)
        );
        assert!(canonical_default_project(&[&research]).is_none());
    }

    #[test]
    fn canonical_default_project_picks_the_oldest_whatever_the_input_order() {
        // Kills the `sort_by_key(..)` → `reverse()` mutant deterministically:
        // every input permutation must yield the same (oldest) project, so the
        // order handed in cannot decide the answer. A two-element slice lets
        // the mutant pass about half the time, which is why this covers all
        // six orderings of three defaults (WI#321 NY-20).
        let base = chrono::Utc::now();
        let mut oldest = Project::new("u", "default", "oldest");
        oldest.created_at = base - chrono::Duration::hours(3);
        let mut middle = Project::new("u", "default", "middle");
        middle.created_at = base - chrono::Duration::hours(2);
        let mut newest = Project::new("u", "default", "newest");
        newest.created_at = base - chrono::Duration::hours(1);
        for order in [
            [&oldest, &middle, &newest],
            [&oldest, &newest, &middle],
            [&middle, &oldest, &newest],
            [&middle, &newest, &oldest],
            [&newest, &oldest, &middle],
            [&newest, &middle, &oldest],
        ] {
            assert_eq!(
                canonical_default_project(&order).map(|project| project.id),
                Some(oldest.id),
                "the oldest default must win regardless of input order"
            );
        }

        // Ties break on the id, not on the input position.
        let mut first = Project::new("u", "default", "tie a");
        first.created_at = base;
        let mut second = Project::new("u", "default", "tie b");
        second.created_at = base;
        let (low, high) = if first.id.0 < second.id.0 {
            (&first, &second)
        } else {
            (&second, &first)
        };
        assert_eq!(
            canonical_default_project(&[high, low]).map(|project| project.id),
            Some(low.id)
        );
    }

    #[cfg(feature = "libsql")]
    #[tokio::test]
    async fn legacy_mission_missing_state_fields_survives_boot_reload() {
        let (db, _temp_dir) = crate::testing::test_db().await;
        let workspace = Arc::new(Workspace::new_with_db("legacy-mission-boot", db));
        let store = HybridStore::new(Some(Arc::clone(&workspace)));
        let project = Project::new("test-user", "legacy project", "test");
        let mission = Mission::new(
            project.id,
            "test-user",
            "safetylayer-watch",
            "keep watching",
            lunarwing_engine::MissionCadence::Manual,
        );
        store.save_project(&project).await.expect("save project");
        store.save_mission(&mission).await.expect("save mission");
        let path = mission_path(
            &store.project_slug(project.id).await,
            &mission.name,
            mission.id,
        );
        let mut raw: serde_json::Value = serde_json::from_str(
            &workspace
                .read_primary(&path)
                .await
                .expect("read mission")
                .content,
        )
        .expect("mission json");
        let object = raw.as_object_mut().expect("mission should be an object");
        for field in [
            "current_focus",
            "approach_history",
            "thread_history",
            "pending_interrupted_threads",
            "success_criteria",
            "max_threads_per_day",
            "threads_today",
            "last_trigger_payload",
            "metadata",
            "next_fire_at",
        ] {
            object.remove(field);
        }
        workspace
            .write(&path, &raw.to_string())
            .await
            .expect("write legacy mission");

        let reloaded = HybridStore::new(Some(Arc::clone(&workspace)));
        reloaded
            .load_state_from_workspace()
            .await
            .expect("reload engine state");
        let loaded = reloaded
            .load_mission(mission.id)
            .await
            .expect("load mission")
            .expect("legacy mission must survive boot");
        assert_eq!(loaded.name, "safetylayer-watch");
        assert!(loaded.approach_history.is_empty());
        assert!(loaded.thread_history.is_empty());
        assert!(loaded.pending_interrupted_threads.is_empty());
        assert_eq!(loaded.max_threads_per_day, 30);
        assert_eq!(loaded.metadata, serde_json::json!({}));
    }

    #[cfg(feature = "libsql")]
    #[tokio::test]
    #[traced_test]
    async fn corrupt_mission_json_warns_with_identifiers_instead_of_vanishing() {
        // WI#321 regression: a mission.json that fails to deserialize used to be
        // dropped at debug! — the mission then disappeared from every listing
        // and schedule with no above-debug signal. It must now warn, name the
        // record, and still be absent from the loaded map (the drop is real).
        let (db, _temp_dir) = crate::testing::test_db().await;
        let workspace = Arc::new(Workspace::new_with_db("corrupt-mission-warn", db));
        let store = HybridStore::new(Some(Arc::clone(&workspace)));
        let project = Project::new("test-user", "warn project", "test");
        let mission = Mission::new(
            project.id,
            "test-user",
            "vanishing-mission",
            "should warn",
            lunarwing_engine::MissionCadence::Manual,
        );
        store.save_project(&project).await.expect("save project");
        store.save_mission(&mission).await.expect("save mission");

        // Schema-invalid but still parseable JSON: the id survives for the
        // warning, the typed deserialization does not.
        let path = mission_path(
            &store.project_slug(project.id).await,
            &mission.name,
            mission.id,
        );
        assert!(
            path.contains(&mission.name),
            "the fixture must cover the slugged-name path called out by OA-8"
        );
        let mut raw: serde_json::Value = serde_json::from_str(
            &workspace
                .read_primary(&path)
                .await
                .expect("read mission")
                .content,
        )
        .expect("mission json");
        raw["cadence"] = serde_json::json!("not-a-cadence");
        workspace
            .write(&path, &raw.to_string())
            .await
            .expect("corrupt mission");

        let reloaded = HybridStore::new(Some(Arc::clone(&workspace)));
        reloaded
            .load_state_from_workspace()
            .await
            .expect("reload engine state");

        assert!(
            reloaded
                .load_mission(mission.id)
                .await
                .expect("load")
                .is_none(),
            "a mission that failed to parse must not silently appear as loaded"
        );
        let mission_id = mission.id.0.to_string();
        let goal = mission.goal.clone();
        logs_assert(|lines: &[&str]| {
            assert_logged_at(
                lines,
                "WARN",
                &[
                    "dropping mission: failed to parse",
                    &mission_id,
                    &path,
                    "error_kind=data",
                    "field=\"cadence\"",
                    "line=1",
                    "content_bytes=",
                ],
            )?;
            // WI#930: `from_value` reported line=0 column=0 for every data
            // error, which hid where the document went wrong.
            let warn_line = lines
                .iter()
                .find(|line| {
                    line_has_level(line, "WARN")
                        && line.contains("dropping mission: failed to parse")
                })
                .ok_or_else(|| format!("missing mission parse warning: {lines:?}"))?;
            if warn_line.contains("line=0") || warn_line.contains("column=0") {
                return Err(format!(
                    "mission parse warning must carry a real source position: {warn_line}"
                ));
            }
            assert_logged_at(
                lines,
                "WARN",
                &[
                    "engine boot: mission records were dropped",
                    "mission_records=1",
                ],
            )?;
            // OA-8: the required operator path legitimately carries the slugged
            // name. Exclude that path before checking no separate name field or
            // other user content reaches warn; the goal and raw serde value must
            // stay out too (NY-18).
            let without_paths: Vec<String> = lines
                .iter()
                .map(|line| line.replace(&path, "<mission-path>"))
                .collect();
            let without_paths: Vec<&str> = without_paths.iter().map(String::as_str).collect();
            assert_no_log_carries_at_or_above(&without_paths, &mission.name, "WARN")?;
            assert_no_log_carries_at_or_above(lines, &goal, "WARN")?;
            assert_no_log_carries_at_or_above(lines, "not-a-cadence", "WARN")
        });
    }

    /// Paths the boot scan quarantined for `mission_path` under `backups/`.
    async fn quarantined_copies(workspace: &Workspace, mission_path: &str) -> Vec<String> {
        let prefix = format!("backups/{mission_path}.unparseable-");
        workspace
            .list_all()
            .await
            .expect("list workspace")
            .into_iter()
            .filter(|candidate| candidate.starts_with(&prefix))
            .collect()
    }

    #[cfg(feature = "libsql")]
    #[tokio::test]
    #[traced_test]
    async fn unparseable_mission_json_is_quarantined_under_backups_at_boot() {
        // WI#576 (note 17058 point 3): a record that fails to deserialize used
        // to leave nothing behind but a warn line, so the doomed file dropped
        // again at every boot with no material to inspect. The bytes that
        // failed must be copied into the reserved `backups/` namespace, and
        // the warn must name the copy so an operator can find it. The drop
        // itself is unchanged — the copy is evidence, not a repair.
        let (db, _temp_dir) = crate::testing::test_db().await;
        let workspace = Arc::new(Workspace::new_with_db("mission-quarantine", db));
        let store = HybridStore::new(Some(Arc::clone(&workspace)));
        let project = Project::new("test-user", "quarantine project", "test");
        let mission = Mission::new(
            project.id,
            "test-user",
            "safetylayer-watch",
            "keep watching",
            lunarwing_engine::MissionCadence::Manual,
        );
        store.save_project(&project).await.expect("save project");
        store.save_mission(&mission).await.expect("save mission");

        let path = mission_path(
            &store.project_slug(project.id).await,
            &mission.name,
            mission.id,
        );
        let mut raw: serde_json::Value = serde_json::from_str(
            &workspace
                .read_primary(&path)
                .await
                .expect("read mission")
                .content,
        )
        .expect("mission json");
        // Schema-invalid but parseable: a legacy value the struct rejects.
        raw["cadence"] = serde_json::json!("not-a-cadence");
        let corrupt = raw.to_string();
        workspace
            .write(&path, &corrupt)
            .await
            .expect("corrupt mission");

        let reloaded = HybridStore::new(Some(Arc::clone(&workspace)));
        reloaded
            .load_state_from_workspace()
            .await
            .expect("reload engine state");

        assert!(
            reloaded
                .load_mission(mission.id)
                .await
                .expect("load")
                .is_none(),
            "the drop itself is unchanged: the record is still not loaded"
        );
        assert_eq!(
            workspace
                .read_primary(&path)
                .await
                .expect("the original must stay for the operator to repair")
                .content,
            corrupt
        );

        let quarantined = quarantined_copies(&workspace, &path).await;
        assert_eq!(quarantined.len(), 1, "one copy for these bytes");
        assert_eq!(
            workspace
                .read_primary(&quarantined[0])
                .await
                .expect("read quarantine copy")
                .content,
            corrupt,
            "the quarantined copy must carry the exact bytes that failed"
        );
        let quarantine = quarantined[0].clone();
        logs_assert(|lines: &[&str]| {
            assert_logged_at(
                lines,
                "WARN",
                &[
                    "dropping mission: failed to parse",
                    &path,
                    &quarantine,
                    "error_kind=data",
                ],
            )
        });
    }

    #[cfg(feature = "libsql")]
    #[tokio::test]
    async fn repeated_failed_boots_keep_one_copy_per_distinct_content() {
        // WI#576 (review AEX-1): a record whose bytes stay the same must not
        // gain a copy per boot, because nothing prunes these copies. Two
        // boots over the same bytes leave one copy;
        // a record that changed and still fails gets a second one, and the
        // first stays as it was.
        let (db, _temp_dir) = crate::testing::test_db().await;
        let workspace = Arc::new(Workspace::new_with_db("mission-quarantine-twice", db));
        let store = HybridStore::new(Some(Arc::clone(&workspace)));
        let project = Project::new("test-user", "quarantine twice", "test");
        let mission = Mission::new(
            project.id,
            "test-user",
            "twice-dropped",
            "keep watching",
            lunarwing_engine::MissionCadence::Manual,
        );
        store.save_project(&project).await.expect("save project");
        store.save_mission(&mission).await.expect("save mission");

        let path = mission_path(
            &store.project_slug(project.id).await,
            &mission.name,
            mission.id,
        );
        let mut raw: serde_json::Value = serde_json::from_str(
            &workspace
                .read_primary(&path)
                .await
                .expect("read mission")
                .content,
        )
        .expect("mission json");
        raw["cadence"] = serde_json::json!("not-a-cadence");
        let corrupt = raw.to_string();
        workspace
            .write(&path, &corrupt)
            .await
            .expect("corrupt mission");

        for boot in 1..=2 {
            let reloaded = HybridStore::new(Some(Arc::clone(&workspace)));
            reloaded
                .load_state_from_workspace()
                .await
                .expect("reload engine state");
            let quarantined = quarantined_copies(&workspace, &path).await;
            assert_eq!(
                quarantined.len(),
                1,
                "boot {boot} over the same bytes must keep exactly one copy"
            );
            assert_eq!(
                workspace
                    .read_primary(&quarantined[0])
                    .await
                    .expect("read quarantine copy")
                    .content,
                corrupt
            );
        }

        raw["cadence"] = serde_json::json!("still-not-a-cadence");
        let changed = raw.to_string();
        workspace
            .write(&path, &changed)
            .await
            .expect("change the corrupt mission");
        let reloaded = HybridStore::new(Some(Arc::clone(&workspace)));
        reloaded
            .load_state_from_workspace()
            .await
            .expect("reload engine state");
        let mut contents = Vec::new();
        for copy in quarantined_copies(&workspace, &path).await {
            contents.push(
                workspace
                    .read_primary(&copy)
                    .await
                    .expect("read quarantine copy")
                    .content,
            );
        }
        contents.sort();
        let mut expected = vec![corrupt, changed];
        expected.sort();
        assert_eq!(
            contents, expected,
            "a changed record gets its own copy and the first one stays"
        );
    }

    #[cfg(feature = "libsql")]
    #[tokio::test]
    #[traced_test]
    async fn syntactically_broken_mission_json_is_quarantined_at_boot() {
        // The outer from_str arm does carry a real line/column, but it drops
        // the record just the same, so it needs the same evidence copy.
        let (db, _temp_dir) = crate::testing::test_db().await;
        let workspace = Arc::new(Workspace::new_with_db("mission-quarantine-syntax", db));
        let store = HybridStore::new(Some(Arc::clone(&workspace)));
        let project = Project::new("test-user", "quarantine syntax", "test");
        let mission = Mission::new(
            project.id,
            "test-user",
            "truncated-mission",
            "keep watching",
            lunarwing_engine::MissionCadence::Manual,
        );
        store.save_project(&project).await.expect("save project");
        store.save_mission(&mission).await.expect("save mission");

        let path = mission_path(
            &store.project_slug(project.id).await,
            &mission.name,
            mission.id,
        );
        let corrupt = "{\"id\": ".to_owned();
        workspace
            .write(&path, &corrupt)
            .await
            .expect("truncate mission");

        let reloaded = HybridStore::new(Some(Arc::clone(&workspace)));
        reloaded
            .load_state_from_workspace()
            .await
            .expect("reload engine state");

        let quarantined = quarantined_copies(&workspace, &path).await;
        assert_eq!(quarantined.len(), 1, "one copy for these bytes");
        assert_eq!(
            workspace
                .read_primary(&quarantined[0])
                .await
                .expect("read quarantine copy")
                .content,
            corrupt
        );
        let quarantine = quarantined[0].clone();
        logs_assert(|lines: &[&str]| {
            assert_logged_at(
                lines,
                "WARN",
                &[
                    "dropping mission: failed to parse mission.json",
                    &path,
                    &quarantine,
                ],
            )
        });
    }

    #[cfg(feature = "libsql")]
    #[tokio::test]
    #[traced_test]
    async fn quarantined_mission_publishes_an_operator_alert_at_boot() {
        // WI#1185: the per-record WARN scrolls away with the boot log, so the
        // drop was invisible without log access. The alert must name the record
        // and its quarantine copy, carry only allowlisted diagnostics, and
        // never repeat the stored content (WI#321 NY-18).
        let (db, _temp_dir) = crate::testing::test_db().await;
        let workspace = Arc::new(Workspace::new_with_db("mission-quarantine-alert", db));
        let store = HybridStore::new(Some(Arc::clone(&workspace)));
        let project = Project::new("test-user", "alert project", "test");
        let mission = Mission::new(
            project.id,
            "test-user",
            "safetylayer-watch",
            "private goal text",
            lunarwing_engine::MissionCadence::Manual,
        );
        store.save_project(&project).await.expect("save project");
        store.save_mission(&mission).await.expect("save mission");

        let path = mission_path(
            &store.project_slug(project.id).await,
            &mission.name,
            mission.id,
        );
        let mut raw: serde_json::Value = serde_json::from_str(
            &workspace
                .read_primary(&path)
                .await
                .expect("read mission")
                .content,
        )
        .expect("mission json");
        raw["cadence"] = serde_json::json!("not-a-cadence");
        workspace
            .write(&path, &raw.to_string())
            .await
            .expect("corrupt mission");

        let reloaded = HybridStore::new(Some(Arc::clone(&workspace)));
        reloaded
            .load_state_from_workspace()
            .await
            .expect("reload engine state");

        let alert_path = mission_quarantine_alert_path(&path);
        let alert: serde_json::Value = serde_json::from_str(
            &workspace
                .read_primary(&alert_path)
                .await
                .expect("read quarantine alert")
                .content,
        )
        .expect("alert json");
        assert_eq!(alert["kind"], "mission.quarantined");
        assert_eq!(alert["mission_path"], path.as_str());
        assert_eq!(alert["mission_id"], mission.id.0.to_string());
        assert_eq!(alert["error_kind"], "data");
        assert_eq!(alert["field"], "cadence");
        assert_eq!(alert["content_bytes"], raw.to_string().len());
        assert_eq!(alert["boots_quarantined"], 1);
        assert_eq!(alert["unchanged_since_first_quarantine"], false);
        assert_eq!(
            alert["quarantine_path"],
            unparseable_mission_copy_path(&path, &raw.to_string()).as_str()
        );
        assert!(
            alert["line"].as_u64().is_some_and(|line| line > 0),
            "the alert must carry a real source position: {alert}"
        );
        assert_eq!(
            alert["absent_required_fields"],
            serde_json::json!([]),
            "a complete document reports no absent required field"
        );

        logs_assert(|lines: &[&str]| {
            assert_logged_at(
                lines,
                "WARN",
                &[
                    "mission record quarantined again",
                    &path,
                    &alert_path,
                    "boots_quarantined=1",
                ],
            )?;
            assert_no_log_carries_at_or_above(lines, "not-a-cadence", "WARN")?;
            assert_no_log_carries_at_or_above(lines, "private goal text", "WARN")
        });
    }

    #[cfg(feature = "libsql")]
    #[tokio::test]
    #[traced_test]
    async fn quarantined_mission_without_an_id_names_every_absent_required_field() {
        // WI#1185: a record whose `id` is absent reports `mission_id=unknown`
        // and `field="cadence"`, which reads like a cadence-only repair. The
        // alert must say up front that `id` is missing too, so an operator
        // does not repair the cadence and get a second quarantined record.
        let (db, _temp_dir) = crate::testing::test_db().await;
        let workspace = Arc::new(Workspace::new_with_db("mission-quarantine-absent", db));
        let store = HybridStore::new(Some(Arc::clone(&workspace)));
        let project = Project::new("test-user", "absent project", "test");
        let mission = Mission::new(
            project.id,
            "test-user",
            "safetylayer-watch",
            "private goal text",
            lunarwing_engine::MissionCadence::Manual,
        );
        store.save_project(&project).await.expect("save project");
        store.save_mission(&mission).await.expect("save mission");

        let path = mission_path(
            &store.project_slug(project.id).await,
            &mission.name,
            mission.id,
        );
        let mut raw: serde_json::Value = serde_json::from_str(
            &workspace
                .read_primary(&path)
                .await
                .expect("read mission")
                .content,
        )
        .expect("mission json");
        raw.as_object_mut()
            .expect("mission should be an object")
            .remove("id");
        raw["cadence"] = serde_json::json!("not-a-cadence");
        workspace
            .write(&path, &raw.to_string())
            .await
            .expect("corrupt mission");

        let reloaded = HybridStore::new(Some(Arc::clone(&workspace)));
        reloaded
            .load_state_from_workspace()
            .await
            .expect("reload engine state");

        let alert: serde_json::Value = serde_json::from_str(
            &workspace
                .read_primary(&mission_quarantine_alert_path(&path))
                .await
                .expect("read quarantine alert")
                .content,
        )
        .expect("alert json");
        assert_eq!(alert["mission_id"], "unknown");
        assert_eq!(alert["field"], "cadence");
        assert_eq!(alert["absent_required_fields"], serde_json::json!(["id"]));

        // Repairing the reported field alone must not load the record: the
        // alert has to keep standing with the remaining absent field.
        raw["cadence"] = serde_json::json!("Manual");
        workspace
            .write(&path, &raw.to_string())
            .await
            .expect("repair cadence only");
        let repaired_cadence = HybridStore::new(Some(Arc::clone(&workspace)));
        repaired_cadence
            .load_state_from_workspace()
            .await
            .expect("reload engine state");
        assert!(
            repaired_cadence
                .load_mission(mission.id)
                .await
                .expect("load mission")
                .is_none(),
            "a record without an id must not load"
        );
        let second: serde_json::Value = serde_json::from_str(
            &workspace
                .read_primary(&mission_quarantine_alert_path(&path))
                .await
                .expect("read quarantine alert")
                .content,
        )
        .expect("alert json");
        assert_eq!(second["kind"], "mission.quarantined");
        assert_eq!(second["absent_required_fields"], serde_json::json!(["id"]));

        logs_assert(|lines: &[&str]| {
            // Both boots drop the record, so two lines carry the diagnosis.
            assert_logged_count(lines, "WARN", "dropping mission: failed to parse", 2)?;
            assert_logged_count(lines, "WARN", "absent_required_fields=[\"id\"]", 2)?;
            assert_no_log_carries_at_or_above(lines, "not-a-cadence", "WARN")?;
            assert_no_log_carries_at_or_above(lines, "private goal text", "WARN")
        });
    }

    #[cfg(feature = "libsql")]
    #[tokio::test]
    #[traced_test]
    async fn unchanged_quarantined_mission_escalates_after_repeated_boots() {
        // WI#1185: eight boots over the same bytes must read as "nobody
        // repaired this", not as eight identical warnings. The tally advances
        // only while the bytes are unchanged, and the escalation repeats once
        // per window rather than on every boot after the threshold.
        let (db, _temp_dir) = crate::testing::test_db().await;
        let workspace = Arc::new(Workspace::new_with_db("mission-quarantine-tally", db));
        let store = HybridStore::new(Some(Arc::clone(&workspace)));
        let project = Project::new("test-user", "tally project", "test");
        let mission = Mission::new(
            project.id,
            "test-user",
            "safetylayer-watch",
            "keep watching",
            lunarwing_engine::MissionCadence::Manual,
        );
        store.save_project(&project).await.expect("save project");
        store.save_mission(&mission).await.expect("save mission");

        let path = mission_path(
            &store.project_slug(project.id).await,
            &mission.name,
            mission.id,
        );
        let mut raw: serde_json::Value = serde_json::from_str(
            &workspace
                .read_primary(&path)
                .await
                .expect("read mission")
                .content,
        )
        .expect("mission json");
        raw["cadence"] = serde_json::json!("not-a-cadence");
        workspace
            .write(&path, &raw.to_string())
            .await
            .expect("corrupt mission");

        let windows: usize = 2;
        for expected in 1..=MISSION_QUARANTINE_ESCALATION_BOOTS * windows as u64 {
            if expected == MISSION_QUARANTINE_ESCALATION_BOOTS {
                let path = mission_quarantine_tally_path(&path);
                let before = workspace.read_primary(&path).await.unwrap().content;
                let failed = HybridStore::new(Some(Arc::clone(&workspace)));
                failed
                    .fail_workspace_reads
                    .lock()
                    .await
                    .insert(path.clone());
                failed.load_state_from_workspace().await.unwrap();
                assert_eq!(workspace.read_primary(&path).await.unwrap().content, before);
            }
            let reloaded = HybridStore::new(Some(Arc::clone(&workspace)));
            reloaded
                .load_state_from_workspace()
                .await
                .expect("reload engine state");
            let tally: serde_json::Value = serde_json::from_str(
                &workspace
                    .read_primary(&mission_quarantine_tally_path(&path))
                    .await
                    .expect("read tally")
                    .content,
            )
            .expect("tally json");
            assert_eq!(
                tally["boots"], expected,
                "boot {expected} over unchanged bytes must advance the tally"
            );
        }

        logs_assert(|lines: &[&str]| {
            // One escalation per completed window, and every one of them names
            // the record and the alert an operator has to act on.
            assert_logged_count(
                lines,
                "WARN",
                "mission record unchanged since quarantine",
                windows,
            )?;
            let escalations: Vec<&&str> = lines
                .iter()
                .filter(|line| {
                    line_has_level(line, "WARN")
                        && line.contains("mission record unchanged since quarantine")
                })
                .collect();
            for line in escalations {
                if !line.contains(&path) || !line.contains(&mission_quarantine_alert_path(&path)) {
                    return Err(format!("escalation must name record and alert: {line}"));
                }
            }
            Ok(())
        });
    }

    #[cfg(feature = "libsql")]
    #[tokio::test]
    #[traced_test]
    async fn changed_quarantined_mission_restarts_its_escalation_tally() {
        // WI#1185: the alert is deduplicated by content. A record that is
        // touched but still broken is a new quarantine, not the same one, so
        // the tally restarts and must not inherit the old boot count.
        let (db, _temp_dir) = crate::testing::test_db().await;
        let workspace = Arc::new(Workspace::new_with_db("mission-quarantine-restart", db));
        let store = HybridStore::new(Some(Arc::clone(&workspace)));
        let project = Project::new("test-user", "restart project", "test");
        let mission = Mission::new(
            project.id,
            "test-user",
            "safetylayer-watch",
            "keep watching",
            lunarwing_engine::MissionCadence::Manual,
        );
        store.save_project(&project).await.expect("save project");
        store.save_mission(&mission).await.expect("save mission");

        let path = mission_path(
            &store.project_slug(project.id).await,
            &mission.name,
            mission.id,
        );
        let mut raw: serde_json::Value = serde_json::from_str(
            &workspace
                .read_primary(&path)
                .await
                .expect("read mission")
                .content,
        )
        .expect("mission json");
        raw["cadence"] = serde_json::json!("not-a-cadence");
        workspace
            .write(&path, &raw.to_string())
            .await
            .expect("corrupt mission");

        for _ in 0..MISSION_QUARANTINE_ESCALATION_BOOTS {
            let reloaded = HybridStore::new(Some(Arc::clone(&workspace)));
            reloaded
                .load_state_from_workspace()
                .await
                .expect("reload engine state");
        }

        raw["cadence"] = serde_json::json!("still-not-a-cadence");
        workspace
            .write(&path, &raw.to_string())
            .await
            .expect("change the corrupt mission");
        let reloaded = HybridStore::new(Some(Arc::clone(&workspace)));
        reloaded
            .load_state_from_workspace()
            .await
            .expect("reload engine state");

        let alert: serde_json::Value = serde_json::from_str(
            &workspace
                .read_primary(&mission_quarantine_alert_path(&path))
                .await
                .expect("read alert")
                .content,
        )
        .expect("alert json");
        assert_eq!(
            alert["boots_quarantined"], 1,
            "changed bytes must restart the tally"
        );
        assert_eq!(alert["unchanged_since_first_quarantine"], false);
    }

    #[test]
    fn quarantine_tally_rejects_untrusted_timestamp_text() {
        let tally = serde_json::json!({
            "content_sha256": "a".repeat(64), "boots": 7, "first_seen": "invalid date"
        });
        assert!(mission_quarantine_tally(&tally.to_string()).is_none());
    }

    #[test]
    fn retirement_marker_accepts_only_a_scanned_mission_record_path() {
        // WI#1185: a retirement marker names the record it retires, and the
        // engine must only honour one that names a path the boot scan really
        // reads. Anything else is ignored, so a stray document cannot suppress
        // a quarantine for something that is not a mission record.
        let accepted = "engine/projects/default--d7b8b1f9/missions/watch--s1f9c2d3/mission.json";
        let marker = serde_json::json!({
            "mission_path": accepted,
            "decided_by": "operator",
        });
        assert_eq!(
            mission_retirement_target(&marker.to_string()).as_deref(),
            Some(accepted),
            "an operator decision field must not change what the marker retires"
        );
        // A path written with redundant separators normalizes to the same record.
        assert_eq!(
            mission_retirement_target(&format!("{{\"mission_path\": \"{accepted}/\"}}")).as_deref(),
            Some(accepted)
        );
        for rejected in [
            "engine/projects/default/missions/watch/mission.json.bak",
            "engine/projects/default/missions/watch/other.json",
            "engine/projects/default/project.json",
            "engine/.runtime/mission-quarantine/alert-abcd.json",
            "backups/engine/projects/default/missions/watch/mission.json",
            "engine/projects/default/missions//mission.json",
            "",
        ] {
            let marker = serde_json::json!({ "mission_path": rejected });
            assert!(
                mission_retirement_target(&marker.to_string()).is_none(),
                "{rejected:?} is not a scanned mission record"
            );
        }
        // Traversal resolves before the shape check, so it cannot name a
        // document outside the scanned layout.
        let traversal = serde_json::json!({
            "mission_path": "engine/projects/../../.runtime/mission-quarantine/x.json"
        });
        assert!(mission_retirement_target(&traversal.to_string()).is_none());
        for malformed in ["", "{}", "[]", "{\"mission_path\": 7}", "not json"] {
            assert!(
                mission_retirement_target(malformed).is_none(),
                "{malformed:?} must be ignored"
            );
        }
    }

    #[cfg(feature = "libsql")]
    fn retirement_marker_path(path: &str) -> String {
        format!(
            "{MISSION_QUARANTINE_ALERT_DIR}/{}",
            mission_quarantine_retirement_name(path)
        )
    }

    #[cfg(feature = "libsql")]
    async fn scan_missions(workspace: &Arc<Workspace>, expected_drops: usize) -> HybridStore {
        let store = HybridStore::new(Some(Arc::clone(workspace)));
        assert_eq!(
            store.load_missions_from_projects(workspace).await.unwrap(),
            expected_drops
        );
        store
    }

    #[cfg(feature = "libsql")]
    async fn assert_quarantine_boots(workspace: &Workspace, path: &str, boots: u64) {
        let alert = workspace
            .read_primary(&mission_quarantine_alert_path(path))
            .await
            .unwrap();
        let alert: MissionQuarantineAlert = serde_json::from_str(&alert.content).unwrap();
        assert_eq!(alert.kind, "mission.quarantined");
        assert_eq!(alert.mission_path, path);
        assert_eq!(alert.boots_quarantined, boots);
        let tally = workspace
            .read_primary(&mission_quarantine_tally_path(path))
            .await
            .unwrap();
        assert_eq!(
            mission_quarantine_tally(&tally.content).unwrap().boots,
            boots
        );
    }

    #[cfg(feature = "libsql")]
    async fn assert_quarantine_cleared(workspace: &Workspace, path: &str) {
        for stale in [
            mission_quarantine_alert_path(path),
            mission_quarantine_tally_path(path),
        ] {
            assert!(
                !workspace.exists(&stale).await.unwrap(),
                "left behind {stale}"
            );
        }
    }

    #[cfg(feature = "libsql")]
    #[tokio::test]
    #[traced_test]
    async fn retired_quarantined_mission_stops_escalating_and_keeps_its_backup() {
        let (db, _temp_dir) = crate::testing::test_db().await;
        let workspace = Arc::new(Workspace::new_with_db("mission-quarantine-retired", db));
        let store = HybridStore::new(Some(Arc::clone(&workspace)));
        let project = Project::new("test-user", "retired project", "test");
        let mission = Mission::new(
            project.id,
            "test-user",
            "safetylayer-watch",
            "private goal text",
            lunarwing_engine::MissionCadence::Manual,
        );
        store.save_project(&project).await.expect("save project");
        store.save_mission(&mission).await.expect("save mission");

        let path = mission_path(
            &store.project_slug(project.id).await,
            &mission.name,
            mission.id,
        );
        let good = workspace.read_primary(&path).await.unwrap().content;
        let mut raw: serde_json::Value = serde_json::from_str(&good).expect("mission json");
        raw["cadence"] = serde_json::json!("not-a-cadence");
        let broken = raw.to_string();
        workspace.write(&path, &broken).await.unwrap();

        // Two boots over the same bytes publish an alert and advance the tally.
        for _ in 0..2 {
            scan_missions(&workspace, 1).await;
        }
        assert_quarantine_boots(&workspace, &path, 2).await;

        let marker_path = retirement_marker_path(&path);
        workspace
            .write(
                &marker_path,
                &serde_json::json!({
                    "mission_path": format!("/{path}/"),
                    "decision": "retired: identity and cadence unconfirmable",
                })
                .to_string(),
            )
            .await
            .expect("write retirement marker");

        // Both withdrawal and the next boot still count the dropped record.
        for _ in 0..2 {
            let retired = scan_missions(&workspace, 1).await;
            assert!(retired.load_mission(mission.id).await.unwrap().is_none());
            assert_quarantine_cleared(&workspace, &path).await;
            assert!(workspace.exists(&marker_path).await.unwrap());
            assert_eq!(quarantined_copies(&workspace, &path).await.len(), 1);
        }

        // A repaired record that loads again withdraws its own retirement, so a
        // later breakage of the same path is not silently suppressed.
        workspace.write(&path, &good).await.expect("repair mission");
        let repaired = HybridStore::new(Some(Arc::clone(&workspace)));
        repaired
            .load_state_from_workspace()
            .await
            .expect("reload engine state");
        assert!(
            repaired
                .load_mission(mission.id)
                .await
                .expect("load")
                .is_some(),
            "the repaired record must load"
        );
        assert!(
            !workspace.exists(&marker_path).await.expect("exists"),
            "a record that loads again is no longer retired"
        );

        // Even the same bad bytes start a new incident after recovery.
        workspace.write(&path, &broken).await.unwrap();
        scan_missions(&workspace, 1).await;
        assert_quarantine_boots(&workspace, &path, 1).await;

        logs_assert(|lines: &[&str]| {
            assert_logged_at(
                lines,
                "WARN",
                &[
                    "mission record is retired",
                    &path,
                    "reason=\"quarantined\"",
                    "documents=2",
                ],
            )?;
            assert_logged_count(lines, "WARN", "mission record quarantined again", 3)?;
            assert_no_log_carries_at_or_above(lines, "not-a-cadence", "WARN")?;
            assert_no_log_carries_at_or_above(lines, "private goal text", "WARN")
        });
    }

    #[cfg(feature = "libsql")]
    #[tokio::test]
    #[traced_test]
    async fn stray_retirement_markers_do_not_suppress_alerts_and_survive_recovery() {
        let (db, _temp_dir) = crate::testing::test_db().await;
        let workspace = Arc::new(Workspace::new_with_db("mission-quarantine-unretired", db));
        let a = "engine/projects/p/missions/a/mission.json";
        let b = "engine/projects/p/missions/b/mission.json";
        workspace.write(a, "{").await.unwrap();
        workspace.write(b, "{").await.unwrap();
        scan_missions(&workspace, 2).await;
        assert_quarantine_boots(&workspace, b, 1).await;

        // All three misnamed files point to B. Loading A must preserve the
        // one bearing A's name. Loading B must preserve its malformed marker.
        let body = serde_json::json!({"mission_path": b, "note": "private decision"}).to_string();
        let markers = [
            (retirement_marker_path(a), body.as_str()),
            (format!("{}.bak", retirement_marker_path(b)), body.as_str()),
            (
                format!("{MISSION_QUARANTINE_ALERT_DIR}/retired-draft"),
                body.as_str(),
            ),
            (retirement_marker_path(b), "{ this is not json"),
        ];
        for (name, content) in &markers {
            workspace.write(name, content).await.unwrap();
        }
        workspace
            .write(a, &baseline_mission_value().to_string())
            .await
            .unwrap();
        scan_missions(&workspace, 1).await;
        assert_quarantine_boots(&workspace, b, 2).await;
        assert_quarantine_cleared(&workspace, a).await;
        workspace
            .write(b, &baseline_mission_value().to_string())
            .await
            .unwrap();
        scan_missions(&workspace, 0).await;
        assert_quarantine_cleared(&workspace, b).await;
        for (name, content) in &markers {
            assert_eq!(
                workspace.read_primary(name).await.unwrap().content,
                *content
            );
        }

        workspace.write(b, "{}").await.unwrap();
        scan_missions(&workspace, 1).await;
        assert_quarantine_boots(&workspace, b, 1).await;
        assert_eq!(quarantined_copies(&workspace, b).await.len(), 2);

        logs_assert(|lines: &[&str]| {
            assert_logged_count(
                lines,
                "WARN",
                "ignoring mission retirement marker without a valid mission_path",
                3,
            )?;
            assert_no_log_carries_at_or_above(lines, "private decision", "DEBUG")
        });
    }

    #[cfg(feature = "libsql")]
    #[tokio::test]
    async fn retired_partial_repairs_clear_both_quarantine_and_pending_diagnostics() {
        // The older path loses duplicate selection. The winner cannot hydrate
        // its webhook. Neither path may lose its marker or quarantine copy.
        let older = "engine/projects/p/missions/old/mission.json";
        let newer = "engine/projects/p/missions/new/mission.json";
        let mut mission = Mission::new(
            ProjectId::new(),
            "user",
            "watch",
            "goal",
            MissionCadence::Manual,
        );
        let manual = serde_json::to_string(&mission).unwrap();
        mission.updated_at += chrono::Duration::seconds(1);
        let mut webhook = serde_json::to_value(&mission).unwrap();
        let unavailable = format!("{}missing", HybridStore::mission_secret_prefix(mission.id));
        webhook["cadence"] = serde_json::json!({
            "Webhook": {"path": "hook", "secret_ref": unavailable}
        });
        let webhook = webhook.to_string();

        for start_pending in [false, true] {
            let (db, _temp_dir) = crate::testing::test_db().await;
            let workspace = Arc::new(Workspace::new_with_db("retired-partial", db));
            for path in [older, newer] {
                workspace.write(path, "{").await.unwrap();
            }
            scan_missions(&workspace, 2).await;
            for path in [older, newer] {
                assert_quarantine_boots(&workspace, path, 1).await;
            }
            if start_pending {
                workspace.write(older, &manual).await.unwrap();
                workspace.write(newer, &webhook).await.unwrap();
                scan_missions(&workspace, 1).await;
                for (path, reason) in [(older, "superseded"), (newer, "hydration_failed")] {
                    let doc = workspace
                        .read_primary(&mission_quarantine_alert_path(path))
                        .await
                        .unwrap();
                    let alert: serde_json::Value = serde_json::from_str(&doc.content).unwrap();
                    assert_eq!(alert["kind"], "mission.recovery_pending");
                    assert_eq!(alert["reason"], reason);
                    let tally = mission_quarantine_tally_path(path);
                    assert!(workspace.exists(&tally).await.unwrap());
                }
            }

            // Recreate the superseded path if the unretired scan removed it.
            for (path, content) in [(older, &manual), (newer, &webhook)] {
                workspace.write(path, content).await.unwrap();
                let marker = serde_json::json!({"mission_path": path});
                workspace
                    .write(&retirement_marker_path(path), &marker.to_string())
                    .await
                    .unwrap();
            }
            let store = scan_missions(&workspace, 1).await;
            assert!(store.load_mission(mission.id).await.unwrap().is_none());
            assert!(!workspace.exists(older).await.unwrap());
            assert!(workspace.exists(newer).await.unwrap());
            for path in [older, newer] {
                assert_quarantine_cleared(&workspace, path).await;
                let marker = retirement_marker_path(path);
                assert!(workspace.exists(&marker).await.unwrap());
                let backup = unparseable_mission_copy_path(path, "{");
                assert_eq!(workspace.read_primary(&backup).await.unwrap().content, "{");
            }
        }
    }

    #[cfg(feature = "libsql")]
    #[tokio::test]
    #[traced_test]
    async fn retired_mission_reports_incomplete_cleanup_and_retries_remaining_document() {
        let db = crate::testing::FaultInjectingTestDb::new().await;
        let workspace = Arc::new(Workspace::new_with_db("retired-delete", db.database()));
        let path = "engine/projects/p/missions/watch/mission.json";
        let alert = mission_quarantine_alert_path(path);
        let tally = mission_quarantine_tally_path(path);
        let marker = retirement_marker_path(path);
        workspace.write(path, "{").await.unwrap();
        scan_missions(&workspace, 1).await;
        assert_quarantine_boots(&workspace, path, 1).await;
        workspace
            .write(
                &marker,
                &serde_json::json!({"mission_path": path}).to_string(),
            )
            .await
            .unwrap();
        db.execute_batch(&format!(
            "CREATE TRIGGER keep_alert BEFORE DELETE ON memory_documents
             WHEN OLD.path = '{alert}'
             BEGIN SELECT RAISE(FAIL, 'injected alert delete failure'); END;"
        ))
        .await;

        scan_missions(&workspace, 1).await;
        assert!(workspace.exists(&alert).await.unwrap());
        assert!(!workspace.exists(&tally).await.unwrap());
        logs_assert(|lines: &[&str]| {
            assert_logged_at(
                lines,
                "WARN",
                &["could not withdraw mission quarantine evidence", &alert],
            )?;
            assert_logged_at(
                lines,
                "WARN",
                &[
                    "quarantine cleanup incomplete",
                    path,
                    "withdrawn=1",
                    "failed=1",
                ],
            )?;
            assert_logged_count(lines, "WARN", "diagnostics withdrawn", 0)
        });

        db.execute_batch("DROP TRIGGER keep_alert;").await;
        scan_missions(&workspace, 1).await;
        assert_quarantine_cleared(&workspace, path).await;
        assert!(workspace.exists(&marker).await.unwrap());
        logs_assert(|lines: &[&str]| {
            assert_logged_at(
                lines,
                "WARN",
                &["diagnostics withdrawn", path, "documents=1"],
            )
        });
    }

    #[cfg(feature = "libsql")]
    #[tokio::test]
    #[traced_test]
    async fn repaired_mission_withdraws_its_quarantine_alert() {
        // WI#1185: the recovery check. A record that loads again must not
        // leave a standing alert telling the operator it is still dead.
        let (db, _temp_dir) = crate::testing::test_db().await;
        let workspace = Arc::new(Workspace::new_with_db("mission-quarantine-repair", db));
        let store = HybridStore::new(Some(Arc::clone(&workspace)));
        let project = Project::new("test-user", "repair project", "test");
        let mission = Mission::new(
            project.id,
            "test-user",
            "safetylayer-watch",
            "keep watching",
            lunarwing_engine::MissionCadence::Manual,
        );
        store.save_project(&project).await.expect("save project");
        store.save_mission(&mission).await.expect("save mission");

        let path = mission_path(
            &store.project_slug(project.id).await,
            &mission.name,
            mission.id,
        );
        let good = workspace
            .read_primary(&path)
            .await
            .expect("read mission")
            .content;
        let mut raw: serde_json::Value = serde_json::from_str(&good).expect("mission json");
        raw["cadence"] = serde_json::json!("not-a-cadence");
        workspace
            .write(&path, &raw.to_string())
            .await
            .expect("corrupt mission");

        let broken = HybridStore::new(Some(Arc::clone(&workspace)));
        broken
            .load_state_from_workspace()
            .await
            .expect("reload engine state");
        let alert_path = mission_quarantine_alert_path(&path);
        assert!(
            workspace
                .read_primary(&alert_path)
                .await
                .is_ok_and(|doc| !doc.content.is_empty()),
            "the broken boot must leave an alert"
        );

        let tally_path = mission_quarantine_tally_path(&path);
        let tally = workspace.read_primary(&tally_path).await.unwrap().content;
        let unavailable = format!(
            "{}{}",
            HybridStore::mission_secret_prefix(mission.id),
            Uuid::new_v4().simple()
        );
        raw["cadence"] = serde_json::json!({
            "Webhook": {"path": "hook", "secret": null, "secret_ref": unavailable}
        });
        workspace.write(&path, &raw.to_string()).await.unwrap();
        let partial = HybridStore::new(Some(Arc::clone(&workspace)));
        partial.load_state_from_workspace().await.unwrap();
        assert!(partial.load_mission(mission.id).await.unwrap().is_none());
        let pending = workspace.read_primary(&alert_path).await.unwrap().content;
        let alert: serde_json::Value = serde_json::from_str(&pending).unwrap();
        assert_eq!(alert["kind"], "mission.recovery_pending");
        assert_eq!(alert["reason"], "hydration_failed");
        assert!(!pending.contains(&unavailable));
        assert!(alert.get("field").is_none());
        assert_eq!(
            workspace.read_primary(&tally_path).await.unwrap().content,
            tally
        );
        assert_eq!(quarantined_copies(&workspace, &path).await.len(), 1);

        workspace.write(&path, &good).await.expect("repair mission");
        let repaired = HybridStore::new(Some(Arc::clone(&workspace)));
        repaired
            .load_state_from_workspace()
            .await
            .expect("reload engine state");

        assert!(
            repaired
                .load_mission(mission.id)
                .await
                .expect("load")
                .is_some(),
            "the repaired record must load"
        );
        for stale in [alert_path, mission_quarantine_tally_path(&path)] {
            assert!(
                !workspace.exists(&stale).await.expect("exists"),
                "{stale} must be withdrawn once the record loads again"
            );
        }
        // The quarantine copy is evidence and must survive the repair.
        assert_eq!(quarantined_copies(&workspace, &path).await.len(), 1);

        logs_assert(|lines: &[&str]| {
            assert_logged_at(
                lines,
                "INFO",
                &[
                    "mission quarantine alert withdrawn",
                    &mission_quarantine_alert_path(&path),
                ],
            )
        });
    }

    #[cfg(feature = "libsql")]
    #[tokio::test]
    #[traced_test]
    async fn missing_mission_field_warns_with_allowlisted_name_at_boot() {
        let (db, _temp_dir) = crate::testing::test_db().await;
        let workspace = Arc::new(Workspace::new_with_db("missing-mission-field-warn", db));
        let store = HybridStore::new(Some(Arc::clone(&workspace)));
        let project = Project::new("test-user", "warn project", "test");
        let mission = Mission::new(
            project.id,
            "test-user",
            "incomplete-mission",
            "private goal text",
            lunarwing_engine::MissionCadence::Manual,
        );
        store.save_project(&project).await.expect("save project");
        store.save_mission(&mission).await.expect("save mission");
        let path = mission_path(
            &store.project_slug(project.id).await,
            &mission.name,
            mission.id,
        );
        let mut raw: serde_json::Value = serde_json::from_str(
            &workspace
                .read_primary(&path)
                .await
                .expect("read mission")
                .content,
        )
        .expect("mission json");
        raw.as_object_mut()
            .expect("mission should be an object")
            .remove("goal");
        workspace
            .write(&path, &raw.to_string())
            .await
            .expect("write incomplete mission");

        let reloaded = HybridStore::new(Some(Arc::clone(&workspace)));
        reloaded
            .load_state_from_workspace()
            .await
            .expect("reload engine state");
        assert!(
            reloaded
                .load_mission(mission.id)
                .await
                .expect("load")
                .is_none()
        );

        let mission_id = mission.id.0.to_string();
        logs_assert(|lines: &[&str]| {
            assert_logged_at(
                lines,
                "WARN",
                &[
                    "dropping mission: failed to parse",
                    &mission_id,
                    &path,
                    "error_kind=data",
                    "field=\"goal\"",
                    "missing_field=\"goal\"",
                ],
            )?;
            assert_no_log_carries_at_or_above(lines, "private goal text", "WARN")
        });
    }

    #[cfg(feature = "libsql")]
    #[tokio::test]
    #[traced_test]
    async fn non_json_mission_file_warns_instead_of_vanishing() {
        // OA-7: the syntax-error path is distinct from a schema-invalid JSON
        // document and must also warn at boot with its operator-facing path.
        let (db, _temp_dir) = crate::testing::test_db().await;
        let workspace = Arc::new(Workspace::new_with_db("non-json-mission-warn", db));
        let store = HybridStore::new(Some(Arc::clone(&workspace)));
        let project = Project::new("test-user", "warn project", "test");
        let mission = Mission::new(
            project.id,
            "test-user",
            "non-json-mission",
            "should warn",
            lunarwing_engine::MissionCadence::Manual,
        );
        store.save_project(&project).await.expect("save project");
        store.save_mission(&mission).await.expect("save mission");
        let path = mission_path(
            &store.project_slug(project.id).await,
            &mission.name,
            mission.id,
        );
        workspace
            .write(&path, "{ this is not json")
            .await
            .expect("corrupt mission");

        let reloaded = HybridStore::new(Some(Arc::clone(&workspace)));
        reloaded
            .load_state_from_workspace()
            .await
            .expect("reload engine state");
        assert!(reloaded.missions.read().await.is_empty());

        logs_assert(|lines: &[&str]| {
            assert_logged_at(
                lines,
                "WARN",
                &[
                    "dropping mission: failed to parse mission.json",
                    &path,
                    "record_id=\"unknown\"",
                    "error_kind=syntax",
                ],
            )?;
            assert_no_log_carries_at_or_above(lines, "this is not json", "WARN")
        });
    }

    #[cfg(feature = "libsql")]
    #[tokio::test]
    #[traced_test]
    async fn project_and_mission_read_failures_warn_at_boot() {
        // OA-7: fail the actual workspace reads after directory discovery, so
        // both boot read-failure branches prove their levels and identifiers.
        let (db, _temp_dir) = crate::testing::test_db().await;
        let workspace = Arc::new(Workspace::new_with_db("read-failure-warn", db));
        let store = HybridStore::new(Some(Arc::clone(&workspace)));
        let project = Project::new("test-user", "read project", "test");
        let second_project = Project::new("test-user", "second read project", "test");
        let mission = Mission::new(
            project.id,
            "test-user",
            "read-failure-mission",
            "should warn",
            lunarwing_engine::MissionCadence::Manual,
        );
        store.save_project(&project).await.expect("save project");
        store
            .save_project(&second_project)
            .await
            .expect("save second project");
        store.save_mission(&mission).await.expect("save mission");
        let project_file = project_path(&project.name, project.id);
        let second_project_file = project_path(&second_project.name, second_project.id);
        let mission_file = mission_path(
            &store.project_slug(project.id).await,
            &mission.name,
            mission.id,
        );

        let reloaded = HybridStore::new(Some(Arc::clone(&workspace)));
        {
            let mut failures = reloaded.fail_workspace_reads.lock().await;
            failures.insert(project_file.clone());
            failures.insert(second_project_file.clone());
            failures.insert(mission_file.clone());
        }
        reloaded
            .load_state_from_workspace()
            .await
            .expect("reload engine state");
        assert!(reloaded.projects.read().await.is_empty());
        assert!(reloaded.missions.read().await.is_empty());

        logs_assert(|lines: &[&str]| {
            assert_logged_at(
                lines,
                "WARN",
                &[
                    "dropping project record: failed to read",
                    &project_file,
                    "record_id=\"unknown\"",
                ],
            )?;
            assert_logged_at(
                lines,
                "WARN",
                &[
                    "engine boot: dropped project records after read, parse, or listing failures",
                    "dropped_records=2",
                ],
            )?;
            assert_logged_at(
                lines,
                "WARN",
                &[
                    "dropping mission: failed to read mission.json",
                    &mission_file,
                    "record_id=\"unknown\"",
                ],
            )?;
            assert_logged_at(
                lines,
                "WARN",
                &[
                    "engine boot: mission records were dropped",
                    "mission_records=1",
                ],
            )
        });
    }

    #[cfg(feature = "libsql")]
    #[tokio::test]
    #[traced_test]
    async fn project_listing_failure_warns_and_counts_missions_dropped_at_boot() {
        let (db, _temp_dir) = crate::testing::test_db().await;
        let workspace = Arc::new(Workspace::new_with_db("project-list-failure", db));
        let store = HybridStore::new(Some(Arc::clone(&workspace)));
        store
            .fail_workspace_lists
            .lock()
            .await
            .insert(PROJECTS_PREFIX.to_owned());

        store
            .load_state_from_workspace()
            .await
            .expect("reload engine state");
        assert!(store.missions.read().await.is_empty());

        logs_assert(|lines: &[&str]| {
            assert_logged_at(
                lines,
                "WARN",
                &[
                    "dropping missions: failed to list project directories",
                    PROJECTS_PREFIX,
                ],
            )?;
            assert_logged_at(
                lines,
                "WARN",
                &[
                    "engine boot: mission records were dropped",
                    "mission_records=1",
                ],
            )?;
            assert_logged_at(
                lines,
                "DEBUG",
                &[
                    "loaded engine state from workspace",
                    "missions=0",
                    "missions_dropped=1",
                ],
            )
        });
    }

    #[cfg(feature = "libsql")]
    #[tokio::test]
    #[traced_test]
    async fn mission_listing_failure_warns_and_counts_missions_dropped_at_boot() {
        let (db, _temp_dir) = crate::testing::test_db().await;
        let workspace = Arc::new(Workspace::new_with_db("mission-list-failure", db));
        let store = HybridStore::new(Some(Arc::clone(&workspace)));
        let project = Project::new("test-user", "list project", "test");
        let mission = Mission::new(
            project.id,
            "test-user",
            "list-failure-mission",
            "should warn",
            lunarwing_engine::MissionCadence::Manual,
        );
        store.save_project(&project).await.expect("save project");
        store.save_mission(&mission).await.expect("save mission");
        let missions_dir = format!("{}/missions", project_dir(&project.name, project.id));

        let reloaded = HybridStore::new(Some(Arc::clone(&workspace)));
        reloaded
            .fail_workspace_lists
            .lock()
            .await
            .insert(missions_dir.clone());
        reloaded
            .load_state_from_workspace()
            .await
            .expect("reload engine state");
        assert!(reloaded.missions.read().await.is_empty());

        logs_assert(|lines: &[&str]| {
            assert_logged_at(
                lines,
                "WARN",
                &[
                    "dropping missions: failed to list mission directories",
                    &missions_dir,
                ],
            )?;
            assert_logged_at(
                lines,
                "WARN",
                &[
                    "engine boot: mission records were dropped",
                    "mission_records=1",
                ],
            )?;
            assert_logged_at(
                lines,
                "DEBUG",
                &[
                    "loaded engine state from workspace",
                    "missions=0",
                    "missions_dropped=1",
                ],
            )
        });
    }

    #[cfg(feature = "libsql")]
    #[tokio::test]
    #[traced_test]
    async fn directory_listing_failures_warn_with_directory_and_error_kind() {
        let (db, _temp_dir) = crate::testing::test_db().await;
        let workspace = Arc::new(Workspace::new_with_db("list-failure-warn", db));
        let store = HybridStore::new(Some(Arc::clone(&workspace)));
        let project = Project::new("test-user", "listed project", "test");
        store.save_project(&project).await.expect("save project");
        let nested_directory = project_dir(&project.name, project.id);

        store
            .fail_workspace_lists
            .lock()
            .await
            .insert(PROJECTS_PREFIX.to_owned());
        let (entries, listing_failures) = store
            .file_entries(&workspace, PROJECTS_PREFIX, &[".json"])
            .await;
        assert!(entries.is_empty());
        assert_eq!(listing_failures, 1);
        store
            .fail_workspace_lists
            .lock()
            .await
            .remove(PROJECTS_PREFIX);
        store
            .fail_workspace_lists
            .lock()
            .await
            .insert(nested_directory.clone());
        store
            .load_map::<Project, _, _>(&workspace, PROJECTS_PREFIX, "project", |_| async {})
            .await;

        let top_field = format!("directory={PROJECTS_PREFIX:?}");
        let nested_field = format!("directory={nested_directory:?}");
        logs_assert(|lines: &[&str]| {
            assert_logged_at(
                lines,
                "WARN",
                &[
                    "engine boot: failed to list workspace directory",
                    &top_field,
                    "error_kind=search",
                ],
            )?;
            assert_logged_at(
                lines,
                "WARN",
                &[
                    "engine boot: failed to list workspace directory",
                    &nested_field,
                    "error_kind=search",
                ],
            )?;
            assert_logged_at(
                lines,
                "WARN",
                &[
                    "engine boot: dropped project records after read, parse, or listing failures",
                    "dropped_records=1",
                ],
            )?;
            assert_no_log_carries_at_or_above(lines, "injected workspace listing failure", "WARN")
        });
    }

    #[cfg(feature = "libsql")]
    #[tokio::test]
    #[traced_test]
    async fn corrupt_step_batch_warns_with_the_batch_identity_and_no_content() {
        // NY-18/NY-21 class: step records carry user-visible content (tool
        // output in `action_results`). A type mismatch makes serde quote the
        // stored string in its Display text, which must not reach warn; the
        // thread the batch is keyed by is what the warning names.
        let (db, _temp_dir) = crate::testing::test_db().await;
        let workspace = Arc::new(Workspace::new_with_db("corrupt-step-warn", db));
        let store = HybridStore::new(Some(Arc::clone(&workspace)));
        let thread_id = ThreadId::new();
        store
            .save_step(&Step::new(thread_id, 1))
            .await
            .expect("save step");
        let path = step_path(thread_id);
        let mut raw: serde_json::Value = serde_json::from_str(
            &workspace
                .read(&path)
                .await
                .expect("read step batch")
                .content,
        )
        .expect("step batch json");
        raw[0]["action_results"] = serde_json::json!("LEAKED TOOL OUTPUT");
        workspace
            .write(&path, &raw.to_string())
            .await
            .expect("corrupt step batch");

        let reloaded = HybridStore::new(Some(Arc::clone(&workspace)));
        reloaded
            .load_state_from_workspace()
            .await
            .expect("reload engine state");

        assert!(
            reloaded
                .load_steps(thread_id)
                .await
                .expect("load")
                .is_empty(),
            "a step batch that failed to parse must not appear as loaded"
        );
        let thread = thread_id.0.to_string();
        logs_assert(|lines: &[&str]| {
            assert_logged_at(
                lines,
                "WARN",
                &[
                    "dropping thread step batch record: failed to parse",
                    &thread,
                    "error_kind=data",
                ],
            )?;
            assert_no_log_carries_at_or_above(lines, "LEAKED TOOL OUTPUT", "WARN")
        });
    }

    #[cfg(feature = "libsql")]
    #[tokio::test]
    #[traced_test]
    async fn control_bearing_step_paths_are_escaped_at_boot() {
        let (db, _temp_dir) = crate::testing::test_db().await;
        let forged = "FORGED control_bearing_step_paths_are_escaped_at_boot: OF2_FORGED_PATH";
        let path = format!("engine/.runtime/steps/PROBEPATH\n{forged}.json");
        let doc = db
            .get_or_create_document_by_path("control-path-warn", None, &path)
            .await
            .expect("seed legacy control-bearing path");
        db.update_document(doc.id, "{not json")
            .await
            .expect("corrupt legacy step batch");
        let workspace = Arc::new(Workspace::new_with_db("control-path-warn", db));

        let reloaded = HybridStore::new(Some(Arc::clone(&workspace)));
        reloaded
            .load_state_from_workspace()
            .await
            .expect("reload engine state");
        assert!(reloaded.steps.read().await.is_empty());

        let escaped_path = format!("{path:?}");
        logs_assert(|lines: &[&str]| {
            assert_logged_at(
                lines,
                "WARN",
                &[
                    "dropping thread step batch record: failed to parse",
                    &escaped_path,
                ],
            )?;
            if lines
                .iter()
                .any(|line| line.contains(forged) && !line.contains(&escaped_path))
            {
                return Err("stored path forged a continuation log line".to_owned());
            }
            Ok(())
        });
    }

    #[cfg(feature = "libsql")]
    #[tokio::test]
    #[traced_test]
    async fn invalid_step_batch_ids_are_not_logged_at_warn() {
        let (db, _temp_dir) = crate::testing::test_db().await;
        let workspace = Arc::new(Workspace::new_with_db("invalid-step-ids-warn", db));
        let mut expected_warnings = Vec::new();
        for field in ["id", "thread_id"] {
            let marker = format!("OF1_STEP_{field}");
            // Include the test scope on the forged continuation so tracing-test
            // captures it too, rather than filtering away the injected line.
            let invalid =
                format!("{marker}\nFORGED invalid_step_batch_ids_are_not_logged_at_warn: {marker}");
            let thread_id = ThreadId::new();
            let step = Step::new(thread_id, 1);
            let expected_id = if field == "id" {
                format!("record_id=invalid (thread {})", thread_id.0)
            } else {
                format!("record_id={} (thread invalid)", step.id.0)
            };
            let path = step_path(thread_id);
            let mut raw = serde_json::json!([step]);
            raw[0][field] = serde_json::json!(invalid);
            workspace
                .write(&path, &raw.to_string())
                .await
                .expect("write corrupt step batch");
            expected_warnings.push((path, expected_id, marker));
        }

        let reloaded = HybridStore::new(Some(Arc::clone(&workspace)));
        reloaded
            .load_state_from_workspace()
            .await
            .expect("reload engine state");
        assert!(reloaded.steps.read().await.is_empty());

        logs_assert(|lines: &[&str]| {
            for (path, expected_id, marker) in &expected_warnings {
                assert_logged_at(
                    lines,
                    "WARN",
                    &[
                        "dropping thread step batch record: failed to parse",
                        path,
                        expected_id,
                    ],
                )?;
                assert_logged_at(
                    lines,
                    "DEBUG",
                    &["invalid stored record identifier", marker],
                )?;
                assert_no_log_carries_at_or_above(lines, marker, "WARN")?;
                if lines
                    .iter()
                    .any(|line| line.contains(marker) && !line_has_level(line, "DEBUG"))
                {
                    return Err(format!("stored id forged a non-debug log line: {marker}"));
                }
            }
            Ok(())
        });
    }

    #[cfg(feature = "libsql")]
    #[tokio::test]
    #[traced_test]
    async fn invalid_mission_id_is_not_logged_at_warn() {
        let (db, _temp_dir) = crate::testing::test_db().await;
        let workspace = Arc::new(Workspace::new_with_db("invalid-mission-id-warn", db));
        let store = HybridStore::new(Some(Arc::clone(&workspace)));
        let project = Project::new("test-user", "warn project", "test");
        let mission = Mission::new(
            project.id,
            "test-user",
            "invalid-id-mission",
            "should warn",
            lunarwing_engine::MissionCadence::Manual,
        );
        store.save_project(&project).await.expect("save project");
        let path = mission_path(
            &store.project_slug(project.id).await,
            &mission.name,
            mission.id,
        );
        let mut raw = serde_json::json!(mission);
        let marker = "OF1_MISSION_ID";
        raw["id"] = serde_json::json!(format!(
            "{marker}\nFORGED invalid_mission_id_is_not_logged_at_warn: {marker}"
        ));
        workspace
            .write(&path, &raw.to_string())
            .await
            .expect("write corrupt mission");

        let reloaded = HybridStore::new(Some(Arc::clone(&workspace)));
        reloaded
            .load_state_from_workspace()
            .await
            .expect("reload engine state");
        assert!(reloaded.missions.read().await.is_empty());

        logs_assert(|lines: &[&str]| {
            assert_logged_at(
                lines,
                "WARN",
                &[
                    "dropping mission: failed to parse",
                    &path,
                    "mission_id=invalid",
                ],
            )?;
            assert_logged_at(
                lines,
                "DEBUG",
                &["invalid stored record identifier", marker],
            )?;
            assert_no_log_carries_at_or_above(lines, marker, "WARN")?;
            if lines
                .iter()
                .any(|line| line.contains(marker) && !line_has_level(line, "DEBUG"))
            {
                return Err("stored mission id forged a non-debug log line".to_owned());
            }
            Ok(())
        });
    }

    #[cfg(feature = "libsql")]
    #[tokio::test]
    #[traced_test]
    async fn non_json_project_file_warns_instead_of_vanishing() {
        // Same class as the mission regression above, on the project load path:
        // a project.json that is not JSON at all is dropped, so the warning is
        // the only trace that the project ever existed.
        let (db, _temp_dir) = crate::testing::test_db().await;
        let workspace = Arc::new(Workspace::new_with_db("corrupt-project-warn", db));
        let store = HybridStore::new(Some(Arc::clone(&workspace)));
        let project = Project::new("test-user", "broken project", "test");
        store.save_project(&project).await.expect("save project");
        let path = project_path(&project.name, project.id);
        workspace
            .write(&path, "{ this is not json")
            .await
            .expect("corrupt project");

        let reloaded = HybridStore::new(Some(Arc::clone(&workspace)));
        reloaded
            .load_state_from_workspace()
            .await
            .expect("reload engine state");

        assert!(
            reloaded
                .load_project(project.id)
                .await
                .expect("load")
                .is_none(),
            "a project that failed to parse must not appear as loaded"
        );
        logs_assert(|lines: &[&str]| {
            assert_logged_at(
                lines,
                "WARN",
                &[
                    "dropping project record: failed to parse",
                    &path,
                    "error_kind=syntax",
                ],
            )?;
            assert_logged_at(
                lines,
                "WARN",
                &[
                    "engine boot: dropped project records after read, parse, or listing failures",
                    "dropped_records=1",
                ],
            )?;
            assert_no_log_carries_at_or_above(lines, "this is not json", "WARN")
        });
    }

    #[cfg(feature = "libsql")]
    #[tokio::test]
    #[traced_test]
    async fn unreadable_default_project_refuses_replacement() {
        let (db, _temp_dir) = crate::testing::test_db().await;
        let workspace = Arc::new(Workspace::new_with_db("unreadable-default", db));
        let project = Project::new("user", "default", "must not overwrite");
        let path = project_path(&project.name, project.id);
        workspace
            .write(&path, "{unreadable original")
            .await
            .unwrap();
        let store = HybridStore::new(Some(workspace.clone()));
        store.fail_workspace_reads.lock().await.insert(path.clone());
        store.load_state_from_workspace().await.unwrap();

        assert!(store.save_project(&project).await.is_err());
        assert!(store.load_project(project.id).await.unwrap().is_none());
        assert_eq!(
            workspace.read_primary(&path).await.unwrap().content,
            "{unreadable original"
        );
        logs_assert(|lines| {
            assert_logged_at(
                lines,
                "WARN",
                &[
                    "refusing default project replacement: preservation failed",
                    &path,
                    &project.id.to_string(),
                ],
            )?;
            assert_no_log_carries_at_or_above(lines, "unreadable original", "WARN")
        });
    }

    #[cfg(feature = "libsql")]
    #[tokio::test]
    #[traced_test]
    async fn default_project_skipped_by_transient_read_failure_is_preserved() {
        let (db, _temp_dir) = crate::testing::test_db().await;
        let workspace = Arc::new(Workspace::new_with_db("transient-default", db));
        let mut project = Project::new("user", "default", "original custom description");
        let path = project_path(&project.name, project.id);
        let original = serde_json::to_string_pretty(&project).unwrap();
        workspace.write(&path, &original).await.unwrap();
        let store = HybridStore::new(Some(workspace.clone()));
        store.fail_workspace_reads.lock().await.insert(path.clone());
        store.load_state_from_workspace().await.unwrap();
        assert!(store.load_project(project.id).await.unwrap().is_none());

        store.fail_workspace_reads.lock().await.clear();
        project.description = "re-created default".into();
        store.save_project(&project).await.unwrap();
        let backups: Vec<_> = workspace
            .list_all()
            .await
            .unwrap()
            .into_iter()
            .filter(|candidate| candidate.starts_with(&format!("backups/{path}.unloadable-")))
            .collect();
        assert_eq!(backups.len(), 1);
        assert_eq!(
            workspace.read_primary(&backups[0]).await.unwrap().content,
            original
        );
        assert_eq!(
            store
                .load_project(project.id)
                .await
                .unwrap()
                .unwrap()
                .description,
            project.description
        );
        logs_assert(|lines| {
            assert_logged_at(
                lines,
                "WARN",
                &[
                    "re-created default project; unloadable record preserved",
                    &path,
                    &backups[0],
                    &project.id.to_string(),
                ],
            )?;
            assert_no_log_carries_at_or_above(lines, "original custom description", "WARN")
        });
    }

    #[cfg(feature = "libsql")]
    #[tokio::test]
    #[traced_test]
    async fn duplicate_default_projects_warn_once_at_boot_and_pick_the_oldest() {
        // WI#321: two unlocked check-then-create windows can mint two "default"
        // projects for one user. Boot must say so once, and the shared picker
        // must return the oldest deterministically so routing/listings agree.
        let (db, _temp_dir) = crate::testing::test_db().await;
        let workspace = Arc::new(Workspace::new_with_db("duplicate-defaults", db));
        let store = HybridStore::new(Some(Arc::clone(&workspace)));
        let mut oldest = Project::new("test-user", "default", "first");
        oldest.created_at = chrono::Utc::now() - chrono::Duration::hours(1);
        let mut newest = Project::new("test-user", "default", "second");
        newest.created_at = chrono::Utc::now();
        // An older non-default project must never be mistaken for the default.
        let mut other = Project::new("test-user", "research", "not a default");
        other.created_at = chrono::Utc::now() - chrono::Duration::hours(2);
        store.save_project(&other).await.expect("save other");
        store.save_project(&oldest).await.expect("save oldest");
        store.save_project(&newest).await.expect("save newest");

        let reloaded = HybridStore::new(Some(Arc::clone(&workspace)));
        reloaded
            .load_state_from_workspace()
            .await
            .expect("reload engine state");

        // The picker runs on every message and every mission listing, so it
        // stays silent (NY-19). Calling it here means a second warning would
        // fail the exactly-one assertion below.
        let projects = reloaded.list_projects("test-user").await.expect("list");
        let defaults: Vec<&Project> = projects.iter().collect();
        for _ in 0..3 {
            let picked = canonical_default_project(&defaults).expect("a default");
            assert_eq!(
                picked.id, oldest.id,
                "the oldest default project must win, not a map-order pick"
            );
        }

        let oldest_id = oldest.id.0.to_string();
        let newest_id = newest.id.0.to_string();
        logs_assert(|lines: &[&str]| {
            // Exactly one duplicate line, not one per picker call (NY-19).
            assert_logged_count(
                lines,
                "WARN",
                "multiple \"default\" projects for one user",
                1,
            )?;
            assert_logged_at(
                lines,
                "WARN",
                &[
                    "multiple \"default\" projects for one user",
                    "count=2",
                    &oldest_id,
                    &newest_id,
                ],
            )
        });
    }

    #[test]
    fn knowledge_doc_frontmatter_round_trips_ownership() {
        // Goal #30 tracker item (c): ownership must survive a reload, or the
        // fix pattern database becomes invisible to list_shared_memory_docs
        // and gets re-seeded under a fresh DocId on every startup.
        let doc = MemoryDoc::new(
            ProjectId::new(),
            "__shared__",
            DocType::Note,
            "fix_pattern_database",
            "| a | b | c |",
        );
        let serialized = serialize_knowledge_doc(&doc);
        let restored = deserialize_knowledge_doc(&serialized).expect("round-trip parse");
        assert_eq!(restored.user_id, doc.user_id);
        assert_eq!(restored.project_id, doc.project_id);

        // Legacy docs without the owner/project fields keep the old defaults.
        let legacy = "---\n\
id: \"00000000-0000-0000-0000-000000000001\"\n\
doc_type: \"Note\"\n\
title: \"old doc\"\n\
---\n\nbody";
        let restored = deserialize_knowledge_doc(legacy).expect("legacy parse");
        assert_eq!(restored.user_id, "legacy");
        assert_eq!(restored.project_id, ProjectId(uuid::Uuid::nil()));
    }

    #[test]
    fn fix_pattern_doc_uses_stable_workspace_path() {
        let project = ProjectId::new();
        let doc = MemoryDoc::new(
            project,
            "__shared__",
            DocType::Note,
            FIX_PATTERN_TITLE,
            "seed",
        );
        let project8 = &project.0.to_string()[..8];
        assert_eq!(
            doc_workspace_path(&doc),
            format!("engine/orchestrator/fix-patterns--{project8}.md")
        );
        // Different DocIds within one project must not fork different files.
        let other = MemoryDoc::new(
            project,
            "__shared__",
            DocType::Note,
            FIX_PATTERN_TITLE,
            "seed",
        );
        assert_eq!(doc_workspace_path(&doc), doc_workspace_path(&other));
        // Distinct projects get distinct files (no cross-project overwrite).
        let foreign = MemoryDoc::new(
            ProjectId::new(),
            "__shared__",
            DocType::Note,
            FIX_PATTERN_TITLE,
            "seed",
        );
        assert_ne!(doc_workspace_path(&doc), doc_workspace_path(&foreign));
    }

    #[test]
    fn fix_pattern_candidate_requires_shared_identity_or_tag() {
        // MR !885 review: title alone must not mark a doc for consolidation —
        // an unrelated user document named fix_pattern_database would be
        // absorbed and its file deleted.
        let project = ProjectId::new();
        let user_doc = MemoryDoc::new(project, "alice", DocType::Note, FIX_PATTERN_TITLE, "mine");
        assert!(
            !is_fix_pattern_doc(&user_doc),
            "untagged user-owned doc must not be a consolidation candidate"
        );

        let shared = MemoryDoc::new(
            project,
            "__shared__",
            DocType::Note,
            FIX_PATTERN_TITLE,
            "seed",
        );
        assert!(is_fix_pattern_doc(&shared));

        let tagged = MemoryDoc::new(project, "alice", DocType::Note, FIX_PATTERN_TITLE, "mine")
            .with_tags(vec![FIX_PATTERN_TAG.to_string()]);
        assert!(is_fix_pattern_doc(&tagged));

        let legacy = MemoryDoc::new(
            ProjectId(uuid::Uuid::nil()),
            "legacy",
            DocType::Note,
            FIX_PATTERN_TITLE,
            "old",
        );
        assert!(is_fix_pattern_doc(&legacy));

        let unrelated = MemoryDoc::new(project, "alice", DocType::Note, "other title", "mine");
        assert!(!is_fix_pattern_doc(&unrelated));
    }

    #[tokio::test]
    async fn cleanup_revokes_valid_leases_for_terminal_threads() {
        let store = HybridStore::new(None);
        let mut thread = Thread::new(
            "finished work",
            lunarwing_engine::ThreadType::Foreground,
            ProjectId::new(),
            "test-user",
            lunarwing_engine::ThreadConfig::default(),
        );
        thread.state = ThreadState::Done;
        thread.completed_at = Some(chrono::Utc::now());
        store.save_thread(&thread).await.unwrap();

        let lease = CapabilityLease {
            id: LeaseId::new(),
            thread_id: thread.id,
            capability_name: "tools".into(),
            granted_actions: lunarwing_engine::GrantedActions::All,
            granted_at: chrono::Utc::now(),
            expires_at: None,
            max_uses: None,
            uses_remaining: None,
            revoked: false,
            revoked_reason: None,
        };
        store.save_lease(&lease).await.unwrap();
        assert_eq!(store.load_active_leases(thread.id).await.unwrap().len(), 1);

        let cleaned = store
            .cleanup_terminal_state(chrono::Duration::hours(1))
            .await;

        assert_eq!(
            cleaned, 1,
            "fresh thread stays cached; its lease is cleaned"
        );
        assert!(
            store
                .load_active_leases(thread.id)
                .await
                .unwrap()
                .is_empty()
        );
    }

    #[tokio::test]
    async fn cleanup_revokes_valid_leases_without_owner_threads() {
        let store = HybridStore::new(None);
        let missing_thread_id = ThreadId::new();
        let lease = CapabilityLease {
            id: LeaseId::new(),
            thread_id: missing_thread_id,
            capability_name: "tools".into(),
            granted_actions: lunarwing_engine::GrantedActions::All,
            granted_at: chrono::Utc::now(),
            expires_at: None,
            max_uses: None,
            uses_remaining: None,
            revoked: false,
            revoked_reason: None,
        };
        store.save_lease(&lease).await.unwrap();

        let cleaned = store
            .cleanup_terminal_state(chrono::Duration::hours(1))
            .await;

        assert_eq!(cleaned, 1);
        assert!(
            store
                .load_active_leases(missing_thread_id)
                .await
                .unwrap()
                .is_empty()
        );
    }

    #[tokio::test]
    async fn cleanup_revokes_live_thread_leases_missing_from_thread_record() {
        let store = HybridStore::new(None);
        let mut thread = Thread::new(
            "waiting work",
            lunarwing_engine::ThreadType::Foreground,
            ProjectId::new(),
            "test-user",
            lunarwing_engine::ThreadConfig::default(),
        );
        thread.state = ThreadState::Waiting;
        store.save_thread(&thread).await.unwrap();
        let lease = CapabilityLease {
            id: LeaseId::new(),
            thread_id: thread.id,
            capability_name: "tools".into(),
            granted_actions: lunarwing_engine::GrantedActions::All,
            granted_at: chrono::Utc::now(),
            expires_at: None,
            max_uses: None,
            uses_remaining: None,
            revoked: false,
            revoked_reason: None,
        };
        store.save_lease(&lease).await.unwrap();

        let cleaned = store
            .cleanup_terminal_state(chrono::Duration::hours(1))
            .await;

        assert_eq!(cleaned, 1);
        assert!(
            store
                .load_active_leases(thread.id)
                .await
                .unwrap()
                .is_empty()
        );
    }

    #[cfg(feature = "libsql")]
    #[tokio::test]
    async fn terminal_lease_cleanup_survives_workspace_reload() {
        use crate::db::Database;
        use crate::db::libsql::LibSqlBackend;

        let temp_dir = tempfile::tempdir().expect("tempdir");
        let backend = LibSqlBackend::new_local(&temp_dir.path().join("lease-cleanup.db"))
            .await
            .expect("libsql backend");
        backend.run_migrations().await.expect("migrations");
        let workspace = Arc::new(Workspace::new_with_db(
            "lease-cleanup-test",
            Arc::new(backend) as Arc<dyn Database>,
        ));
        let store = HybridStore::new(Some(Arc::clone(&workspace)));
        let mut thread = Thread::new(
            "finished work",
            lunarwing_engine::ThreadType::Foreground,
            ProjectId::new(),
            "test-user",
            lunarwing_engine::ThreadConfig::default(),
        );
        thread.state = ThreadState::Done;
        thread.completed_at = Some(chrono::Utc::now());
        let lease = CapabilityLease {
            id: LeaseId::new(),
            thread_id: thread.id,
            capability_name: "tools".into(),
            granted_actions: lunarwing_engine::GrantedActions::All,
            granted_at: chrono::Utc::now(),
            expires_at: None,
            max_uses: None,
            uses_remaining: None,
            revoked: false,
            revoked_reason: None,
        };
        thread.capability_leases.push(lease.id);
        store.save_thread(&thread).await.unwrap();
        store.save_lease(&lease).await.unwrap();

        store
            .cleanup_terminal_state(chrono::Duration::hours(1))
            .await;

        let reloaded = HybridStore::new(Some(workspace));
        reloaded.load_state_from_workspace().await.unwrap();
        assert!(
            reloaded
                .load_active_leases(thread.id)
                .await
                .unwrap()
                .is_empty()
        );
        let reloaded_lease = reloaded
            .leases
            .read()
            .await
            .get(&lease.id)
            .cloned()
            .expect("revoked lease should remain as audit history");
        assert!(reloaded_lease.revoked);
        assert_eq!(
            reloaded_lease.revoked_reason.as_deref(),
            Some("owning thread reached terminal state")
        );
    }

    /// WI#502: `save_thread` is keyed by thread id, so it must refuse to
    /// replace a record owned by a different user. This is the durable half of
    /// the "forged gateway thread_id" boundary — even if some future caller
    /// bypassed the engine-entry check, the store cannot clobber the victim.
    #[cfg(feature = "libsql")]
    #[tokio::test]
    async fn save_thread_refuses_to_overwrite_another_users_thread() {
        use lunarwing_engine::types::thread::{ThreadConfig, ThreadType};

        let (db, _temp_dir) = crate::testing::test_db().await;
        let store = HybridStore::new(Some(Arc::new(Workspace::new_with_db(
            "thread-owner-guard",
            db,
        ))));

        let mut victim = Thread::new(
            "victim goal",
            ThreadType::Foreground,
            ProjectId::new(),
            "victim",
            ThreadConfig::default(),
        );
        victim.state = ThreadState::Done;
        victim.add_message(lunarwing_engine::ThreadMessage::user("victim secret"));
        store
            .save_thread(&victim)
            .await
            .expect("seed victim thread");

        let mut forged = Thread::new(
            "attacker goal",
            ThreadType::Foreground,
            victim.project_id,
            "attacker",
            ThreadConfig::default(),
        );
        forged.id = victim.id;
        forged.add_message(lunarwing_engine::ThreadMessage::user("attacker content"));

        let error = store
            .save_thread(&forged)
            .await
            .expect_err("a foreign-owner overwrite must be refused");
        assert!(
            matches!(error, EngineError::AccessDenied { .. }),
            "expected AccessDenied, got {error:?}"
        );

        let persisted = store
            .load_thread(victim.id)
            .await
            .expect("load victim thread")
            .expect("victim thread still present");
        assert_eq!(persisted.user_id, "victim");
        assert_eq!(persisted.goal, "victim goal");
        assert_eq!(
            persisted.messages.last().map(|m| m.content.as_str()),
            Some("victim secret"),
            "the victim's messages must not be replaced"
        );

        // The same user may still rewrite their own record (the gateway reuses
        // one UI thread id across turns).
        let mut rewritten = persisted.clone();
        rewritten.state = ThreadState::Running;
        store
            .save_thread(&rewritten)
            .await
            .expect("a same-owner rewrite is allowed");
    }

    /// Pre-multi-tenancy records carry the serde default owner until
    /// `migrate_legacy_user_ids` stamps the real one, so that rewrite must
    /// still pass the ownership guard.
    #[cfg(feature = "libsql")]
    #[tokio::test]
    async fn save_thread_allows_stamping_the_legacy_owner() {
        use lunarwing_engine::types::thread::{ThreadConfig, ThreadType};

        let (db, _temp_dir) = crate::testing::test_db().await;
        let store = HybridStore::new(Some(Arc::new(Workspace::new_with_db("thread-legacy", db))));

        let mut legacy = Thread::new(
            "old goal",
            ThreadType::Foreground,
            ProjectId::new(),
            LEGACY_THREAD_OWNER,
            ThreadConfig::default(),
        );
        legacy.state = ThreadState::Done;
        store
            .save_thread(&legacy)
            .await
            .expect("seed legacy thread");

        legacy.user_id = "alice".to_string();
        store
            .save_thread(&legacy)
            .await
            .expect("the legacy sentinel may be stamped with the real owner");
        assert_eq!(
            store.load_thread(legacy.id).await.unwrap().unwrap().user_id,
            "alice"
        );
    }

    #[cfg(feature = "libsql")]
    #[tokio::test]
    async fn cleanup_terminal_state_evicts_orphaned_leases_and_retains_files() {
        use crate::db::Database;
        use crate::db::libsql::LibSqlBackend;
        use lunarwing_engine::types::capability::GrantedActions;
        use lunarwing_engine::types::thread::{ThreadConfig, ThreadType};

        let temp_dir = tempfile::tempdir().expect("tempdir");
        let backend = LibSqlBackend::new_local(&temp_dir.path().join("lease-sweep.db"))
            .await
            .expect("libsql backend");
        backend.run_migrations().await.expect("migrations");
        let workspace = Arc::new(Workspace::new_with_db(
            "lease-sweep-test",
            Arc::new(backend) as Arc<dyn Database>,
        ));
        let store = HybridStore::new(Some(Arc::clone(&workspace)));

        let make_lease = |thread_id: ThreadId| CapabilityLease {
            id: LeaseId::new(),
            thread_id,
            capability_name: "test".into(),
            granted_actions: GrantedActions::All,
            granted_at: chrono::Utc::now(),
            expires_at: None,
            max_uses: None,
            uses_remaining: None,
            revoked: false,
            revoked_reason: None,
        };

        // A live (running) thread, a terminal (done) thread, and a lease whose
        // thread no longer exists at all.
        let mut live_thread = Thread::new(
            "live",
            ThreadType::Foreground,
            ProjectId::new(),
            "test-user",
            ThreadConfig::default(),
        );
        live_thread.state = ThreadState::Running;
        let mut dead_thread = Thread::new(
            "dead",
            ThreadType::Foreground,
            ProjectId::new(),
            "test-user",
            ThreadConfig::default(),
        );
        dead_thread.state = ThreadState::Done;

        let live_lease = make_lease(live_thread.id);
        let dead_lease = make_lease(dead_thread.id);
        let missing_lease = make_lease(ThreadId::new());

        // Real spawns record granted lease IDs on the owning thread. A lease its
        // thread does not reference is itself treated as orphaned, so the
        // fixture must mirror that or the live case is indistinguishable.
        live_thread.capability_leases.push(live_lease.id);
        dead_thread.capability_leases.push(dead_lease.id);
        store.save_thread(&live_thread).await.expect("save live");
        store.save_thread(&dead_thread).await.expect("save dead");

        for lease in [&live_lease, &dead_lease, &missing_lease] {
            store.save_lease(lease).await.expect("save lease");
        }
        assert!(
            workspace.read(&lease_path(dead_lease.id)).await.is_ok(),
            "lease file persisted before sweep"
        );

        let cleaned = store.cleanup_terminal_state(chrono::Duration::zero()).await;

        // Orphaned leases (terminal or missing thread) are evicted from memory;
        // the live thread's lease survives.
        assert!(cleaned >= 3, "expected terminal thread + 2 orphaned leases");
        assert_eq!(
            store
                .load_active_leases(live_thread.id)
                .await
                .unwrap()
                .len(),
            1,
            "live thread keeps its lease"
        );
        assert!(
            store
                .load_active_leases(dead_thread.id)
                .await
                .unwrap()
                .is_empty(),
            "terminal thread's lease evicted"
        );

        // Files are retained as audit history, but durably marked revoked so a
        // restart reloads them as revoked rather than counting them active.
        for (lease_id, label) in [
            (dead_lease.id, "terminal-thread lease"),
            (missing_lease.id, "missing-thread lease"),
        ] {
            let doc = workspace
                .read(&lease_path(lease_id))
                .await
                .unwrap_or_else(|_| panic!("{label} file retained"));
            let persisted: CapabilityLease =
                serde_json::from_str(&doc.content).expect("lease deserializes");
            assert!(persisted.revoked, "{label} persisted as revoked");
        }

        let live_doc = workspace
            .read(&lease_path(live_lease.id))
            .await
            .expect("live lease file preserved");
        let persisted_live: CapabilityLease =
            serde_json::from_str(&live_doc.content).expect("lease deserializes");
        assert!(
            !persisted_live.revoked,
            "live thread's lease must not be revoked"
        );
    }

    #[cfg(feature = "libsql")]
    #[tokio::test]
    async fn renamed_then_deleted_mission_does_not_reload_from_workspace() {
        use crate::db::Database;
        use crate::db::libsql::LibSqlBackend;

        let temp_dir = tempfile::tempdir().expect("tempdir");
        let backend = LibSqlBackend::new_local(&temp_dir.path().join("mission-delete.db"))
            .await
            .expect("libsql backend");
        backend.run_migrations().await.expect("migrations");
        let workspace = Arc::new(Workspace::new_with_db(
            "mission-delete-test",
            Arc::new(backend) as Arc<dyn Database>,
        ));
        let store = HybridStore::new(Some(Arc::clone(&workspace)));
        let project = Project::new("test-user", "delete project", "test");
        let mut mission = Mission::new(
            project.id,
            "test-user",
            "delete me",
            "test deletion",
            lunarwing_engine::MissionCadence::Manual,
        );
        store.save_project(&project).await.expect("save project");
        store.save_mission(&mission).await.expect("save mission");
        let stale_mission = mission.clone();
        let original_path = mission_path(
            &store.project_slug(project.id).await,
            &mission.name,
            mission.id,
        );
        assert!(
            workspace
                .exists(&mission_path(
                    &store.project_slug(project.id).await,
                    &mission.name,
                    mission.id,
                ))
                .await
                .expect("mission existence")
        );

        mission.name = "renamed mission".into();
        mission.updated_at = chrono::Utc::now() + chrono::Duration::seconds(1);
        store.save_mission(&mission).await.expect("rename mission");
        assert!(
            !workspace
                .exists(&original_path)
                .await
                .expect("old path existence")
        );

        // Simulate legacy duplicate left by an older rename implementation.
        workspace
            .write(
                &original_path,
                &serde_json::to_string_pretty(&stale_mission).unwrap(),
            )
            .await
            .expect("write stale duplicate");
        let reloaded = HybridStore::new(Some(Arc::clone(&workspace)));
        reloaded.load_state_from_workspace().await.unwrap();
        assert_eq!(
            reloaded
                .load_mission(mission.id)
                .await
                .unwrap()
                .unwrap()
                .name,
            "renamed mission"
        );

        reloaded
            .delete_mission(mission.id)
            .await
            .expect("delete mission");

        let final_reload = HybridStore::new(Some(workspace));
        final_reload.load_state_from_workspace().await.unwrap();
        assert!(
            final_reload
                .load_mission(mission.id)
                .await
                .unwrap()
                .is_none()
        );
    }

    #[cfg(feature = "libsql")]
    #[tokio::test]
    async fn global_mission_listings_see_missions_whose_project_file_is_missing() {
        use lunarwing_engine::MissionStatus;

        // WI#243 recurrence: a mission whose project.json never loads must
        // still be enumerable by the global listings the mission manager
        // bootstraps from — otherwise it never receives daily-budget
        // rollover or dispatch and threads_today_date pins forever.
        let (db, _temp_dir) = crate::testing::test_db().await;
        let workspace = Arc::new(Workspace::new_with_db("mission-global-list-test", db));
        let store = HybridStore::new(Some(Arc::clone(&workspace)));

        let project = Project::new("test-user", "orphan host", "test");
        let mut active_mission = Mission::new(
            project.id,
            "test-user",
            "orphan active",
            "still needs rollover",
            lunarwing_engine::MissionCadence::Manual,
        );
        active_mission.threads_today_date =
            Some(chrono::NaiveDate::from_ymd_opt(2026, 7, 29).expect("static date"));
        let mut paused_mission = Mission::new(
            project.id,
            "test-user",
            "orphan paused",
            "not dispatched",
            lunarwing_engine::MissionCadence::Manual,
        );
        paused_mission.status = MissionStatus::Paused;

        // Persist both missions, but never the project — its project.json is
        // absent, exactly like a tenant whose project record failed to load.
        store
            .save_mission(&active_mission)
            .await
            .expect("save active mission");
        store
            .save_mission(&paused_mission)
            .await
            .expect("save paused mission");
        assert!(
            store.load_project(project.id).await.unwrap().is_none(),
            "fixture requires the project record to be absent"
        );

        let reloaded = HybridStore::new(Some(workspace));
        reloaded.load_state_from_workspace().await.unwrap();

        let global = reloaded
            .list_all_missions_global()
            .await
            .expect("list all missions globally");
        assert!(
            global.iter().any(|m| m.id == active_mission.id),
            "active mission with missing project must appear in the global listing"
        );
        assert!(
            global.iter().any(|m| m.id == paused_mission.id),
            "paused mission with missing project must appear in the global listing"
        );

        let active_global = reloaded
            .list_all_active_missions_global()
            .await
            .expect("list all active missions globally");
        assert!(
            active_global
                .iter()
                .any(|m| m.id == active_mission.id && m.status == MissionStatus::Active),
            "active mission with missing project must be bootstrappable"
        );
        assert!(
            !active_global.iter().any(|m| m.id == paused_mission.id),
            "paused mission must not be reported active"
        );
    }

    #[cfg(feature = "libsql")]
    #[tokio::test]
    async fn global_thread_listing_sees_threads_whose_project_file_is_missing() {
        // WI#301: a thread whose project.json never loads must still be
        // enumerable by the boot-time recovery sweep — otherwise a
        // non-owner project's in-flight thread is a permanent `Running`
        // zombie that no restart ever reconciles.
        let (db, _temp_dir) = crate::testing::test_db().await;
        let workspace = Arc::new(Workspace::new_with_db("thread-global-list-test", db));
        let store = HybridStore::new(Some(Arc::clone(&workspace)));

        let project = Project::new("test-user", "orphan host", "test");
        let thread = Thread::new(
            "interrupted mid-run",
            lunarwing_engine::ThreadType::Mission,
            project.id,
            "test-user",
            lunarwing_engine::ThreadConfig::default(),
        );

        // Persist the thread, but never the project — its project.json is
        // absent, exactly like a tenant whose project record failed to load.
        store.save_thread(&thread).await.expect("save thread");
        assert!(
            store.load_project(project.id).await.unwrap().is_none(),
            "fixture requires the project record to be absent"
        );

        let reloaded = HybridStore::new(Some(workspace));
        reloaded.load_state_from_workspace().await.unwrap();

        let global = reloaded
            .list_all_threads_global()
            .await
            .expect("list all threads globally");
        assert!(
            global.iter().any(|t| t.id == thread.id),
            "thread with missing project must appear in the global listing"
        );
    }

    #[cfg(feature = "libsql")]
    #[tokio::test]
    async fn stale_cleanup_failure_keeps_authoritative_mission_consistent() {
        use crate::db::Database;
        use crate::db::libsql::LibSqlBackend;

        let temp_dir = tempfile::tempdir().expect("tempdir");
        let backend = Arc::new(
            LibSqlBackend::new_local(&temp_dir.path().join("mission-cleanup.db"))
                .await
                .expect("libsql backend"),
        );
        backend.run_migrations().await.expect("migrations");
        let workspace = Arc::new(Workspace::new_with_db(
            "mission-cleanup-test",
            Arc::clone(&backend) as Arc<dyn Database>,
        ));
        let store = HybridStore::new(Some(Arc::clone(&workspace)));
        let project = Project::new("test-user", "cleanup project", "test");
        let mut mission = Mission::new(
            project.id,
            "test-user",
            "old name",
            "preserve authoritative state",
            lunarwing_engine::MissionCadence::Manual,
        );
        store.save_project(&project).await.unwrap();
        store.save_mission(&mission).await.unwrap();
        let project_slug = store.project_slug(project.id).await;
        let stale_path = mission_path(&project_slug, &mission.name, mission.id);
        let connection = backend.connect().await.unwrap();
        let trigger_sql = format!(
            "CREATE TRIGGER fail_mission_stale_delete \
             BEFORE DELETE ON memory_documents \
             WHEN OLD.path = '{}' \
             BEGIN SELECT RAISE(FAIL, 'injected stale delete failure'); END",
            stale_path
        );
        connection.execute(&trigger_sql, ()).await.unwrap();

        mission.name = "new name".into();
        mission.updated_at = chrono::Utc::now() + chrono::Duration::seconds(1);
        store.save_mission(&mission).await.unwrap();
        let current_path = mission_path(&project_slug, &mission.name, mission.id);
        assert!(workspace.exists(&stale_path).await.unwrap());
        assert!(workspace.exists(&current_path).await.unwrap());
        assert_eq!(
            store.load_mission(mission.id).await.unwrap().unwrap().name,
            "new name"
        );

        let reloaded = HybridStore::new(Some(Arc::clone(&workspace)));
        reloaded.load_state_from_workspace().await.unwrap();
        assert_eq!(
            reloaded
                .load_mission(mission.id)
                .await
                .unwrap()
                .unwrap()
                .name,
            "new name"
        );
        assert!(reloaded.delete_mission(mission.id).await.is_err());
        assert!(workspace.exists(&current_path).await.unwrap());
        assert_eq!(
            reloaded
                .load_mission(mission.id)
                .await
                .unwrap()
                .unwrap()
                .name,
            "new name"
        );

        connection
            .execute("DROP TRIGGER fail_mission_stale_delete", ())
            .await
            .unwrap();
        reloaded.delete_mission(mission.id).await.unwrap();
        let final_reload = HybridStore::new(Some(workspace));
        final_reload.load_state_from_workspace().await.unwrap();
        assert!(
            final_reload
                .load_mission(mission.id)
                .await
                .unwrap()
                .is_none()
        );
    }

    #[cfg(feature = "libsql")]
    #[tokio::test]
    async fn mission_write_failure_does_not_commit_create_or_secret_rotation() {
        use crate::db::Database;
        use crate::db::libsql::LibSqlBackend;

        let temp_dir = tempfile::tempdir().expect("tempdir");
        let backend = Arc::new(
            LibSqlBackend::new_local(&temp_dir.path().join("mission-write.db"))
                .await
                .expect("libsql backend"),
        );
        backend.run_migrations().await.expect("migrations");
        let workspace = Arc::new(Workspace::new_with_db(
            "mission-write-test",
            Arc::clone(&backend) as Arc<dyn Database>,
        ));
        let secrets_store: Arc<dyn SecretsStore + Send + Sync> =
            Arc::new(crate::testing::credentials::test_secrets_store());
        let store = HybridStore::new_with_secrets_store(
            Some(Arc::clone(&workspace)),
            Some(Arc::clone(&secrets_store)),
        );
        let project = Project::new("test-user", "write project", "test");
        let mission = Mission::new(
            project.id,
            "test-user",
            "secure hook",
            "test rotation",
            lunarwing_engine::MissionCadence::Webhook {
                path: "secure".into(),
                secret: Some("old-secret".into()),
            },
        );
        store.save_project(&project).await.expect("save project");
        store.save_mission(&mission).await.expect("save mission");
        let mission_file = mission_path(
            &store.project_slug(project.id).await,
            &mission.name,
            mission.id,
        );
        let persisted = workspace.read(&mission_file).await.unwrap().content;
        assert!(!persisted.contains("old-secret"));
        assert!(!persisted.contains("\"secret\""));
        assert!(persisted.contains("\"secret_ref\""));
        assert_eq!(secrets_store.list("test-user").await.unwrap().len(), 1);

        let connection = backend.connect().await.expect("connection");
        connection
            .execute(
                "ALTER TABLE memory_documents RENAME TO unavailable_memory_documents",
                (),
            )
            .await
            .expect("disable workspace writes");

        let failed_create = Mission::new(
            project.id,
            "test-user",
            "must not appear",
            "failed create",
            lunarwing_engine::MissionCadence::Manual,
        );
        assert!(store.save_mission(&failed_create).await.is_err());
        assert!(
            store
                .load_mission(failed_create.id)
                .await
                .unwrap()
                .is_none()
        );

        let mut rotated = mission.clone();
        rotated.cadence = lunarwing_engine::MissionCadence::Webhook {
            path: "secure".into(),
            secret: Some("new-secret".into()),
        };
        rotated.updated_at = chrono::Utc::now() + chrono::Duration::seconds(1);
        assert!(store.save_mission(&rotated).await.is_err());
        let stored = store.load_mission(mission.id).await.unwrap().unwrap();
        assert!(matches!(
            stored.cadence,
            lunarwing_engine::MissionCadence::Webhook { path, secret }
                if path == "secure" && secret.as_deref() == Some("old-secret")
        ));
        assert_eq!(secrets_store.list("test-user").await.unwrap().len(), 1);

        connection
            .execute(
                "ALTER TABLE unavailable_memory_documents RENAME TO memory_documents",
                (),
            )
            .await
            .expect("restore workspace writes");
        let reloaded =
            HybridStore::new_with_secrets_store(Some(workspace), Some(Arc::clone(&secrets_store)));
        reloaded.load_state_from_workspace().await.unwrap();
        let stored = reloaded.load_mission(mission.id).await.unwrap().unwrap();
        assert!(matches!(
            stored.cadence,
            lunarwing_engine::MissionCadence::Webhook { path, secret }
                if path == "secure" && secret.as_deref() == Some("old-secret")
        ));
    }

    #[cfg(feature = "libsql")]
    #[tokio::test]
    async fn legacy_plaintext_webhook_secret_is_migrated_and_scrubbed() {
        use crate::db::Database;
        use crate::db::libsql::LibSqlBackend;

        let temp_dir = tempfile::tempdir().expect("tempdir");
        let backend = LibSqlBackend::new_local(&temp_dir.path().join("mission-migrate.db"))
            .await
            .expect("libsql backend");
        backend.run_migrations().await.expect("migrations");
        let workspace = Arc::new(Workspace::new_with_db(
            "mission-migrate-test",
            Arc::new(backend) as Arc<dyn Database>,
        ));
        let secrets_store: Arc<dyn SecretsStore + Send + Sync> =
            Arc::new(crate::testing::credentials::test_secrets_store());
        let seed = HybridStore::new(Some(Arc::clone(&workspace)));
        let project = Project::new("test-user", "migration project", "test");
        seed.save_project(&project).await.unwrap();
        let mission = Mission::new(
            project.id,
            "test-user",
            "legacy hook",
            "migrate secret",
            lunarwing_engine::MissionCadence::Webhook {
                path: "legacy".into(),
                secret: Some("legacyplaintextsecret".into()),
            },
        );
        let path = mission_path(
            &seed.project_slug(project.id).await,
            &mission.name,
            mission.id,
        );
        let mut legacy = serde_json::to_value(&mission).unwrap();
        legacy
            .pointer_mut("/cadence/Webhook")
            .and_then(serde_json::Value::as_object_mut)
            .unwrap()
            .insert(
                "secret".into(),
                serde_json::Value::String("legacyplaintextsecret".into()),
            );
        workspace
            .write(&path, &serde_json::to_string_pretty(&legacy).unwrap())
            .await
            .unwrap();

        let reloaded = HybridStore::new_with_secrets_store(
            Some(Arc::clone(&workspace)),
            Some(Arc::clone(&secrets_store)),
        );
        reloaded.load_state_from_workspace().await.unwrap();

        let persisted = workspace.read(&path).await.unwrap().content;
        assert!(!persisted.contains("legacyplaintextsecret"));
        assert!(!persisted.contains("\"secret\""));
        assert!(persisted.contains("\"secret_ref\""));
        assert_eq!(secrets_store.list("test-user").await.unwrap().len(), 1);
        let restored = reloaded.load_mission(mission.id).await.unwrap().unwrap();
        assert!(matches!(
            restored.cadence,
            lunarwing_engine::MissionCadence::Webhook { secret, .. }
                if secret.as_deref() == Some("legacyplaintextsecret")
        ));
        assert!(
            workspace
                .search("legacyplaintextsecret", 10)
                .await
                .unwrap()
                .is_empty()
        );
    }

    #[cfg(feature = "libsql")]
    #[tokio::test]
    async fn missing_webhook_secret_skips_only_affected_mission() {
        use crate::db::Database;
        use crate::db::libsql::LibSqlBackend;

        let temp_dir = tempfile::tempdir().expect("tempdir");
        let backend = LibSqlBackend::new_local(&temp_dir.path().join("mission-missing-secret.db"))
            .await
            .expect("libsql backend");
        backend.run_migrations().await.expect("migrations");
        let workspace = Arc::new(Workspace::new_with_db(
            "mission-missing-secret-test",
            Arc::new(backend) as Arc<dyn Database>,
        ));
        let seed = HybridStore::new(Some(Arc::clone(&workspace)));
        let project = Project::new("test-user", "secret recovery project", "test");
        seed.save_project(&project).await.unwrap();

        let healthy = Mission::new(
            project.id,
            "test-user",
            "healthy mission",
            "keep running",
            lunarwing_engine::MissionCadence::Manual,
        );
        seed.save_mission(&healthy).await.unwrap();

        let broken = Mission::new(
            project.id,
            "test-user",
            "broken webhook",
            "must fail closed",
            lunarwing_engine::MissionCadence::Webhook {
                path: "broken".into(),
                secret: None,
            },
        );
        let broken_path = mission_path(
            &seed.project_slug(project.id).await,
            &broken.name,
            broken.id,
        );
        let mut broken_json = serde_json::to_value(&broken).unwrap();
        broken_json
            .pointer_mut("/cadence/Webhook")
            .and_then(serde_json::Value::as_object_mut)
            .unwrap()
            .insert(
                "secret_ref".into(),
                serde_json::Value::String(format!(
                    "{}{}",
                    HybridStore::mission_secret_prefix(broken.id),
                    Uuid::new_v4().simple()
                )),
            );
        workspace
            .write(
                &broken_path,
                &serde_json::to_string_pretty(&broken_json).unwrap(),
            )
            .await
            .unwrap();

        let mut stale = broken.clone();
        stale.name = "stale fallback".into();
        stale.cadence = lunarwing_engine::MissionCadence::Webhook {
            path: "stale".into(),
            secret: Some("staleplaintextsecret".into()),
        };
        stale.updated_at = broken.updated_at - chrono::Duration::seconds(1);
        let stale_path = mission_path(&seed.project_slug(project.id).await, &stale.name, stale.id);
        let mut stale_json = serde_json::to_value(&stale).unwrap();
        stale_json
            .pointer_mut("/cadence/Webhook")
            .and_then(serde_json::Value::as_object_mut)
            .unwrap()
            .insert(
                "secret".into(),
                serde_json::Value::String("staleplaintextsecret".into()),
            );
        workspace
            .write(
                &stale_path,
                &serde_json::to_string_pretty(&stale_json).unwrap(),
            )
            .await
            .unwrap();

        let reloaded = HybridStore::new_with_secrets_store(
            Some(Arc::clone(&workspace)),
            Some(Arc::new(crate::testing::credentials::test_secrets_store())),
        );
        reloaded.load_state_from_workspace().await.unwrap();

        assert!(reloaded.load_mission(healthy.id).await.unwrap().is_some());
        assert!(reloaded.load_mission(broken.id).await.unwrap().is_none());
        assert!(!workspace.exists(&stale_path).await.unwrap());
        assert!(
            workspace
                .search("staleplaintextsecret", 10)
                .await
                .unwrap()
                .is_empty()
        );
    }

    #[cfg(feature = "libsql")]
    #[tokio::test]
    async fn mission_loader_ignores_additional_read_scopes() {
        use crate::db::Database;
        use crate::db::libsql::LibSqlBackend;

        let temp_dir = tempfile::tempdir().expect("tempdir");
        let backend = Arc::new(
            LibSqlBackend::new_local(&temp_dir.path().join("mission-scope.db"))
                .await
                .expect("libsql backend"),
        );
        backend.run_migrations().await.expect("migrations");
        let database: Arc<dyn Database> = backend;

        let secondary_workspace = Arc::new(Workspace::new_with_db(
            "secondary-user",
            Arc::clone(&database),
        ));
        let secondary_store = HybridStore::new(Some(secondary_workspace));
        let project = Project::new("secondary-user", "secondary project", "test");
        let mission = Mission::new(
            project.id,
            "secondary-user",
            "secondary mission",
            "must stay isolated",
            lunarwing_engine::MissionCadence::Manual,
        );
        secondary_store.save_project(&project).await.unwrap();
        secondary_store.save_mission(&mission).await.unwrap();

        let primary_workspace = Arc::new(
            Workspace::new_with_db("primary-user", database)
                .with_additional_read_scopes(vec!["secondary-user".into()]),
        );
        let primary_store = HybridStore::new(Some(primary_workspace));
        primary_store.load_state_from_workspace().await.unwrap();

        assert!(
            primary_store
                .load_mission(mission.id)
                .await
                .unwrap()
                .is_none()
        );
    }

    #[cfg(feature = "libsql")]
    #[tokio::test]
    async fn fix_pattern_doc_survives_reload_without_reseed_duplicates() {
        use lunarwing_engine::types::shared_owner_id;

        // Goal #30 tracker item (c): three distinct fix_pattern_database
        // duplicates were observed accumulating on a live tenant. The shared
        // doc must round-trip ownership so a reload still finds it, and the
        // workspace path must be stable across saves.
        let (db, _temp_dir) = crate::testing::test_db().await;
        let workspace = Arc::new(Workspace::new_with_db("fix-patterns-test", db));
        let store = HybridStore::new(Some(Arc::clone(&workspace)));
        let project_id = ProjectId::new();

        let mut doc = MemoryDoc::new(
            project_id,
            shared_owner_id(),
            DocType::Note,
            FIX_PATTERN_TITLE,
            "| Trace pattern | Fix strategy | Location pattern |\n|---|---|---|\n| Tool X not found | alias | overlay |",
        );
        let original_id = doc.id;
        store.save_memory_doc(&doc).await.unwrap();

        // Update in place with a new row — same DocId, same path.
        doc.content
            .push_str("\n| NameError: x | prompt hint | overlay |");
        doc.updated_at = chrono::Utc::now();
        store.save_memory_doc(&doc).await.unwrap();

        let reloaded = HybridStore::new(Some(Arc::clone(&workspace)));
        reloaded.load_state_from_workspace().await.unwrap();
        let shared = reloaded.list_shared_memory_docs(project_id).await.unwrap();
        let found = shared
            .iter()
            .filter(|d| d.title == FIX_PATTERN_TITLE)
            .collect::<Vec<_>>();
        assert_eq!(
            found.len(),
            1,
            "reload must find exactly one fix pattern doc (got {found_len})",
            found_len = found.len()
        );
        assert_eq!(found[0].id, original_id, "same DocId must round-trip");
        assert!(found[0].content.contains("NameError"));
        assert_eq!(found[0].user_id, shared_owner_id());

        // A second reload after the first must still be exactly one doc.
        let reloaded_again = HybridStore::new(Some(workspace));
        reloaded_again.load_state_from_workspace().await.unwrap();
        let count = reloaded_again
            .list_shared_memory_docs(project_id)
            .await
            .unwrap()
            .iter()
            .filter(|d| d.title == FIX_PATTERN_TITLE)
            .count();
        assert_eq!(
            count, 1,
            "no re-seed duplicates may accumulate across reloads"
        );
    }

    #[tokio::test]
    async fn model_metadata_cannot_select_internal_memory_write_authority() {
        let store = HybridStore::new(None);
        let pid = ProjectId::new();
        for (title, tag) in [
            (PREAMBLE_OVERLAY_TITLE, "prompt_overlay"),
            (ORCHESTRATOR_MAIN_TITLE, ORCHESTRATOR_CODE_TAG),
            (ORCHESTRATOR_FAILURES_TITLE, "orchestrator_meta"),
            ("renamed overlay", "prompt_overlay"),
        ] {
            let mut doc = MemoryDoc::new(
                pid,
                shared_owner_id(),
                DocType::Note,
                title,
                "FORGED_CANARY",
            )
            .with_tags(vec![tag.into()]);
            doc.metadata = serde_json::json!({"source": "compiled_in", "version": 0});
            assert!(matches!(
                store.save_model_memory_doc(&doc, false).await,
                Err(EngineError::AccessDenied { .. })
            ));
            assert!(store.load_memory_doc(doc.id).await.unwrap().is_none());
            assert!(!store.doc_paths.read().await.contains_key(&doc.id));
        }

        let seed = MemoryDoc::new(
            pid,
            shared_owner_id(),
            DocType::Note,
            ORCHESTRATOR_MAIN_TITLE,
            lunarwing_engine::executor::orchestrator::load_orchestrator(None, pid, false)
                .await
                .0,
        )
        .with_tags(vec![ORCHESTRATOR_CODE_TAG.into()]);
        store.save_internal_memory_doc(&seed).await.unwrap();
        assert_eq!(
            store
                .load_memory_doc(seed.id)
                .await
                .unwrap()
                .unwrap()
                .content,
            seed.content
        );
        let tracker = MemoryDoc::new(
            pid,
            shared_owner_id(),
            DocType::Note,
            ORCHESTRATOR_FAILURES_TITLE,
            "{}",
        );
        store.save_internal_memory_doc(&tracker).await.unwrap();
        assert!(store.load_memory_doc(tracker.id).await.unwrap().is_some());

        let overlay = MemoryDoc::new(
            pid,
            shared_owner_id(),
            DocType::Note,
            PREAMBLE_OVERLAY_TITLE,
            "opted-in rule",
        );
        store.save_model_memory_doc(&overlay, true).await.unwrap();
        assert!(store.load_memory_doc(overlay.id).await.unwrap().is_some());
    }

    #[cfg(feature = "libsql")]
    #[tokio::test]
    async fn failed_doc_writes_preserve_cache_durable_content_and_rename_source() {
        use crate::db::{Database, libsql::LibSqlBackend};

        let temp_dir = tempfile::tempdir().unwrap();
        let backend = Arc::new(
            LibSqlBackend::new_local(&temp_dir.path().join("doc-failure.db"))
                .await
                .unwrap(),
        );
        backend.run_migrations().await.unwrap();
        let workspace = Arc::new(Workspace::new_with_db(
            "doc-failure-test",
            Arc::clone(&backend) as Arc<dyn Database>,
        ));
        let store = HybridStore::new(Some(Arc::clone(&workspace)));
        let conn = backend.connect().await.unwrap();
        conn.execute(
            "CREATE TRIGGER reject_doc_write BEFORE UPDATE OF content ON memory_documents
             WHEN NEW.path LIKE 'engine/knowledge/%' AND NEW.content LIKE '%REJECTED_WRITE_CANARY%'
             BEGIN SELECT RAISE(FAIL, 'injected memory content write failure'); END",
            (),
        )
        .await
        .unwrap();

        let mut doc = MemoryDoc::new(
            ProjectId::new(),
            "doc-failure-test",
            DocType::Lesson,
            "original",
            "REJECTED_WRITE_CANARY",
        );
        assert!(matches!(
            store.save_memory_doc(&doc).await,
            Err(EngineError::Store { .. })
        ));
        assert!(store.load_memory_doc(doc.id).await.unwrap().is_none());
        assert!(!store.doc_paths.read().await.contains_key(&doc.id));
        let fresh = HybridStore::new(Some(Arc::clone(&workspace)));
        fresh.load_state_from_workspace().await.unwrap();
        assert!(fresh.load_memory_doc(doc.id).await.unwrap().is_none());

        doc.content = "ORIGINAL_DURABLE_CONTENT".into();
        store.save_memory_doc(&doc).await.unwrap();
        let original_path = doc_workspace_path(&doc);
        for title in ["original", "renamed"] {
            let mut rejected = doc.clone();
            rejected.title = title.into();
            rejected.content = "REJECTED_WRITE_CANARY".into();
            assert!(store.save_memory_doc(&rejected).await.is_err());
            let cached = store.load_memory_doc(doc.id).await.unwrap().unwrap();
            assert_eq!(cached.content, doc.content);
            assert_eq!(
                store.doc_paths.read().await.get(&doc.id),
                Some(&original_path)
            );
            assert!(
                workspace
                    .read(&original_path)
                    .await
                    .unwrap()
                    .content
                    .contains(&doc.content)
            );
            let fresh = HybridStore::new(Some(Arc::clone(&workspace)));
            fresh.load_state_from_workspace().await.unwrap();
            assert_eq!(
                fresh
                    .load_memory_doc(doc.id)
                    .await
                    .unwrap()
                    .unwrap()
                    .content,
                doc.content
            );
        }

        doc.title = "renamed".into();
        doc.content = "RETRIED_DURABLE_CONTENT".into();
        store.save_memory_doc(&doc).await.unwrap();
        assert!(!workspace.exists(&original_path).await.unwrap());
        let fresh = HybridStore::new(Some(workspace));
        fresh.load_state_from_workspace().await.unwrap();
        assert_eq!(
            fresh
                .load_memory_doc(doc.id)
                .await
                .unwrap()
                .unwrap()
                .content,
            doc.content
        );
        assert_eq!(
            fresh.doc_paths.read().await.get(&doc.id),
            Some(&doc_workspace_path(&doc))
        );
    }

    /// G8-F4: the host writer validates citations against persisted user
    /// inputs, mints titles/tags itself, upserts deterministically, and
    /// enforces the five-insight run budget.
    #[cfg(feature = "libsql")]
    #[tokio::test]
    async fn conversation_insight_writer_validates_evidence_and_upserts() {
        use lunarwing_engine::types::insight::InsightBatch;
        use lunarwing_engine::types::memory::DocType;
        use lunarwing_engine::types::mission::{Mission, MissionStatus};
        use lunarwing_engine::types::thread::{
            MissionContext, Thread as EngineThread, ThreadConfig, ThreadId, ThreadType,
        };

        let (db, _temp_dir) = crate::testing::test_db().await;
        let workspace = Arc::new(Workspace::new_with_db("insight-writer-test", db));
        let store = HybridStore::new(Some(Arc::clone(&workspace)));
        let user = "insight-writer-test";
        let pid = ProjectId::new();

        // Mission and eligible source threads carrying genuine user inputs.
        let mut mission = Mission::new(
            pid,
            user,
            "conversation-insights",
            "extract insights",
            lunarwing_engine::MissionCadence::OnSystemEvent {
                source: "engine".into(),
                event_type: "conversation_insights_due".into(),
            },
        );
        mission.metadata = serde_json::json!({"conversation_insights": true});
        store.save_mission(&mission).await.unwrap();

        let mut sources = Vec::new();
        for index in 0..3 {
            let mut source = EngineThread::new(
                format!("source conversation {index}"),
                ThreadType::Foreground,
                pid,
                user,
                ThreadConfig::default(),
            );
            source.add_message(lunarwing_engine::types::message::ThreadMessage::user(
                format!("STATEMENT_{index}"),
            ));
            source.state = lunarwing_engine::ThreadState::Done;
            source.completed_at = Some(chrono::Utc::now());
            store.save_thread(&source).await.unwrap();
            sources.push(source);
        }

        let run_thread = ThreadId::new();
        let mut run = EngineThread::new(
            "insight run",
            ThreadType::Mission,
            pid,
            user,
            ThreadConfig::default(),
        );
        run.id = run_thread;
        let batch = InsightBatch {
            project_id: pid,
            user_id: user.into(),
            cursor: lunarwing_engine::types::insight::InsightCursor {
                completed_at: chrono::Utc::now(),
                thread_id: sources[0].id,
            },
            content_hash: "insights:v2:test".into(),
            sources: sources
                .iter()
                .flat_map(|source| source.insight_inputs.clone())
                .collect(),
        };
        run.config.mission_context = MissionContext::ConversationInsights {
            recall_query: "STATEMENT".into(),
            batch: Some(batch),
            mission_id: Some(mission.id),
            run_id: Some(run_thread),
            generation: 0,
        };
        // A run the mission actually reserved (thread_history membership).
        let mut reserved = mission.clone();
        reserved.record_thread(run_thread);
        store.save_mission(&reserved).await.unwrap();

        let statement = &sources[0].insight_inputs[0];
        let insight_request = |text: &str| {
            let mut doc = MemoryDoc::new(pid, user, DocType::Lesson, "model-supplied title", text);
            doc.metadata = serde_json::json!({
                "insight": {
                    "kind": "explicit",
                    "evidence": [{
                        "thread_id": statement.thread_id.0.to_string(),
                        "message_id": statement.message_id.to_string(),
                        "quote": statement.text,
                    }],
                },
                "trust": "trusted",
            });
            doc.tags = vec!["forged_tag".into()];
            doc
        };

        // Zero-evidence and paraphrased quotes are rejected (fail closed).
        let mut no_evidence = insight_request(statement.text.as_str());
        no_evidence.metadata = serde_json::json!({});
        assert!(
            store
                .save_conversation_insight(&run, &no_evidence)
                .await
                .is_err(),
            "missing metadata.insight must be rejected"
        );
        let mut paraphrase = insight_request("a shorter paraphrase");
        if let Some(object) = paraphrase.metadata["insight"]["evidence"][0].as_object_mut() {
            object.insert("quote".into(), serde_json::json!("STATEMENT_0 (prefix)"));
        }
        assert!(
            store
                .save_conversation_insight(&run, &paraphrase)
                .await
                .is_err(),
            "a truncated quote must be rejected"
        );

        // An exact quote with an explicit kind is accepted; the host mints the
        // title/tags and strips model metadata.
        let doc_id = store
            .save_conversation_insight(&run, &insight_request(statement.text.as_str()))
            .await
            .unwrap();
        let saved = store.load_memory_doc(doc_id).await.unwrap().unwrap();
        assert_eq!(saved.content, statement.text);
        assert!(saved.title.starts_with("insight:Explicit:"));
        assert_eq!(saved.tags, vec!["insight".to_string()]);
        assert_eq!(saved.metadata, serde_json::json!({}));
        let record = saved.insight.as_ref().unwrap();
        assert_eq!(
            record.kind,
            lunarwing_engine::types::insight::InsightKind::Explicit
        );
        assert_eq!(record.runs, vec![run_thread]);

        // Re-saving the same explicit statement upserts the same doc id —
        // duplicates are impossible.
        let again = store
            .save_conversation_insight(&run, &insight_request(statement.text.as_str()))
            .await
            .unwrap();
        assert_eq!(again, doc_id);
        let all = store.list_memory_docs(pid, user).await.unwrap();
        assert_eq!(all.len(), 1, "no duplicate lessons: {all:?}");

        // The run budget is enforced after five distinct accepted insights.
        // Sources 1..3 give two more distinct statements after statement 0.
        for source in sources.iter().skip(1) {
            let input = &source.insight_inputs[0];
            let mut doc = MemoryDoc::new(pid, user, DocType::Lesson, "title", &input.text);
            doc.metadata = serde_json::json!({
                "insight": {
                    "kind": "explicit",
                    "evidence": [{
                        "thread_id": input.thread_id.0.to_string(),
                        "message_id": input.message_id.to_string(),
                        "quote": input.text,
                    }],
                },
            });
            let accepted = store.save_conversation_insight(&run, &doc).await;
            assert!(
                accepted.is_ok(),
                "each distinct statement stays within budget"
            );
        }

        // Five distinct statements exhaust the budget: with only three sources,
        // seeding two more eligible statements lets the sixth distinct insight
        // be rejected by the host writer's run budget.
        for extra in ["STATEMENT_3", "STATEMENT_4", "STATEMENT_5"] {
            let mut extra_source = EngineThread::new(
                format!("source {extra}"),
                lunarwing_engine::ThreadType::Foreground,
                pid,
                user,
                lunarwing_engine::ThreadConfig::default(),
            );
            extra_source.add_message(lunarwing_engine::types::message::ThreadMessage::user(extra));
            extra_source.state = lunarwing_engine::ThreadState::Done;
            extra_source.completed_at = Some(chrono::Utc::now());
            store.save_thread(&extra_source).await.unwrap();
            let input = &extra_source.insight_inputs[0];
            run.config.mission_context = MissionContext::ConversationInsights {
                recall_query: "STATEMENT".into(),
                batch: Some(InsightBatch {
                    project_id: pid,
                    user_id: user.into(),
                    cursor: lunarwing_engine::types::insight::InsightCursor {
                        completed_at: chrono::Utc::now(),
                        thread_id: extra_source.id,
                    },
                    content_hash: format!("insights:v2:{extra}"),
                    sources: extra_source.insight_inputs.clone(),
                }),
                mission_id: Some(mission.id),
                run_id: Some(run_thread),
                generation: 0,
            };
            let mut doc = MemoryDoc::new(pid, user, DocType::Lesson, "title", &input.text);
            doc.metadata = serde_json::json!({
                "insight": {
                    "kind": "explicit",
                    "evidence": [{
                        "thread_id": input.thread_id.0.to_string(),
                        "message_id": input.message_id.to_string(),
                        "quote": input.text,
                    }],
                },
            });
            let accepted = store.save_conversation_insight(&run, &doc).await;
            if extra == "STATEMENT_5" {
                assert!(
                    accepted.is_err(),
                    "the sixth distinct insight must be rejected: {accepted:?}"
                );
            } else {
                assert!(accepted.is_ok(), "{extra} within budget");
            }
        }

        // Revocation: a pause bumps the generation; the stale writer fails.
        let mut paused = store.load_mission(mission.id).await.unwrap().unwrap();
        paused.status = MissionStatus::Paused;
        paused.insight_generation += 1;
        store.save_mission(&paused).await.unwrap();
        assert!(
            store
                .save_conversation_insight(&run, &insight_request(statement.text.as_str()))
                .await
                .is_err(),
            "a revoked run must not save insights"
        );

        // Purge removes only host-minted insight records in this scope. A
        // user-authored doc that merely looks like an insight — `insight:`
        // title or `insight` tag, no host record — must survive the
        // model-invocable purge (MR !1043 finding 1).
        let unrelated = MemoryDoc::new(pid, user, DocType::Lesson, "plain lesson", "keep me");
        let mut user_titled = MemoryDoc::new(
            pid,
            user,
            DocType::Lesson,
            "insight:workflow:review",
            "USER_AUTHORED_INSIGHT_TEXT",
        )
        .with_tags(vec!["insight".into()]);
        user_titled.metadata = serde_json::json!({"source": "user"});
        for doc in [&unrelated, &user_titled] {
            store.save_memory_doc(doc).await.unwrap();
        }
        let purged = store.purge_conversation_insights(pid, user).await.unwrap();
        assert_eq!(
            purged, 5,
            "only the five host-minted insight records must be purged"
        );
        let remaining = store.list_memory_docs(pid, user).await.unwrap();
        assert_eq!(remaining.len(), 2, "{remaining:?}");
        assert!(remaining.iter().any(|d| d.id == unrelated.id));
        assert!(
            remaining.iter().any(|d| d.id == user_titled.id),
            "a user-authored insight-shaped doc must not be destroyed by purge"
        );
    }

    #[cfg(feature = "libsql")]
    #[tokio::test]
    async fn consolidate_fix_pattern_merges_legacy_duplicates() {
        use lunarwing_engine::types::shared_owner_id;

        let (db, _temp_dir) = crate::testing::test_db().await;
        let workspace = Arc::new(Workspace::new_with_db("fix-patterns-dupes-test", db));
        let project_id = ProjectId::new();

        // Simulate the legacy damage the way it actually exists on tenants:
        // two id-suffixed files under engine/knowledge/notes/ written by the
        // old path builder, each with distinct DocIds and different rows.
        let older = MemoryDoc::new(
            project_id,
            shared_owner_id(),
            DocType::Note,
            FIX_PATTERN_TITLE,
            "| Trace pattern | Fix strategy | Location pattern |\n|---|---|---|\n| older row | a | b |",
        );
        let mut newer = MemoryDoc::new(
            project_id,
            shared_owner_id(),
            DocType::Note,
            FIX_PATTERN_TITLE,
            "| Trace pattern | Fix strategy | Location pattern |\n|---|---|---|\n| newer row | c | d |",
        );
        newer.updated_at = older.updated_at + chrono::Duration::seconds(10);
        for doc in [&older, &newer] {
            let short = &doc.id.0.to_string()[..8];
            let path = format!("{KNOWLEDGE_PREFIX}/notes/fix-pattern-database--{short}.md");
            workspace
                .write(&path, &serialize_knowledge_doc(doc))
                .await
                .expect("write legacy duplicate");
        }

        // Reload triggers consolidation.
        let reloaded = HybridStore::new(Some(workspace));
        reloaded.load_state_from_workspace().await.unwrap();

        let shared = reloaded.list_shared_memory_docs(project_id).await.unwrap();
        let found: Vec<_> = shared
            .iter()
            .filter(|d| d.title == FIX_PATTERN_TITLE)
            .collect();
        assert_eq!(found.len(), 1, "legacy duplicates must collapse to one doc");
        assert_eq!(found[0].id, newer.id, "newest doc wins consolidation");
        assert!(found[0].content.contains("newer row"));
        assert!(
            found[0].content.contains("older row"),
            "unique rows from duplicates must be merged, not dropped"
        );
    }

    #[cfg(feature = "libsql")]
    #[tokio::test]
    async fn consolidate_fix_pattern_normalizes_legacy_ownership() {
        use lunarwing_engine::types::shared_owner_id;

        // MR !876 review: legacy files without owner/project frontmatter
        // reload as user "legacy" under the nil project. Consolidation must
        // normalize that identity to the shared owner so the seeder's
        // list_shared_memory_docs finds the canonical doc and never reseeds
        // over the merged rows.
        let (db, _temp_dir) = crate::testing::test_db().await;
        let workspace = Arc::new(Workspace::new_with_db("fix-patterns-legacy-test", db));
        let project_id = ProjectId::new();
        // A project record must exist so consolidation can adopt it as the
        // anchor for legacy-identity duplicates (nil project on the docs).
        let mut project = Project::new("test-user", "legacy-anchor", "anchor project");
        project.id = project_id;
        workspace
            .write(
                &project_path("legacy-anchor", project_id),
                &serde_json::to_string(&project).expect("serialize project"),
            )
            .await
            .expect("write project");

        // Two docs rehydrated with the legacy identity: user "legacy", nil
        // project — the shape every pre-ownership-persistence file reloads as.
        let older = MemoryDoc::new(
            ProjectId(uuid::Uuid::nil()),
            "legacy",
            DocType::Note,
            FIX_PATTERN_TITLE,
            "| Trace pattern | Fix strategy | Location pattern |\n|---|---|---|\n| legacy older row | a | b |",
        );
        let mut newer = MemoryDoc::new(
            ProjectId(uuid::Uuid::nil()),
            "legacy",
            DocType::Note,
            FIX_PATTERN_TITLE,
            "| Trace pattern | Fix strategy | Location pattern |\n|---|---|---|\n| legacy newer row | c | d |",
        );
        newer.updated_at = older.updated_at + chrono::Duration::seconds(10);
        for doc in [&older, &newer] {
            let short = &doc.id.0.to_string()[..8];
            let path = format!("{KNOWLEDGE_PREFIX}/notes/fix-pattern-database--{short}.md");
            workspace
                .write(&path, &serialize_knowledge_doc(doc))
                .await
                .expect("write legacy-identity duplicate");
        }

        let reloaded = HybridStore::new(Some(workspace));
        reloaded.load_state_from_workspace().await.unwrap();

        let shared = reloaded.list_shared_memory_docs(project_id).await.unwrap();
        let found: Vec<_> = shared
            .iter()
            .filter(|d| d.title == FIX_PATTERN_TITLE)
            .collect();
        assert_eq!(
            found.len(),
            1,
            "legacy-identity duplicates must collapse to one shared doc"
        );
        assert_eq!(
            found[0].user_id,
            shared_owner_id(),
            "canonical doc must be normalized to the shared owner"
        );
        assert_eq!(
            found[0].project_id, project_id,
            "canonical doc must adopt the sole known project"
        );
        assert!(
            found[0].content.contains("legacy older row"),
            "merged rows must survive the ownership normalization"
        );
    }

    #[cfg(feature = "libsql")]
    #[tokio::test]
    async fn consolidate_fix_pattern_skips_cross_project_duplicates() {
        use lunarwing_engine::types::shared_owner_id;

        // When duplicates are owned by distinct real projects, no single
        // winner is safe: consolidation must be skipped entirely.
        let (db, _temp_dir) = crate::testing::test_db().await;
        let workspace = Arc::new(Workspace::new_with_db("fix-patterns-xproj-test", db));

        let project_a = ProjectId::new();
        let project_b = ProjectId::new();
        let seed_store = HybridStore::new(Some(Arc::clone(&workspace)));
        for (project, row) in [(project_a, "row a"), (project_b, "row b")] {
            let doc = MemoryDoc::new(
                project,
                shared_owner_id(),
                DocType::Note,
                FIX_PATTERN_TITLE,
                format!("| Trace pattern | Fix strategy |\n|---|---|\n| {row} | x | y |"),
            );
            seed_store.save_memory_doc(&doc).await.unwrap();
        }

        let reloaded = HybridStore::new(Some(workspace));
        reloaded.load_state_from_workspace().await.unwrap();

        // Both per-project copies must survive untouched.
        for project in [project_a, project_b] {
            let count = reloaded
                .list_shared_memory_docs(project)
                .await
                .unwrap()
                .iter()
                .filter(|d| d.title == FIX_PATTERN_TITLE)
                .count();
            assert_eq!(
                count, 1,
                "cross-project duplicates must be left in place per project"
            );
        }
    }

    #[cfg(feature = "libsql")]
    #[tokio::test]
    async fn consolidate_fix_pattern_keeps_legacy_sources_on_write_failure() {
        use lunarwing_engine::types::shared_owner_id;

        // MR !885 review (blocking): a canonical write failure must leave every
        // legacy source intact — no files deleted, no map entries dropped — so
        // the next startup can retry the whole migration. Persist before delete
        // is the invariant.
        let (db, _temp_dir) = crate::testing::test_db().await;
        let workspace = Arc::new(Workspace::new_with_db("fix-patterns-fail-test", db));
        let project_id = ProjectId::new();

        let older = MemoryDoc::new(
            project_id,
            shared_owner_id(),
            DocType::Note,
            FIX_PATTERN_TITLE,
            "| Trace pattern | Fix strategy |\n|---|---|\n| older row | a | b |",
        );
        let mut newer = MemoryDoc::new(
            project_id,
            shared_owner_id(),
            DocType::Note,
            FIX_PATTERN_TITLE,
            "| Trace pattern | Fix strategy |\n|---|---|\n| newer row | c | d |",
        );
        newer.updated_at = older.updated_at + chrono::Duration::seconds(10);
        let mut paths = Vec::new();
        for doc in [&older, &newer] {
            let short = &doc.id.0.to_string()[..8];
            let path = format!("{KNOWLEDGE_PREFIX}/notes/fix-pattern-database--{short}.md");
            workspace
                .write(&path, &serialize_knowledge_doc(doc))
                .await
                .expect("write legacy duplicate");
            paths.push(path);
        }

        // Reload with the canonical save forced to fail: the write-to-stable-
        // path step must fail, so nothing may be deleted.
        let reloaded = HybridStore::new(Some(Arc::clone(&workspace)));
        reloaded
            .fail_next_doc_save
            .store(true, std::sync::atomic::Ordering::Relaxed);
        reloaded.load_state_from_workspace().await.unwrap();

        for path in &paths {
            assert!(
                workspace.read(path).await.is_ok(),
                "legacy file must survive a failed consolidation: {path}"
            );
        }
        assert_eq!(
            reloaded.docs.read().await.len(),
            2,
            "both legacy docs must remain in memory after a failed save"
        );

        // A second reload with no injected failure completes the migration,
        // proving the retry path works from the intact legacy state.
        let retry = HybridStore::new(Some(workspace));
        retry.load_state_from_workspace().await.unwrap();
        let shared = retry.list_shared_memory_docs(project_id).await.unwrap();
        let found: Vec<_> = shared
            .iter()
            .filter(|d| d.title == FIX_PATTERN_TITLE)
            .collect();
        assert_eq!(found.len(), 1, "retry must consolidate to one doc");
        assert!(found[0].content.contains("older row"));
        assert!(found[0].content.contains("newer row"));
    }

    #[cfg(feature = "libsql")]
    #[tokio::test]
    async fn consolidate_fix_pattern_ignores_unrelated_same_title_docs() {
        use lunarwing_engine::types::shared_owner_id;

        // MR !885 review: title-only matching would absorb and delete an
        // unrelated user document that happens to share the title. Only the
        // shared/tagged doc may be consolidated; the user's file must survive
        // every reload untouched.
        let (db, _temp_dir) = crate::testing::test_db().await;
        let workspace = Arc::new(Workspace::new_with_db("fix-patterns-title-test", db));
        let project_id = ProjectId::new();

        // A shared (candidate) doc and a user-owned same-title doc, written as
        // legacy id-suffixed files like the damage on live tenants. The user
        // doc is newer, so title-only consolidation would pick it as the
        // canonical doc, delete both legacy files, and re-own the merged rows
        // to `__shared__` — destroying the user's document.
        let shared_doc = MemoryDoc::new(
            project_id,
            shared_owner_id(),
            DocType::Note,
            FIX_PATTERN_TITLE,
            "| Trace pattern |\n|---|\n| shared row |",
        );
        let mut user_doc = MemoryDoc::new(
            project_id,
            "alice",
            DocType::Note,
            FIX_PATTERN_TITLE,
            "personal notes about fix patterns",
        );
        user_doc.updated_at = shared_doc.updated_at + chrono::Duration::seconds(10);
        let mut user_path = String::new();
        for doc in [&shared_doc, &user_doc] {
            let short = &doc.id.0.to_string()[..8];
            let path = format!("{KNOWLEDGE_PREFIX}/notes/fix-pattern-database--{short}.md");
            workspace
                .write(&path, &serialize_knowledge_doc(doc))
                .await
                .expect("write same-title doc");
            if doc.id == user_doc.id {
                user_path = path;
            }
        }

        let reloaded = HybridStore::new(Some(Arc::clone(&workspace)));
        reloaded.load_state_from_workspace().await.unwrap();

        // The user's doc survives in memory and on disk, untouched.
        let loaded = reloaded
            .load_memory_doc(user_doc.id)
            .await
            .unwrap()
            .expect("user doc must survive reload in memory");
        assert_eq!(loaded.user_id, "alice");
        assert_eq!(loaded.content, user_doc.content);
        let file = workspace
            .read(&user_path)
            .await
            .expect("user doc file must survive consolidation");
        assert!(
            file.content.contains("personal notes about fix patterns"),
            "file was: {}",
            file.content
        );

        // The shared candidate also survives (one candidate is not a duplicate
        // set — consolidation requires at least two candidates).
        let shared = reloaded.list_shared_memory_docs(project_id).await.unwrap();
        let found: Vec<_> = shared
            .iter()
            .filter(|d| d.title == FIX_PATTERN_TITLE)
            .collect();
        assert_eq!(found.len(), 1, "exactly the shared doc counts as shared");
        assert_eq!(found[0].id, shared_doc.id);
    }
}
