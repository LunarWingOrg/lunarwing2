//! V1 → V2 skill migration.
//!
//! Converts v1 `LoadedSkill` instances (from filesystem SKILL.md files) into
//! v2 `MemoryDoc` with `DocType::Skill` and structured `V2SkillMetadata`.
//!
//! Re-imports are keyed by **skill name**, not by a project-wide prompt-hash
//! set. A hash set cannot see declaration-only changes (budget, exclusions),
//! leaves two active copies when a body changes, and blocks a second name that
//! reuses an already-migrated prompt. The durable document for a name is
//! instead refreshed in place, so an unmodified migrated skill reflects its
//! current source exactly once.
//!
//! **Remove after v1 migration is complete.** Once all users are on ENGINE_V2
//! and SKILL.md files are authored directly as v2 MemoryDocs (or via the
//! skill-extraction mission), this one-time migration code is unnecessary.
//! The `migrate_v1_skills` / `migrate_v1_skill_list` functions and the call
//! site in `bridge/router.rs:init_engine()` can all be deleted.

use std::collections::HashMap;
use std::sync::Arc;

use lunarwing_engine::traits::store::Store;
use lunarwing_engine::types::error::EngineError;
use lunarwing_engine::types::memory::{DocType, MemoryDoc};
use lunarwing_engine::types::project::ProjectId;
use lunarwing_engine::types::shared_owner_id;

use lunarwing_skills::SkillRegistry;
use lunarwing_skills::types::{ActivationCriteria, LoadedSkill, SkillSource, SkillTrust};
use lunarwing_skills::v2::{V2SkillMetadata, V2SkillSource, compute_content_hash};

/// Migrate v1 skills to v2 MemoryDocs.
///
/// Reads all skills from the v1 `SkillRegistry`, converts each to a `MemoryDoc`
/// with `DocType::Skill` and `V2SkillMetadata`, and saves to the Store.
///
/// Returns the number of documents created, refreshed, or retired.
pub async fn migrate_v1_skills(
    v1_registry: &SkillRegistry,
    store: &Arc<dyn Store>,
    project_id: ProjectId,
) -> Result<usize, EngineError> {
    migrate_v1_skill_list(v1_registry.skills(), store, project_id).await
}

/// Migrate a snapshot of v1 skills to v2 MemoryDocs.
///
/// Takes a pre-cloned slice of skills (to avoid holding a lock across await).
pub async fn migrate_v1_skill_list(
    v1_skills: &[LoadedSkill],
    store: &Arc<dyn Store>,
    project_id: ProjectId,
) -> Result<usize, EngineError> {
    if v1_skills.is_empty() {
        return Ok(0);
    }

    // Shared-scope only: personal (owner-scoped) documents and other projects
    // are never read for identity decisions and never written.
    let existing_docs = store.list_shared_memory_docs(project_id).await?;
    let records_by_name = index_skill_docs(&existing_docs);

    let mut written = 0;
    for skill in v1_skills {
        let records = records_by_name
            .get(skill.name())
            .map(Vec::as_slice)
            .unwrap_or_default();
        written += reconcile_skill(skill, records, store, project_id).await?;
    }

    if written > 0 {
        tracing::debug!("reconciled {written} v1 skill document(s) in v2 engine");
    }

    Ok(written)
}

/// A durable skill document already present in the target project.
#[derive(Clone)]
struct SkillRecord {
    doc: MemoryDoc,
    /// `None` when the stored metadata cannot be parsed. Such a record is
    /// ambiguous: it is never refreshed and never retired.
    meta: Option<V2SkillMetadata>,
}

/// How a durable record relates to the v1 source.
enum RecordState {
    /// An unmodified migration-managed copy: safe to refresh in place.
    Managed,
    /// Archived or demoted. Never refreshed, retired, or reactivated.
    Inactive,
    /// Edited, superseded, or ambiguous. Never overwritten.
    Conflict,
}

/// What a re-import should do for one skill name.
enum ReconcilePlan {
    /// Leave every record for this name untouched.
    Skip(&'static str),
    /// No durable record exists: create one.
    Create,
    /// Refresh the primary record in place and retire the extra copies.
    Refresh {
        primary: Box<SkillRecord>,
        extras: Vec<SkillRecord>,
    },
}

/// Group the project's shared skill documents by skill name.
fn index_skill_docs(docs: &[MemoryDoc]) -> HashMap<String, Vec<SkillRecord>> {
    let mut by_name: HashMap<String, Vec<SkillRecord>> = HashMap::new();
    for doc in docs.iter().filter(|d| d.doc_type == DocType::Skill) {
        let meta = serde_json::from_value::<V2SkillMetadata>(doc.metadata.clone()).ok();
        let name = skill_doc_name(doc, meta.as_ref());
        by_name.entry(name).or_default().push(SkillRecord {
            doc: doc.clone(),
            meta,
        });
    }
    by_name
}

/// Resolve a document's skill name from metadata, falling back to its title.
fn skill_doc_name(doc: &MemoryDoc, meta: Option<&V2SkillMetadata>) -> String {
    if let Some(meta) = meta
        && !meta.name.is_empty()
    {
        return meta.name.clone();
    }
    doc.title
        .strip_prefix("skill:")
        .unwrap_or(&doc.title)
        .to_string()
}

fn classify_record(
    record: &SkillRecord,
    skill: &LoadedSkill,
    sidecar: Option<&RegistrySidecar>,
) -> RecordState {
    let Some(meta) = record.meta.as_ref() else {
        return RecordState::Conflict;
    };
    if meta.trust != skill.trust || !registry_origin_matches(meta, sidecar) {
        return RecordState::Conflict;
    }
    if meta.archived_at.is_some() || meta.deprecated_at.is_some() {
        return RecordState::Inactive;
    }
    if is_locally_edited(&record.doc, meta, skill) || is_superseded(meta) {
        return RecordState::Conflict;
    }
    RecordState::Managed
}

/// Hash only declarations owned by the importer, independently of the body
/// and of V2-managed metrics and lifecycle state.
fn declaration_hash(meta: &V2SkillMetadata) -> String {
    // SAFETY: this tuple contains only strings, string vectors and a usize.
    let declarations = serde_json::to_string(&(&meta.name, &meta.description, &meta.activation))
        .expect("skill declarations are JSON serializable");
    compute_content_hash(&declarations)
}

fn is_locally_edited(doc: &MemoryDoc, meta: &V2SkillMetadata, skill: &LoadedSkill) -> bool {
    if meta.content_hash.is_empty() || compute_content_hash(&doc.content) != meta.content_hash {
        return true;
    }
    match &meta.v1_declaration_hash {
        Some(baseline) => declaration_hash(meta) != *baseline,
        // Legacy records have no evidence of which side changed. Only adopt
        // a baseline on agreement; preserve divergent declarations verbatim.
        None => !declarations_match(meta, skill),
    }
}

/// The record has left migration ownership: patched, versioned, re-sourced,
/// or carrying a proposal the operator has not resolved yet.
fn is_superseded(meta: &V2SkillMetadata) -> bool {
    meta.source != V2SkillSource::Migrated
        || meta.version != 1
        || !meta.patch_history.is_empty()
        || meta.pending_patch.is_some()
        || meta.pending_prune.is_some()
        || meta.pending_update.is_some()
}

/// Decide what a re-import may do with the records already stored for a name.
///
/// Conflict handling is deliberately conservative: any record that is edited,
/// superseded, or ambiguous freezes the whole name. Nothing is overwritten and
/// no second active copy is created around it.
fn plan_reconciliation(
    records: &[SkillRecord],
    skill: &LoadedSkill,
    sidecar: Option<&RegistrySidecar>,
) -> ReconcilePlan {
    let mut managed: Vec<&SkillRecord> = Vec::new();

    for record in records {
        match classify_record(record, skill, sidecar) {
            RecordState::Managed => managed.push(record),
            RecordState::Inactive => continue,
            RecordState::Conflict => {
                return ReconcilePlan::Skip(
                    "durable skill was edited, superseded, ambiguous, or from a different origin",
                );
            }
        }
    }

    // Newest wins; the id tie-break keeps the choice deterministic across
    // reloads of the same durable state.
    managed.sort_by(|a, b| {
        b.doc
            .updated_at
            .cmp(&a.doc.updated_at)
            .then_with(|| a.doc.id.0.cmp(&b.doc.id.0))
    });

    match managed.split_first() {
        None if !records.is_empty() => {
            ReconcilePlan::Skip("all durable copies are archived or demoted")
        }
        None => ReconcilePlan::Create,
        Some((primary, rest)) => ReconcilePlan::Refresh {
            primary: Box::new((*primary).clone()),
            extras: rest.iter().map(|record| (*record).clone()).collect(),
        },
    }
}

/// Engine V2 registry updates replace the durable MemoryDoc, while the legacy
/// filesystem copy may still contain the pre-update package. Preserve the
/// updated registry doc instead of re-importing stale content.
fn is_registry_managed(records: &[SkillRecord], skill: &LoadedSkill) -> bool {
    skill.trust == SkillTrust::Installed
        && records.iter().any(|record| {
            record.meta.as_ref().is_some_and(|meta| {
                meta.trust == SkillTrust::Installed && meta.registry_slug.is_some()
            })
        })
}

/// A package and a local skill can share both a name and a trust tier.
/// Even partial evidence of a pull rules out a sidecar-free replacement.
fn registry_origin_matches(meta: &V2SkillMetadata, sidecar: Option<&RegistrySidecar>) -> bool {
    match sidecar {
        Some(origin) => {
            meta.registry_url.as_ref() == Some(&origin.registry_url)
                && meta.registry_slug == origin.slug
                && meta.registry_publisher == origin.publisher
        }
        None => {
            meta.registry_url.is_none()
                && meta.registry_slug.is_none()
                && meta.registry_publisher.is_none()
                && meta.registry_version.is_none()
                && meta.registry_content_hash.is_none()
                && meta.pulled_at.is_none()
        }
    }
}

fn declarations_match(meta: &V2SkillMetadata, skill: &LoadedSkill) -> bool {
    meta.name == skill.manifest.name
        && meta.description == skill.manifest.description
        && activation_matches(&meta.activation, &skill.manifest.activation)
}

fn activation_matches(stored: &ActivationCriteria, source: &ActivationCriteria) -> bool {
    stored.keywords == source.keywords
        && stored.exclude_keywords == source.exclude_keywords
        && stored.patterns == source.patterns
        && stored.tags == source.tags
        && stored.max_context_tokens == source.max_context_tokens
}

/// Apply the source-derived fields while preserving trust, provenance,
/// metrics, and lifecycle state already recorded on the durable document.
fn refreshed_metadata(
    existing: &V2SkillMetadata,
    skill: &LoadedSkill,
    sidecar: Option<RegistrySidecar>,
) -> V2SkillMetadata {
    let mut meta = existing.clone();
    meta.name = skill.manifest.name.clone();
    meta.description = skill.manifest.description.clone();
    meta.activation = skill.manifest.activation.clone();
    meta.content_hash = skill.content_hash.clone();
    meta.v1_declaration_hash = Some(declaration_hash(&meta));
    stamp_registry_sidecar(&mut meta, sidecar);
    meta
}

/// Retire an extra migration-managed copy. Archive is a soft delete: the
/// document is retained for audit and stays out of activation.
fn archived_duplicate_meta(existing: &V2SkillMetadata) -> V2SkillMetadata {
    let mut meta = existing.clone();
    meta.archived_at = Some(chrono::Utc::now());
    meta.archived_reason = "duplicate v1 migration copy superseded by skill re-import".to_string();
    meta
}

fn with_metadata(doc: &MemoryDoc, meta: &V2SkillMetadata) -> Option<MemoryDoc> {
    let mut doc = doc.clone();
    doc.metadata = serde_json::to_value(meta).ok()?;
    doc.updated_at = chrono::Utc::now();
    Some(doc)
}

/// Reconcile one v1 skill against the durable records stored for its name.
async fn reconcile_skill(
    skill: &LoadedSkill,
    records: &[SkillRecord],
    store: &Arc<dyn Store>,
    project_id: ProjectId,
) -> Result<usize, EngineError> {
    if is_registry_managed(records, skill) {
        tracing::debug!(
            skill = %skill.name(),
            "skipping v1 registry skill migration: durable registry doc already exists"
        );
        return Ok(0);
    }

    // Stamp the same provenance snapshot that was checked for every copy.
    let sidecar = read_registry_sidecar(&skill.source);
    match plan_reconciliation(records, skill, sidecar.as_ref()) {
        ReconcilePlan::Skip(reason) => {
            tracing::warn!(
                skill = %skill.name(),
                reason,
                "skipping v1 skill re-import: preserving durable record"
            );
            Ok(0)
        }
        ReconcilePlan::Create => {
            let doc = v1_skill_to_memory_doc(skill, project_id, sidecar);
            store.save_memory_doc(&doc).await?;
            tracing::debug!(
                skill = %skill.name(),
                doc_id = %doc.id.0,
                "migrated v1 skill to v2 MemoryDoc"
            );
            Ok(1)
        }
        ReconcilePlan::Refresh { primary, extras } => {
            let mut written = 0;
            if refresh_primary(&primary, skill, sidecar, store).await? {
                written += 1;
            }
            for extra in &extras {
                if retire_duplicate(extra, store).await? {
                    written += 1;
                }
            }
            Ok(written)
        }
    }
}

/// Bring the primary record in line with the source, in place (same DocId).
async fn refresh_primary(
    primary: &SkillRecord,
    skill: &LoadedSkill,
    sidecar: Option<RegistrySidecar>,
    store: &Arc<dyn Store>,
) -> Result<bool, EngineError> {
    let Some(meta) = primary.meta.as_ref() else {
        return Ok(false);
    };
    if meta.v1_declaration_hash.is_some()
        && primary.doc.content == skill.prompt_content
        && meta.content_hash == skill.content_hash
        && declarations_match(meta, skill)
    {
        tracing::debug!(skill = %skill.name(), "v1 skill already current; nothing to do");
        return Ok(false);
    }
    let refreshed = refreshed_metadata(meta, skill, sidecar);
    let Some(mut doc) = with_metadata(&primary.doc, &refreshed) else {
        tracing::warn!(skill = %skill.name(), "failed to serialize refreshed skill metadata");
        return Ok(false);
    };
    doc.content = skill.prompt_content.clone();
    store.save_memory_doc(&doc).await?;
    tracing::debug!(
        skill = %skill.name(),
        doc_id = %doc.id.0,
        "refreshed migrated v1 skill in place"
    );
    Ok(true)
}

async fn retire_duplicate(
    extra: &SkillRecord,
    store: &Arc<dyn Store>,
) -> Result<bool, EngineError> {
    let Some(meta) = extra.meta.as_ref() else {
        return Ok(false);
    };
    let Some(doc) = with_metadata(&extra.doc, &archived_duplicate_meta(meta)) else {
        tracing::warn!(doc_id = %extra.doc.id.0, "failed to serialize duplicate skill metadata");
        return Ok(false);
    };
    store.save_memory_doc(&doc).await?;
    tracing::debug!(doc_id = %doc.id.0, "archived duplicate v1 migration copy");
    Ok(true)
}

/// Convert a single v1 `LoadedSkill` to a v2 `MemoryDoc`.
fn v1_skill_to_memory_doc(
    skill: &LoadedSkill,
    project_id: ProjectId,
    sidecar: Option<RegistrySidecar>,
) -> MemoryDoc {
    let mut meta = V2SkillMetadata {
        name: skill.manifest.name.clone(),
        description: skill.manifest.description.clone(),
        activation: skill.manifest.activation.clone(),
        source: V2SkillSource::Migrated,
        trust: skill.trust,
        content_hash: skill.content_hash.clone(),
        // SAFETY: `"{}"` deserializes to all-default V2SkillMetadata (every
        // field is `#[serde(default)]`); infallible.
        ..serde_json::from_str::<V2SkillMetadata>("{}").unwrap()
    };

    meta.v1_declaration_hash = Some(declaration_hash(&meta));
    stamp_registry_sidecar(&mut meta, sidecar);

    let mut doc = MemoryDoc::new(
        project_id,
        shared_owner_id(),
        DocType::Skill,
        format!("skill:{}", skill.manifest.name),
        &skill.prompt_content,
    );
    doc.metadata = serde_json::to_value(&meta).unwrap_or_default();
    doc.tags = vec!["migrated_from_v1".to_string()];
    doc
}

/// B-3 registry provenance sidecar (written at install time for catalog pulls).
#[derive(Debug, serde::Deserialize)]
struct RegistrySidecar {
    registry_url: String,
    #[serde(default)]
    slug: Option<String>,
    #[serde(default)]
    publisher: Option<String>,
    #[serde(default)]
    version: Option<String>,
    pulled_at: chrono::DateTime<chrono::Utc>,
    content_hash: String,
}

/// B-3: stamp registry provenance from a `.registry.json` sidecar next to
/// the skill's SKILL.md, if present (written at install time for catalog
/// pulls). Missing sidecar = locally-authored → provenance stays untouched.
fn stamp_registry_sidecar(meta: &mut V2SkillMetadata, sidecar: Option<RegistrySidecar>) {
    if let Some(provenance) = sidecar {
        meta.registry_url = Some(provenance.registry_url);
        meta.registry_publisher = provenance.publisher;
        meta.registry_slug = provenance.slug;
        meta.registry_version = provenance.version;
        meta.pulled_at = Some(provenance.pulled_at);
        meta.registry_content_hash = Some(provenance.content_hash);
    }
}

/// Read a `.registry.json` sidecar from the skill's source directory. Returns
/// `None` if the sidecar is absent or unreadable (best-effort — a missing
/// sidecar just means the skill is locally-authored).
fn read_registry_sidecar(source: &SkillSource) -> Option<RegistrySidecar> {
    let path = match source {
        SkillSource::Workspace(p) | SkillSource::User(p) | SkillSource::Installed(p) => p,
        SkillSource::Bundled(_) => return None, // bundled skills ship with the app
    };
    // Skill sources record the skill's own directory (e.g.
    // <skills_root>/<name>), which is where the install-time writer places
    // the sidecar. Join directly; fall back to the parent only for legacy
    // file-shaped sources (a path ending in SKILL.md).
    let dir = if path.is_file() { path.parent()? } else { path };
    let sidecar = dir.join(".registry.json");
    let contents = std::fs::read_to_string(&sidecar).ok()?;
    serde_json::from_str(&contents).ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bridge::store_adapter::reload_knowledge_doc;
    use lunarwing_skills::types::SkillManifest;
    use std::path::PathBuf;
    use tokio::sync::RwLock;

    fn make_v1_skill(name: &str, content: &str) -> LoadedSkill {
        LoadedSkill {
            manifest: SkillManifest {
                name: name.to_string(),
                version: "1.0.0".to_string(),
                description: format!("{name} skill"),
                activation: ActivationCriteria {
                    keywords: vec!["test".to_string()],
                    ..Default::default()
                },
                credentials: vec![],
                metadata: None,
            },
            prompt_content: content.to_string(),
            trust: SkillTrust::Trusted,
            // No ambient sidecar; provenance tests supply their own directories.
            source: SkillSource::Bundled(PathBuf::from(name)),
            content_hash: lunarwing_skills::compute_hash(content),
            compiled_patterns: vec![],
            lowercased_keywords: vec!["test".to_string()],
            lowercased_exclude_keywords: vec![],
            lowercased_tags: vec![],
        }
    }

    fn deploy_skill(body: &str, budget: usize, exclude: &str) -> LoadedSkill {
        let mut skill = make_v1_skill("deploy", body);
        skill.manifest.activation = ActivationCriteria {
            keywords: vec!["deploy".to_string()],
            exclude_keywords: vec![exclude.to_string()],
            max_context_tokens: budget,
            ..Default::default()
        };
        skill.lowercased_keywords = vec!["deploy".to_string()];
        skill.lowercased_exclude_keywords = vec![exclude.to_lowercase()];
        skill
    }

    /// Minimal in-memory store: enough of `Store` for the migration path.
    struct TestStore {
        docs: RwLock<Vec<MemoryDoc>>,
    }

    impl TestStore {
        fn new() -> Self {
            Self {
                docs: RwLock::new(Vec::new()),
            }
        }

        /// Use the workspace store's YAML frontmatter and Markdown codec.
        async fn reloaded(&self) -> Self {
            let docs = self.docs.read().await;
            Self {
                docs: RwLock::new(docs.iter().map(reload_knowledge_doc).collect()),
            }
        }

        /// Seed a document exactly as the migration would have written it.
        async fn seed_migrated(&self, skill: &LoadedSkill, project_id: ProjectId) -> MemoryDoc {
            let doc =
                v1_skill_to_memory_doc(skill, project_id, read_registry_sidecar(&skill.source));
            self.save_memory_doc(&doc).await.expect("seed doc");
            doc
        }

        async fn assert_preserved_on_reload(
            &self,
            skill: &LoadedSkill,
            project_id: ProjectId,
        ) -> Arc<Self> {
            let store = Arc::new(self.reloaded().await);
            let before = serde_json::to_value(&*store.docs.read().await).unwrap();
            let writes =
                migrate_v1_skill_list(std::slice::from_ref(skill), &as_dyn(&store), project_id)
                    .await
                    .unwrap();
            assert_eq!(writes, 0);
            assert_eq!(
                serde_json::to_value(&*store.docs.read().await).unwrap(),
                before
            );
            store
        }
    }

    #[async_trait::async_trait]
    impl Store for TestStore {
        async fn save_thread(&self, _: &lunarwing_engine::Thread) -> Result<(), EngineError> {
            Ok(())
        }
        async fn load_thread(
            &self,
            _: lunarwing_engine::ThreadId,
        ) -> Result<Option<lunarwing_engine::Thread>, EngineError> {
            Ok(None)
        }
        async fn list_threads(
            &self,
            _: ProjectId,
            _: &str,
        ) -> Result<Vec<lunarwing_engine::Thread>, EngineError> {
            Ok(Vec::new())
        }
        async fn update_thread_state(
            &self,
            _: lunarwing_engine::ThreadId,
            _: lunarwing_engine::ThreadState,
        ) -> Result<(), EngineError> {
            Ok(())
        }
        async fn save_step(&self, _: &lunarwing_engine::Step) -> Result<(), EngineError> {
            Ok(())
        }
        async fn load_steps(
            &self,
            _: lunarwing_engine::ThreadId,
        ) -> Result<Vec<lunarwing_engine::Step>, EngineError> {
            Ok(Vec::new())
        }
        async fn append_events(
            &self,
            _: &[lunarwing_engine::ThreadEvent],
        ) -> Result<(), EngineError> {
            Ok(())
        }
        async fn load_events(
            &self,
            _: lunarwing_engine::ThreadId,
        ) -> Result<Vec<lunarwing_engine::ThreadEvent>, EngineError> {
            Ok(Vec::new())
        }
        async fn save_project(&self, _: &lunarwing_engine::Project) -> Result<(), EngineError> {
            Ok(())
        }
        async fn load_project(
            &self,
            _: ProjectId,
        ) -> Result<Option<lunarwing_engine::Project>, EngineError> {
            Ok(None)
        }
        async fn save_memory_doc(&self, doc: &MemoryDoc) -> Result<(), EngineError> {
            let mut docs = self.docs.write().await;
            docs.retain(|existing| existing.id != doc.id);
            docs.push(doc.clone());
            Ok(())
        }
        async fn load_memory_doc(
            &self,
            id: lunarwing_engine::DocId,
        ) -> Result<Option<MemoryDoc>, EngineError> {
            Ok(self.docs.read().await.iter().find(|d| d.id == id).cloned())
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
                .iter()
                .filter(|d| d.project_id == project_id && d.user_id == user_id)
                .cloned()
                .collect())
        }
        async fn save_lease(
            &self,
            _: &lunarwing_engine::CapabilityLease,
        ) -> Result<(), EngineError> {
            Ok(())
        }
        async fn load_active_leases(
            &self,
            _: lunarwing_engine::ThreadId,
        ) -> Result<Vec<lunarwing_engine::CapabilityLease>, EngineError> {
            Ok(Vec::new())
        }
        async fn revoke_lease(
            &self,
            _: lunarwing_engine::LeaseId,
            _: &str,
        ) -> Result<(), EngineError> {
            Ok(())
        }
        async fn save_mission(&self, _: &lunarwing_engine::Mission) -> Result<(), EngineError> {
            Ok(())
        }
        async fn load_mission(
            &self,
            _: lunarwing_engine::MissionId,
        ) -> Result<Option<lunarwing_engine::Mission>, EngineError> {
            Ok(None)
        }
        async fn list_missions(
            &self,
            _: ProjectId,
            _: &str,
        ) -> Result<Vec<lunarwing_engine::Mission>, EngineError> {
            Ok(Vec::new())
        }
        async fn update_mission_status(
            &self,
            _: lunarwing_engine::MissionId,
            _: lunarwing_engine::MissionStatus,
        ) -> Result<(), EngineError> {
            Ok(())
        }
    }

    fn as_dyn(store: &Arc<TestStore>) -> Arc<dyn Store> {
        Arc::clone(store) as Arc<dyn Store>
    }

    async fn shared_skill_docs(store: &Arc<dyn Store>, project_id: ProjectId) -> Vec<MemoryDoc> {
        store
            .list_shared_memory_docs(project_id)
            .await
            .expect("list shared docs")
            .into_iter()
            .filter(|doc| doc.doc_type == DocType::Skill)
            .collect()
    }

    async fn active_docs(store: &Arc<dyn Store>, project_id: ProjectId) -> Vec<MemoryDoc> {
        shared_skill_docs(store, project_id)
            .await
            .into_iter()
            .filter(|doc| {
                let meta = meta_of(doc);
                meta.archived_at.is_none() && meta.deprecated_at.is_none()
            })
            .collect()
    }

    fn meta_of(doc: &MemoryDoc) -> V2SkillMetadata {
        serde_json::from_value(doc.metadata.clone()).expect("skill metadata")
    }

    /// Rebuild a v1 skill from a durable document so stock selection runs
    /// against what the engine actually stored.
    fn loaded_from_doc(doc: &MemoryDoc) -> LoadedSkill {
        let meta = meta_of(doc);
        LoadedSkill {
            manifest: SkillManifest {
                name: meta.name.clone(),
                version: "1.0.0".to_string(),
                description: meta.description.clone(),
                activation: meta.activation.clone(),
                credentials: vec![],
                metadata: None,
            },
            prompt_content: doc.content.clone(),
            trust: meta.trust,
            source: SkillSource::User(PathBuf::from("/tmp/test")),
            content_hash: meta.content_hash.clone(),
            compiled_patterns: LoadedSkill::compile_patterns(&meta.activation.patterns),
            lowercased_keywords: meta
                .activation
                .keywords
                .iter()
                .map(|k| k.to_lowercase())
                .collect(),
            lowercased_exclude_keywords: meta
                .activation
                .exclude_keywords
                .iter()
                .map(|k| k.to_lowercase())
                .collect(),
            lowercased_tags: meta
                .activation
                .tags
                .iter()
                .map(|t| t.to_lowercase())
                .collect(),
        }
    }

    fn select_names(docs: &[MemoryDoc], message: &str) -> Vec<String> {
        let loaded: Vec<LoadedSkill> = docs.iter().map(loaded_from_doc).collect();
        lunarwing_skills::prefilter_skills(message, &loaded, 3, 4000)
            .into_iter()
            .map(|skill| skill.name().to_string())
            .collect()
    }

    #[test]
    fn test_v1_skill_converts_to_memory_doc() {
        let skill = make_v1_skill("test-skill", "Test prompt content");
        let project_id = ProjectId::new();
        let doc = v1_skill_to_memory_doc(&skill, project_id, None);

        assert_eq!(doc.doc_type, DocType::Skill);
        assert_eq!(doc.title, "skill:test-skill");
        assert_eq!(doc.content, "Test prompt content");
        assert_eq!(doc.project_id, project_id);
        assert!(doc.tags.contains(&"migrated_from_v1".to_string()));

        let meta: V2SkillMetadata = serde_json::from_value(doc.metadata).unwrap();
        assert_eq!(meta.name, "test-skill");
        assert_eq!(meta.version, 1);
        assert_eq!(meta.source, V2SkillSource::Migrated);
        assert_eq!(meta.trust, SkillTrust::Trusted);
        assert!(meta.code_snippets.is_empty());
        assert!(!meta.content_hash.is_empty());
    }

    /// WI#1261: a budget-only declaration change must reach selection, and an
    /// identical replay must not write again.
    #[tokio::test]
    async fn budget_only_change_refreshes_in_place() {
        let project_id = ProjectId::new();
        let store = Arc::new(TestStore::new());
        let dyn_store = as_dyn(&store);

        let original = deploy_skill("Read references/info.md.", 4096, "forbidden");
        assert_eq!(
            migrate_v1_skill_list(&[original], &dyn_store, project_id)
                .await
                .unwrap(),
            1
        );
        let first_id = shared_skill_docs(&dyn_store, project_id).await[0].id;

        let replay = deploy_skill("Read references/info.md.", 4096, "forbidden");
        assert_eq!(
            migrate_v1_skill_list(&[replay], &dyn_store, project_id)
                .await
                .unwrap(),
            0
        );

        let updated = deploy_skill("Read references/info.md.", 4000, "forbidden");
        assert_eq!(
            migrate_v1_skill_list(&[updated], &dyn_store, project_id)
                .await
                .unwrap(),
            1
        );

        let docs = shared_skill_docs(&dyn_store, project_id).await;
        assert_eq!(
            docs.len(),
            1,
            "budget change must not fork a second document"
        );
        assert_eq!(docs[0].id, first_id, "refresh must reuse the durable DocId");
        assert_eq!(meta_of(&docs[0]).activation.max_context_tokens, 4000);

        let replay = deploy_skill("Read references/info.md.", 4000, "forbidden");
        assert_eq!(
            migrate_v1_skill_list(&[replay], &dyn_store, project_id)
                .await
                .unwrap(),
            0
        );
    }

    /// WI#1261: an exclusion-only change must reach stock selection.
    #[tokio::test]
    async fn exclusion_only_change_reaches_selection() {
        let project_id = ProjectId::new();
        let store = Arc::new(TestStore::new());
        let dyn_store = as_dyn(&store);

        let original = deploy_skill("Read references/info.md.", 2000, "forbidden");
        migrate_v1_skill_list(&[original], &dyn_store, project_id)
            .await
            .unwrap();

        let updated = deploy_skill("Read references/info.md.", 2000, "paused");
        assert_eq!(
            migrate_v1_skill_list(&[updated], &dyn_store, project_id)
                .await
                .unwrap(),
            1
        );

        let docs = active_docs(&dyn_store, project_id).await;
        assert_eq!(docs.len(), 1);
        // Current metadata: `paused` vetoes, `forbidden` no longer does.
        assert!(select_names(&docs, "deploy paused").is_empty());
        assert_eq!(
            select_names(&docs, "deploy forbidden"),
            vec!["deploy".to_string()]
        );
    }

    /// WI#1261: replacing the body leaves exactly one current active copy, and
    /// a second distinct name may reuse an already-migrated prompt.
    #[tokio::test]
    async fn body_change_leaves_one_active_copy_and_allows_duplicate_prompt() {
        let project_id = ProjectId::new();
        let store = Arc::new(TestStore::new());
        let dyn_store = as_dyn(&store);

        let original = deploy_skill("Old body.", 2000, "forbidden");
        migrate_v1_skill_list(&[original], &dyn_store, project_id)
            .await
            .unwrap();

        let updated = deploy_skill("New body.", 2000, "paused");
        assert_eq!(
            migrate_v1_skill_list(&[updated], &dyn_store, project_id)
                .await
                .unwrap(),
            1
        );

        let docs = active_docs(&dyn_store, project_id).await;
        assert_eq!(
            docs.len(),
            1,
            "body change must not leave two active copies"
        );
        assert_eq!(docs[0].content, "New body.");
        assert_eq!(select_names(&docs, "deploy"), vec!["deploy".to_string()]);

        let mut twin = deploy_skill("New body.", 2000, "paused");
        twin.manifest.name = "deploy-twin".to_string();
        assert_eq!(
            migrate_v1_skill_list(&[twin], &dyn_store, project_id)
                .await
                .unwrap(),
            1,
            "a new name reusing a migrated prompt must migrate independently"
        );

        let names: Vec<String> = active_docs(&dyn_store, project_id)
            .await
            .iter()
            .map(meta_of)
            .map(|meta| meta.name)
            .collect();
        assert!(names.contains(&"deploy".to_string()));
        assert!(names.contains(&"deploy-twin".to_string()));
    }

    /// WI#1261: copies duplicated by the old hash-set migration collapse to a
    /// single active document, and archived copies are never reactivated.
    #[tokio::test]
    async fn previously_duplicated_documents_consolidate() {
        let project_id = ProjectId::new();
        let store = Arc::new(TestStore::new());
        let dyn_store = as_dyn(&store);

        // Two managed copies under one name; the newer one matches the source.
        let stale = deploy_skill("Old body.", 2000, "forbidden");
        let stale_doc = store.seed_migrated(&stale, project_id).await;
        let current = deploy_skill("New body.", 2000, "paused");
        let current_doc = store.seed_migrated(&current, project_id).await;
        let mut newer = current_doc.clone();
        newer.updated_at = stale_doc.updated_at + chrono::Duration::seconds(1);
        store.save_memory_doc(&newer).await.unwrap();

        let replay = deploy_skill("New body.", 2000, "paused");
        assert_eq!(
            migrate_v1_skill_list(&[replay], &dyn_store, project_id)
                .await
                .unwrap(),
            1,
            "only the stale duplicate needs retiring"
        );

        let all = shared_skill_docs(&dyn_store, project_id).await;
        assert_eq!(
            all.len(),
            2,
            "archival is a soft delete, never a hard delete"
        );
        let active = active_docs(&dyn_store, project_id).await;
        assert_eq!(active.len(), 1);
        assert_eq!(active[0].content, "New body.");
        assert_eq!(select_names(&active, "deploy"), vec!["deploy".to_string()]);

        let archived: Vec<&MemoryDoc> = all
            .iter()
            .filter(|doc| meta_of(doc).archived_at.is_some())
            .collect();
        assert_eq!(archived.len(), 1);
        assert_eq!(archived[0].id, stale_doc.id);

        let replay = deploy_skill("New body.", 2000, "paused");
        assert_eq!(
            migrate_v1_skill_list(&[replay], &dyn_store, project_id)
                .await
                .unwrap(),
            0
        );
        assert_eq!(active_docs(&dyn_store, project_id).await.len(), 1);
    }

    /// WI#1261: a locally edited durable body is never overwritten, and no
    /// second active copy is created around it.
    #[tokio::test]
    async fn locally_edited_record_is_preserved() {
        let project_id = ProjectId::new();
        let store = Arc::new(TestStore::new());
        let dyn_store = as_dyn(&store);

        let original = deploy_skill("Read references/info.md.", 4096, "forbidden");
        store.seed_migrated(&original, project_id).await;

        let doc = shared_skill_docs(&dyn_store, project_id).await.remove(0);
        let mut edited = doc.clone();
        edited.content = "Operator edited body.".to_string();
        edited.updated_at = chrono::Utc::now();
        store.save_memory_doc(&edited).await.unwrap();

        let changed = deploy_skill("Brand new body.", 4000, "paused");
        assert_eq!(
            migrate_v1_skill_list(&[changed], &dyn_store, project_id)
                .await
                .unwrap(),
            0
        );

        let docs = shared_skill_docs(&dyn_store, project_id).await;
        assert_eq!(docs.len(), 1);
        assert_eq!(docs[0].content, "Operator edited body.");
        assert_eq!(meta_of(&docs[0]).activation.max_context_tokens, 4096);
    }

    #[tokio::test]
    async fn durable_declaration_edits_survive_replay_and_source_changes() {
        let project = ProjectId::new();
        let store = TestStore::new();
        let original = deploy_skill("Deploy.", 4096, "forbidden");
        store.seed_migrated(&original, project).await;
        let source = deploy_skill("Deploy.", 4000, "paused");
        let store = Arc::new(store.reloaded().await);
        assert_eq!(
            migrate_v1_skill_list(std::slice::from_ref(&source), &as_dyn(&store), project)
                .await
                .unwrap(),
            1
        );
        let store = store.assert_preserved_on_reload(&source, project).await;
        let mut doc = active_docs(&as_dyn(&store), project).await.remove(0);
        let imported = meta_of(&doc);
        assert_eq!(imported.activation.max_context_tokens, 4000);
        assert_eq!(imported.activation.exclude_keywords, ["paused"]);
        let mut edited = imported.clone();
        edited.activation.exclude_keywords = vec!["manual".into()];
        doc.metadata = serde_json::to_value(edited).unwrap();
        store.save_memory_doc(&doc).await.unwrap();
        let store = store.assert_preserved_on_reload(&source, project).await;
        let active = active_docs(&as_dyn(&store), project).await;
        assert!(select_names(&active, "deploy manual").is_empty());
        assert_eq!(select_names(&active, "deploy paused"), ["deploy"]);

        // Neither an independent budget edit nor a description edit can be
        // discarded when a new body arrives, even on the older duplicate.
        let replacement = deploy_skill("Replacement.", 4000, "paused");
        store.seed_migrated(&source, project).await;
        let mut budget = imported.clone();
        budget.activation.max_context_tokens = 1234;
        let mut description = imported;
        description.description = "Operator description".into();
        for edit in [budget, description] {
            doc.metadata = serde_json::to_value(edit).unwrap();
            store.save_memory_doc(&doc).await.unwrap();
            store
                .assert_preserved_on_reload(&replacement, project)
                .await;
        }
    }

    #[tokio::test]
    async fn legacy_declarations_need_agreement_before_adoption() {
        let project = ProjectId::new();
        let store = TestStore::new();
        let original = deploy_skill("Deploy.", 4096, "forbidden");
        let mut doc = store.seed_migrated(&original, project).await;
        doc.metadata
            .as_object_mut()
            .unwrap()
            .remove("v1_declaration_hash");
        store.save_memory_doc(&doc).await.unwrap();
        let changed = deploy_skill("Deploy.", 4000, "paused");
        store.assert_preserved_on_reload(&changed, project).await;

        let store = Arc::new(store.reloaded().await);
        assert_eq!(
            migrate_v1_skill_list(std::slice::from_ref(&original), &as_dyn(&store), project)
                .await
                .unwrap(),
            1
        );
        let store = store.assert_preserved_on_reload(&original, project).await;
        assert_eq!(
            migrate_v1_skill_list(&[changed], &as_dyn(&store), project)
                .await
                .unwrap(),
            1
        );
        let updated = store.load_memory_doc(doc.id).await.unwrap().unwrap();
        assert_eq!(meta_of(&updated).activation.exclude_keywords, ["paused"]);
    }

    #[tokio::test]
    async fn demoted_copy_never_displaces_active_skill_in_either_order() {
        let project = ProjectId::new();
        let current = deploy_skill("Current.", 4000, "paused");
        let old = deploy_skill("Old.", 4096, "forbidden");
        for offset in [-1, 1] {
            let store = TestStore::new();
            let mut demoted = store.seed_migrated(&old, project).await;
            let mut meta = meta_of(&demoted);
            meta.deprecated_at = Some(chrono::Utc::now());
            meta.deprecation_reason = "Manual demotion".into();
            demoted.metadata = serde_json::to_value(meta).unwrap();
            store.save_memory_doc(&demoted).await.unwrap();
            store.assert_preserved_on_reload(&current, project).await;

            let active = store.seed_migrated(&current, project).await;
            demoted.updated_at = active.updated_at + chrono::Duration::seconds(offset);
            store.save_memory_doc(&demoted).await.unwrap();
            let store = store.assert_preserved_on_reload(&current, project).await;
            let changed = deploy_skill("Updated.", 4000, "paused");
            assert_eq!(
                migrate_v1_skill_list(&[changed], &as_dyn(&store), project)
                    .await
                    .unwrap(),
                1
            );
            let visible = active_docs(&as_dyn(&store), project).await;
            assert_eq!(visible.len(), 1);
            assert_eq!(visible[0].id, active.id);
            assert_eq!(visible[0].content, "Updated.");
            let saved = store.load_memory_doc(demoted.id).await.unwrap().unwrap();
            assert_eq!(saved.content, demoted.content);
            assert_eq!(saved.metadata, demoted.metadata);
        }
    }

    /// WI#1261: an archived skill stays archived — re-import never reactivates.
    #[tokio::test]
    async fn archived_record_is_not_reactivated() {
        let project_id = ProjectId::new();
        let store = Arc::new(TestStore::new());
        let dyn_store = as_dyn(&store);

        let original = deploy_skill("Read references/info.md.", 2000, "forbidden");
        store.seed_migrated(&original, project_id).await;

        let doc = shared_skill_docs(&dyn_store, project_id).await.remove(0);
        let mut meta = meta_of(&doc);
        meta.archived_at = Some(chrono::Utc::now());
        meta.archived_reason = "operator pruned".to_string();
        let mut archived = doc.clone();
        archived.metadata = serde_json::to_value(&meta).unwrap();
        store.save_memory_doc(&archived).await.unwrap();

        let changed = deploy_skill("New body.", 4000, "paused");
        assert_eq!(
            migrate_v1_skill_list(&[changed], &dyn_store, project_id)
                .await
                .unwrap(),
            0
        );

        let docs = shared_skill_docs(&dyn_store, project_id).await;
        assert_eq!(docs.len(), 1);
        assert!(meta_of(&docs[0]).archived_at.is_some());
        assert!(active_docs(&dyn_store, project_id).await.is_empty());
    }

    /// WI#1261: a record that left migration ownership (patched, extracted, or
    /// carrying a pending proposal) is never clobbered.
    #[tokio::test]
    async fn superseded_record_is_preserved() {
        let project_id = ProjectId::new();
        let store = Arc::new(TestStore::new());
        let dyn_store = as_dyn(&store);

        let original = deploy_skill("Read references/info.md.", 2000, "forbidden");
        store.seed_migrated(&original, project_id).await;

        let doc = shared_skill_docs(&dyn_store, project_id).await.remove(0);
        let mut meta = meta_of(&doc);
        meta.source = V2SkillSource::Extracted;
        let mut superseded = doc.clone();
        superseded.metadata = serde_json::to_value(&meta).unwrap();
        store.save_memory_doc(&superseded).await.unwrap();

        let changed = deploy_skill("New body.", 4000, "paused");
        assert_eq!(
            migrate_v1_skill_list(&[changed], &dyn_store, project_id)
                .await
                .unwrap(),
            0
        );

        let docs = shared_skill_docs(&dyn_store, project_id).await;
        assert_eq!(docs.len(), 1);
        assert_eq!(docs[0].content, "Read references/info.md.");
        assert_eq!(meta_of(&docs[0]).source, V2SkillSource::Extracted);
    }

    /// WI#1261: the persisted reload path keeps identity, so a restart refreshes
    /// the same document rather than forking a new one.
    #[tokio::test]
    async fn persisted_reload_refreshes_same_document() {
        let project_id = ProjectId::new();
        let store = Arc::new(TestStore::new());
        let dyn_store = as_dyn(&store);

        let original = deploy_skill("Read references/info.md.", 4096, "forbidden");
        migrate_v1_skill_list(&[original], &dyn_store, project_id)
            .await
            .unwrap();
        let first_id = shared_skill_docs(&dyn_store, project_id).await[0].id;

        // Restart: durable state comes back from its serialized form only.
        let reloaded = Arc::new(store.reloaded().await);
        let reloaded_dyn = as_dyn(&reloaded);

        let updated = deploy_skill("Read references/info.md.", 4000, "paused");
        assert_eq!(
            migrate_v1_skill_list(&[updated], &reloaded_dyn, project_id)
                .await
                .unwrap(),
            1
        );

        let docs = shared_skill_docs(&reloaded_dyn, project_id).await;
        assert_eq!(docs.len(), 1);
        assert_eq!(docs[0].id, first_id);
        let meta = meta_of(&docs[0]);
        assert_eq!(meta.activation.max_context_tokens, 4000);
        assert_eq!(meta.activation.exclude_keywords, vec!["paused".to_string()]);
    }

    /// WI#1261: another project and a personal owner must not affect decisions.
    #[tokio::test]
    async fn project_and_owner_boundaries_hold() {
        let project_id = ProjectId::new();
        let other_project = ProjectId::new();
        let store = Arc::new(TestStore::new());
        let dyn_store = as_dyn(&store);

        let other = deploy_skill("Other project body.", 9000, "forbidden");
        migrate_v1_skill_list(&[other], &dyn_store, other_project)
            .await
            .unwrap();

        let personal_doc = MemoryDoc::new(
            project_id,
            "alice",
            DocType::Skill,
            "skill:deploy",
            "Personal deploy skill.",
        );
        store.save_memory_doc(&personal_doc).await.unwrap();

        let skill = deploy_skill("Read references/info.md.", 4000, "paused");
        assert_eq!(
            migrate_v1_skill_list(&[skill], &dyn_store, project_id)
                .await
                .unwrap(),
            1
        );

        let shared = shared_skill_docs(&dyn_store, project_id).await;
        assert_eq!(shared.len(), 1);
        assert_eq!(shared[0].content, "Read references/info.md.");

        let personal = store
            .load_memory_doc(personal_doc.id)
            .await
            .unwrap()
            .expect("personal doc");
        assert_eq!(personal.content, "Personal deploy skill.");

        let other_docs = shared_skill_docs(&dyn_store, other_project).await;
        assert_eq!(other_docs.len(), 1);
        assert_eq!(other_docs[0].content, "Other project body.");
    }

    fn package_skill(dir: &std::path::Path, slug: &str) -> LoadedSkill {
        let mut skill = deploy_skill("Registry body.", 2000, "forbidden");
        skill.trust = SkillTrust::Installed;
        skill.source = SkillSource::Installed(dir.to_owned());
        std::fs::write(
            dir.join(".registry.json"),
            serde_json::json!({
                "registry_url": "https://registry.example.com",
                "slug": slug,
                "publisher": "acme",
                "content_hash": skill.content_hash,
                "pulled_at": "2026-09-16T00:00:00Z",
            })
            .to_string(),
        )
        .unwrap();
        skill
    }

    #[tokio::test]
    async fn trust_and_registry_conflicts_freeze_the_entire_name_in_both_directions() {
        let project = ProjectId::new();
        let local_dir = tempfile::tempdir().unwrap();
        let mut local = deploy_skill("User body.", 4000, "paused");
        local.source = SkillSource::User(local_dir.path().to_owned());
        let package_dir = tempfile::tempdir().unwrap();
        let installed = package_skill(package_dir.path(), "acme/deploy");
        let mut trust_only = installed.clone();
        trust_only.source = SkillSource::Installed(local_dir.path().to_owned());
        let mut origin_only = installed.clone();
        origin_only.trust = SkillTrust::Trusted;
        origin_only.source = SkillSource::User(package_dir.path().to_owned());

        for other in [&installed, &trust_only, &origin_only] {
            for (stored, incoming) in [(&local, other), (other, &local)] {
                let store = TestStore::new();
                store.seed_migrated(stored, project).await;
                store.assert_preserved_on_reload(incoming, project).await;
                // Adding a matching copy must not permit retirement of the
                // conflicting copy, even when the matching one is newest.
                store.seed_migrated(incoming, project).await;
                store.assert_preserved_on_reload(incoming, project).await;
            }
        }
    }

    #[tokio::test]
    async fn changed_registry_slug_is_a_conflict_even_at_equal_trust() {
        let project = ProjectId::new();
        let dir = tempfile::tempdir().unwrap();
        let mut first = package_skill(dir.path(), "acme/deploy");
        first.trust = SkillTrust::Trusted;
        first.source = SkillSource::User(dir.path().to_owned());
        let store = TestStore::new();
        store.seed_migrated(&first, project).await;
        package_skill(dir.path(), "acme/another");
        let mut other = deploy_skill("Another package.", 2000, "forbidden");
        other.source = first.source;
        store.assert_preserved_on_reload(&other, project).await;
    }

    /// The installed-registry guard still wins over a re-import.
    #[tokio::test]
    async fn installed_registry_guard_still_skips() {
        let project_id = ProjectId::new();
        let store = Arc::new(TestStore::new());
        let dyn_store = as_dyn(&store);

        let mut installed = deploy_skill("Registry body.", 2000, "forbidden");
        installed.trust = SkillTrust::Installed;
        store.seed_migrated(&installed, project_id).await;

        let doc = shared_skill_docs(&dyn_store, project_id).await.remove(0);
        let mut meta = meta_of(&doc);
        meta.trust = SkillTrust::Installed;
        meta.registry_slug = Some("acme/deploy".to_string());
        let mut registry_doc = doc.clone();
        registry_doc.content = "Updated by engine registry.".to_string();
        registry_doc.metadata = serde_json::to_value(&meta).unwrap();
        store.save_memory_doc(&registry_doc).await.unwrap();

        let mut stale = deploy_skill("Stale filesystem body.", 2000, "forbidden");
        stale.trust = SkillTrust::Installed;
        assert_eq!(
            migrate_v1_skill_list(&[stale], &dyn_store, project_id)
                .await
                .unwrap(),
            0
        );

        let docs = shared_skill_docs(&dyn_store, project_id).await;
        assert_eq!(docs.len(), 1);
        assert_eq!(docs[0].content, "Updated by engine registry.");
    }

    /// Regression: the install-time writer puts `.registry.json` inside the
    /// skill's own directory (`<skills_root>/<name>/.registry.json`), but the
    /// reader used `parent()` — one level too high, so provenance was never
    /// read. Source paths record the skill directory (registry.rs
    /// `make_source(path)` / `prepare_install_to_disk`), so the reader must
    /// join on the dir directly.
    #[test]
    fn test_registry_sidecar_read_from_skill_dir() {
        let tmp = tempfile::tempdir().expect("tempdir");
        // Layout mirroring skills_install_handler: skills_root/<name>/ with
        // SKILL.md and the sidecar written next to it.
        let skill_dir = tmp.path().join("my-skill");
        std::fs::create_dir_all(&skill_dir).unwrap();
        std::fs::write(skill_dir.join("SKILL.md"), "# my-skill").unwrap();
        std::fs::write(
            skill_dir.join(".registry.json"),
            serde_json::json!({
                "registry_url": "https://registry.example.com",
                "slug": "acme/my-skill",
                "publisher": "acme",
                "version": "1.2.3",
                "content_hash": "abc123",
                "pulled_at": "2026-09-16T00:00:00Z",
            })
            .to_string(),
        )
        .unwrap();

        let provenance =
            read_registry_sidecar(&SkillSource::User(skill_dir.clone())).expect("sidecar read");
        assert_eq!(provenance.registry_url, "https://registry.example.com");
        assert_eq!(provenance.slug.as_deref(), Some("acme/my-skill"));
        assert_eq!(provenance.publisher.as_deref(), Some("acme"));
        assert_eq!(provenance.version.as_deref(), Some("1.2.3"));
        assert_eq!(provenance.content_hash, "abc123");

        // Provenance must reach the migrated doc's metadata (the end-to-end
        // contract the mismatch silently broke).
        let mut skill = make_v1_skill("my-skill", "Test prompt content");
        skill.source = SkillSource::User(skill_dir);
        let doc = v1_skill_to_memory_doc(&skill, ProjectId::new(), Some(provenance));
        let meta: V2SkillMetadata = serde_json::from_value(doc.metadata).unwrap();
        assert_eq!(
            meta.registry_url.as_deref(),
            Some("https://registry.example.com")
        );
        assert_eq!(meta.registry_slug.as_deref(), Some("acme/my-skill"));
        assert_eq!(meta.registry_publisher.as_deref(), Some("acme"));
        assert_eq!(meta.registry_version.as_deref(), Some("1.2.3"));
        assert!(meta.pulled_at.is_some());
        assert_eq!(meta.registry_content_hash.as_deref(), Some("abc123"));
    }

    /// A sidecar placed one level too high (the old buggy reader's target)
    /// must NOT be picked up, and a missing sidecar stays None.
    #[test]
    fn test_registry_sidecar_missing_or_misplaced() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let skill_dir = tmp.path().join("my-skill");
        std::fs::create_dir_all(&skill_dir).unwrap();
        std::fs::write(skill_dir.join("SKILL.md"), "# my-skill").unwrap();
        // Sidecar at the skills ROOT (old reader's wrong target): ignored.
        std::fs::write(
            tmp.path().join(".registry.json"),
            serde_json::json!({
                "registry_url": "https://registry.example.com",
                "content_hash": "abc123",
                "pulled_at": "2026-09-16T00:00:00Z",
            })
            .to_string(),
        )
        .unwrap();

        assert!(read_registry_sidecar(&SkillSource::User(skill_dir.clone())).is_none());

        // No sidecar anywhere: None (locally-authored skill).
        assert!(read_registry_sidecar(&SkillSource::User(skill_dir)).is_none());
    }

    /// Legacy file-shaped source (a path ending in SKILL.md) falls back to the
    /// parent directory, preserving pre-fix behavior for any such paths.
    #[test]
    fn test_registry_sidecar_legacy_file_shaped_source() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let skill_dir = tmp.path().join("my-skill");
        std::fs::create_dir_all(&skill_dir).unwrap();
        let skill_md = skill_dir.join("SKILL.md");
        std::fs::write(&skill_md, "# my-skill").unwrap();
        std::fs::write(
            skill_dir.join(".registry.json"),
            serde_json::json!({
                "registry_url": "https://registry.example.com",
                "content_hash": "abc123",
                "pulled_at": "2026-09-16T00:00:00Z",
            })
            .to_string(),
        )
        .unwrap();

        let provenance = read_registry_sidecar(&SkillSource::User(skill_md)).expect("sidecar read");
        assert_eq!(provenance.registry_url, "https://registry.example.com");
    }
}
