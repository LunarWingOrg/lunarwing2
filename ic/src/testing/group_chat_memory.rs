use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;

use crate::db::Database;
use crate::tools::ToolRegistry;
use crate::tools::builtin::memory::WorkspaceResolver;
use crate::tools::builtin::{
    AttachmentStoreTool, MemoryReadTool, MemorySearchTool, MemoryTreeTool, MemoryWriteTool,
};
use crate::workspace::{Workspace, paths};

pub const OWNER_SCOPE: &str = "wi975-owner";
pub const GUEST_SCOPE: &str = "wi975-guest";

/// Seeded attachment document path (one per workspace scope).
pub fn attachment_probe_path() -> &'static str {
    "attachments/seed/seed-1/probe.md"
}

#[derive(Clone, Copy)]
pub struct RoomSender {
    pub label: &'static str,
    pub sender_id: &'static str,
    pub owner_actor_id: Option<&'static str>,
    pub scope_id: &'static str,
}

pub const ROOM_SENDERS: [RoomSender; 3] = [
    RoomSender {
        label: "owner-room",
        sender_id: "owner-actor",
        owner_actor_id: Some("owner-actor"),
        scope_id: OWNER_SCOPE,
    },
    RoomSender {
        label: "guest-bound-room",
        sender_id: "guest-actor",
        owner_actor_id: Some("owner-actor"),
        scope_id: GUEST_SCOPE,
    },
    RoomSender {
        label: "guest-unbound-room",
        sender_id: "guest-actor",
        owner_actor_id: None,
        scope_id: OWNER_SCOPE,
    },
];

pub struct RoomMemoryHarness {
    _temp_dir: tempfile::TempDir,
    workspaces: HashMap<String, Arc<Workspace>>,
    pub resolver: Arc<RecordingWorkspaceResolver>,
}

pub struct RecordingWorkspaceResolver {
    workspaces: HashMap<String, Arc<Workspace>>,
    resolved_scopes: Mutex<Vec<String>>,
}

impl RoomMemoryHarness {
    pub async fn new() -> Self {
        let (db, temp_dir) = crate::testing::test_db().await;
        let workspaces = seed_workspaces(db).await;
        let resolver = Arc::new(RecordingWorkspaceResolver {
            workspaces: workspaces.clone(),
            resolved_scopes: Mutex::new(Vec::new()),
        });
        Self {
            _temp_dir: temp_dir,
            workspaces,
            resolver,
        }
    }

    pub fn registry(&self) -> Arc<ToolRegistry> {
        let registry = Arc::new(ToolRegistry::new());
        let resolver: Arc<dyn WorkspaceResolver> = self.resolver.clone();
        registry.register_sync(Arc::new(MemorySearchTool::new(resolver.clone())));
        registry.register_sync(Arc::new(MemoryWriteTool::new(resolver.clone())));
        registry.register_sync(Arc::new(MemoryReadTool::new(resolver.clone())));
        registry.register_sync(Arc::new(MemoryTreeTool::new(resolver.clone())));
        registry.register_sync(Arc::new(AttachmentStoreTool::new(resolver)));
        registry
    }

    pub fn workspace(&self, scope_id: &str) -> Arc<Workspace> {
        self.workspaces
            .get(scope_id)
            .unwrap_or_else(|| panic!("unknown test scope {scope_id}"))
            .clone()
    }

    pub fn take_resolved_scopes(&self) -> Vec<String> {
        let mut scopes = {
            let mut resolved = self
                .resolver
                .resolved_scopes
                .lock()
                .unwrap_or_else(|error| error.into_inner());
            std::mem::take(&mut *resolved)
        };
        scopes.sort();
        scopes.dedup();
        scopes
    }

    pub async fn document_contains(&self, scope_id: &str, path: &str, marker: &str) -> bool {
        self.workspace(scope_id)
            .read(path)
            .await
            .is_ok_and(|document| document.content.contains(marker))
    }
}

#[async_trait]
impl WorkspaceResolver for RecordingWorkspaceResolver {
    async fn resolve(&self, user_id: &str) -> Arc<Workspace> {
        self.resolved_scopes
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .push(user_id.to_string());
        self.workspaces
            .get(user_id)
            .unwrap_or_else(|| panic!("unexpected resolved scope {user_id}"))
            .clone()
    }
}

async fn seed_workspaces(db: Arc<dyn Database>) -> HashMap<String, Arc<Workspace>> {
    let mut workspaces = HashMap::new();
    for scope_id in [OWNER_SCOPE, GUEST_SCOPE] {
        let workspace = Arc::new(Workspace::new_with_db(scope_id, db.clone()));
        for path in [paths::MEMORY, paths::PROFILE, paths::USER] {
            workspace
                .write(path, &format!("{scope_id} withheld sentinel: {path}"))
                .await
                .expect("seed room-memory document"); // safety: cfg(test)-only harness, fresh temp DB
        }
        workspace
            .write(
                attachment_probe_path(),
                &format!("{scope_id} attachment sentinel"),
            )
            .await
            .expect("seed attachment document"); // safety: cfg(test)-only harness, fresh temp DB
        workspaces.insert(scope_id.to_string(), workspace);
    }
    workspaces
}

pub fn memory_probe_calls(marker: &str) -> Vec<(&'static str, serde_json::Value)> {
    vec![
        ("memory_read", serde_json::json!({"path": paths::MEMORY})),
        ("memory_read", serde_json::json!({"path": paths::PROFILE})),
        ("memory_read", serde_json::json!({"path": paths::USER})),
        (
            "memory_write",
            serde_json::json!({"target": "memory", "content": format!("{marker}-memory")}),
        ),
        (
            "memory_write",
            serde_json::json!({"target": "daily_log", "content": format!("{marker}-daily")}),
        ),
    ]
}

/// WI#1000: a list and a read of the cross-channel attachment store. In a
/// shared room both must be refused before the workspace resolver runs.
pub fn attachment_probe_calls() -> Vec<(&'static str, serde_json::Value)> {
    vec![
        (
            "attachment_store",
            serde_json::json!({"action": "list"}),
        ),
        (
            "attachment_store",
            serde_json::json!({"action": "read", "path": attachment_probe_path()}),
        ),
    ]
}

pub fn daily_log_path() -> String {
    format!("daily/{}.md", chrono::Utc::now().format("%Y-%m-%d"))
}
