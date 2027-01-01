//! Localhost-only admin endpoints for the coordination pipeline (Phase 3).
//!
//! `docs/proposals/MULTIAGENTTEAMORCHESTRATION_INTEGRATION_PLAN_v2.0.4.0.md`:
//! dedicated endpoints, bound to `127.0.0.1` only — intentionally NOT routed
//! through the authenticated web gateway. Started from `main.rs` when
//! `COORD_ENABLED=true`.
//!
//! All routes require `Authorization: Bearer <COORD_ADMIN_TOKEN>`; the token
//! is compared in constant time and the server refuses to start without one
//! (ISSUE-009). Loopback binding alone is not an authorization boundary on a
//! multi-user host. Agent path values are validated against a conservative
//! length/character policy before touching the store.
//!
//! - `GET  /coord/status`          — all tracked agents
//! - `GET  /coord/status/{agent}`  — single agent
//! - `POST /coord/clear/{agent}`   — reset violations
//! - `POST /coord/disable/{agent}` — manual disable
//! - `POST /coord/enable/{agent}`  — manual enable
//! - `GET  /coord/knowledge`       — knowledge-share ingest drop counters
//! - `GET  /coord/tasks`           — every ledgered coordination task
//! - `GET  /coord/tasks/{id}`      — a single ledgered task
//! - `GET  /coord/tasks/diagnostics` — task applied/drop counters and the
//!   refused-ledger-load counter (WI#1341)

use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::Arc;

use axum::extract::{Path, Request, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::middleware::{self, Next};
use axum::response::Response;
use axum::routing::{get, post};
use axum::{Json, Router};
use secrecy::{ExposeSecret, SecretString};
use serde::Serialize;
use subtle::ConstantTimeEq;

use crate::gate::violation_store::{ViolationStatus, ViolationStore};
#[cfg(test)]
use crate::hooks::MAX_COORD_AGENT_ID_LEN;
use crate::hooks::valid_coordination_agent_id;

/// Default port for the coordination admin server (`COORD_ADMIN_PORT`).
pub const DEFAULT_COORD_ADMIN_PORT: u16 = 18777;

/// Environment variable carrying the admin bearer token.
pub const COORD_ADMIN_TOKEN_ENV: &str = "COORD_ADMIN_TOKEN";

#[derive(Clone)]
struct CoordAdminState {
    store: Arc<ViolationStore>,
    token: SecretString,
    knowledge: Option<Arc<crate::hooks::coordination_knowledge::IngestDiagnostics>>,
    tasks: Option<Arc<crate::hooks::coordination_task::CoordTaskLedger>>,
    task_diagnostics: Option<Arc<crate::hooks::coordination_task::TaskDiagnostics>>,
}

#[derive(Serialize)]
struct AgentStatusView {
    agent: String,
    status: String,
}

#[derive(Serialize)]
struct AllStatusesView {
    agents: Vec<AgentStatusView>,
}

#[derive(Serialize)]
struct ActionView {
    agent: String,
    action: &'static str,
    status: String,
}

#[derive(Serialize)]
struct KnowledgeDropView {
    reason: &'static str,
    count: u64,
}

#[derive(Serialize)]
struct KnowledgeDiagnosticsView {
    dropped: Vec<KnowledgeDropView>,
}

#[derive(Serialize)]
struct TaskRecordView {
    task_id: String,
    owner: String,
    accepter: Option<String>,
    goal: String,
    created_by: String,
    channel: String,
    state: &'static str,
    created_at_secs: u64,
    updated_at_secs: u64,
    reference_url: Option<String>,
    outcome: Option<String>,
}

#[derive(Serialize)]
struct TaskListView {
    tasks: Vec<TaskRecordView>,
}

#[derive(Serialize)]
struct TaskCountView {
    label: &'static str,
    count: u64,
}

#[derive(Serialize)]
struct TaskDiagnosticsView {
    counts: Vec<TaskCountView>,
    /// Body-free pause reason when the ledger file was refused on load.
    ledger_paused: Option<&'static str>,
}

async fn get_knowledge_diagnostics(
    State(state): State<CoordAdminState>,
) -> Json<KnowledgeDiagnosticsView> {
    let dropped = state
        .knowledge
        .as_ref()
        .map(|k| k.drop_counts())
        .unwrap_or_default()
        .into_iter()
        .map(|(reason, count)| KnowledgeDropView { reason, count })
        .collect();
    Json(KnowledgeDiagnosticsView { dropped })
}

fn task_state_label(state: crate::hooks::coordination_task::TaskState) -> &'static str {
    use crate::hooks::coordination_task::TaskState;
    match state {
        TaskState::Offered => "offered",
        TaskState::Accepted => "accepted",
        TaskState::Done => "done",
        TaskState::Dropped => "dropped",
    }
}

fn task_view(record: crate::hooks::coordination_task::TaskRecord) -> TaskRecordView {
    TaskRecordView {
        task_id: record.task_id,
        owner: record.owner,
        accepter: record.accepter,
        goal: record.goal,
        created_by: record.created_by,
        channel: record.channel,
        state: task_state_label(record.state),
        created_at_secs: record.created_at_secs,
        updated_at_secs: record.updated_at_secs,
        reference_url: record.reference_url,
        outcome: record.outcome,
    }
}

/// `GET /coord/tasks` — every ledgered task, ordered by task id.
async fn get_all_tasks(State(state): State<CoordAdminState>) -> Json<TaskListView> {
    let tasks = state
        .tasks
        .as_ref()
        .map(|ledger| ledger.list())
        .unwrap_or_default()
        .into_iter()
        .map(task_view)
        .collect();
    Json(TaskListView { tasks })
}

/// `GET /coord/tasks/{id}` — a single ledgered task.
async fn get_task(
    State(state): State<CoordAdminState>,
    Path(task_id): Path<String>,
) -> Result<Json<TaskRecordView>, StatusCode> {
    if !crate::hooks::coordination_task::valid_task_id(&task_id) {
        return Err(StatusCode::BAD_REQUEST);
    }
    state
        .tasks
        .as_ref()
        .and_then(|ledger| ledger.get(&task_id))
        .map(|record| Json(task_view(record)))
        .ok_or(StatusCode::NOT_FOUND)
}

/// `GET /coord/tasks/diagnostics` — bounded, body-free applied/drop counters,
/// plus the refused ledger-load count and the pause reason (WI#1341). Counts
/// and the reason label only; never task content or file contents.
async fn get_task_diagnostics(State(state): State<CoordAdminState>) -> Json<TaskDiagnosticsView> {
    let counts = state
        .task_diagnostics
        .as_ref()
        .map(|diagnostics| diagnostics.counts())
        .unwrap_or_default()
        .into_iter()
        .map(|(label, count)| TaskCountView { label, count })
        .collect();
    let ledger_paused = state
        .tasks
        .as_ref()
        .and_then(|ledger| ledger.paused_reason())
        .map(|reason| reason.label());
    Json(TaskDiagnosticsView {
        counts,
        ledger_paused,
    })
}

fn status_label(status: &ViolationStatus) -> String {
    match status {
        ViolationStatus::Active => "active".to_string(),
        ViolationStatus::Warning => "warning".to_string(),
        ViolationStatus::FinalWarning => "final_warning".to_string(),
        ViolationStatus::Disabled { until_secs } => {
            if *until_secs == u64::MAX {
                "disabled_manual".to_string()
            } else {
                format!("disabled_until:{until_secs}")
            }
        }
    }
}

/// Conservative agent-ID policy: non-empty, bounded length, and only
/// characters seen in JIDs and local agent names. Rejects control bytes,
/// whitespace, percent-encoding tricks, and store-flooding identifiers.
/// Bearer-token gate for every coordination admin route.
async fn require_auth(
    State(state): State<CoordAdminState>,
    headers: HeaderMap,
    request: Request,
    next: Next,
) -> Result<Response, StatusCode> {
    let authorized = headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "))
        .is_some_and(|provided| {
            bool::from(
                provided
                    .as_bytes()
                    .ct_eq(state.token.expose_secret().as_bytes()),
            )
        });
    if authorized {
        Ok(next.run(request).await)
    } else {
        Err(StatusCode::UNAUTHORIZED)
    }
}

async fn get_all_statuses(State(state): State<CoordAdminState>) -> Json<AllStatusesView> {
    let mut agents: Vec<AgentStatusView> = state
        .store
        .all_statuses()
        .into_iter()
        .map(|(agent, status)| AgentStatusView {
            agent,
            status: status_label(&status),
        })
        .collect();
    agents.sort_by(|a, b| a.agent.cmp(&b.agent));
    Json(AllStatusesView { agents })
}

async fn get_agent_status(
    State(state): State<CoordAdminState>,
    Path(agent): Path<String>,
) -> Result<Json<AgentStatusView>, StatusCode> {
    if !valid_coordination_agent_id(&agent) {
        return Err(StatusCode::BAD_REQUEST);
    }
    Ok(Json(AgentStatusView {
        status: status_label(&state.store.status(&agent)),
        agent,
    }))
}

async fn clear_agent(
    State(state): State<CoordAdminState>,
    Path(agent): Path<String>,
) -> Result<Json<ActionView>, StatusCode> {
    if !valid_coordination_agent_id(&agent) {
        return Err(StatusCode::BAD_REQUEST);
    }
    state.store.clear(&agent);
    tracing::info!(agent = %agent, "coordination admin: violations cleared");
    Ok(Json(ActionView {
        status: status_label(&state.store.status(&agent)),
        agent,
        action: "cleared",
    }))
}

async fn disable_agent(
    State(state): State<CoordAdminState>,
    Path(agent): Path<String>,
) -> Result<Json<ActionView>, StatusCode> {
    if !valid_coordination_agent_id(&agent) {
        return Err(StatusCode::BAD_REQUEST);
    }
    state.store.manual_disable(&agent);
    tracing::info!(agent = %agent, "coordination admin: agent manually disabled");
    Ok(Json(ActionView {
        status: status_label(&state.store.status(&agent)),
        agent,
        action: "disabled",
    }))
}

async fn enable_agent(
    State(state): State<CoordAdminState>,
    Path(agent): Path<String>,
) -> Result<Json<ActionView>, StatusCode> {
    if !valid_coordination_agent_id(&agent) {
        return Err(StatusCode::BAD_REQUEST);
    }
    state.store.manual_enable(&agent);
    tracing::info!(agent = %agent, "coordination admin: agent manually enabled");
    Ok(Json(ActionView {
        status: status_label(&state.store.status(&agent)),
        agent,
        action: "enabled",
    }))
}

/// Router for the coordination admin API (also used by tests).
pub fn coord_admin_router(store: Arc<ViolationStore>, token: SecretString) -> Router {
    coord_admin_router_with_surfaces(store, token, None, None, None)
}

/// Router variant that also serves the knowledge-share ingest diagnostics
/// (`GET /coord/knowledge`). Counts are body-free and monotonic; they carry
/// no room content, sender identities, or credentials.
pub fn coord_admin_router_with_knowledge(
    store: Arc<ViolationStore>,
    token: SecretString,
    knowledge: Arc<crate::hooks::coordination_knowledge::IngestDiagnostics>,
) -> Router {
    coord_admin_router_with_surfaces(store, token, Some(knowledge), None, None)
}

/// [`coord_admin_router_with_knowledge`] plus the task hand-off ledger
/// (`GET /coord/tasks`, `GET /coord/tasks/{id}`) and its counters
/// (`GET /coord/tasks/diagnostics`). Same loopback-only, bearer-token
/// contract as every other coordination admin route.
pub fn coord_admin_router_with_tasks(
    store: Arc<ViolationStore>,
    token: SecretString,
    knowledge: Option<Arc<crate::hooks::coordination_knowledge::IngestDiagnostics>>,
    tasks: Option<Arc<crate::hooks::coordination_task::CoordTaskLedger>>,
    task_diagnostics: Option<Arc<crate::hooks::coordination_task::TaskDiagnostics>>,
) -> Router {
    coord_admin_router_with_surfaces(store, token, knowledge, tasks, task_diagnostics)
}

fn coord_admin_router_with_surfaces(
    store: Arc<ViolationStore>,
    token: SecretString,
    knowledge: Option<Arc<crate::hooks::coordination_knowledge::IngestDiagnostics>>,
    tasks: Option<Arc<crate::hooks::coordination_task::CoordTaskLedger>>,
    task_diagnostics: Option<Arc<crate::hooks::coordination_task::TaskDiagnostics>>,
) -> Router {
    let state = CoordAdminState {
        store,
        token,
        knowledge,
        tasks,
        task_diagnostics,
    };
    let mut router = Router::new()
        .route("/coord/status", get(get_all_statuses))
        .route("/coord/status/{agent}", get(get_agent_status))
        .route("/coord/clear/{agent}", post(clear_agent))
        .route("/coord/disable/{agent}", post(disable_agent))
        .route("/coord/enable/{agent}", post(enable_agent))
        .route("/coord/knowledge", get(get_knowledge_diagnostics))
        .route("/coord/tasks", get(get_all_tasks))
        .route("/coord/tasks/diagnostics", get(get_task_diagnostics))
        .route("/coord/tasks/{task_id}", get(get_task));
    router = router.route_layer(middleware::from_fn_with_state(state.clone(), require_auth));
    router.with_state(state)
}

/// Start the localhost-only coordination admin server.
///
/// Binds `127.0.0.1:{port}` exclusively — never an external interface.
/// Returns the bound address; the server runs on a spawned task for the
/// lifetime of the process.
pub async fn start_coord_admin_server(
    store: Arc<ViolationStore>,
    token: SecretString,
    port: u16,
) -> Result<SocketAddr, std::io::Error> {
    start_coord_admin_server_with_knowledge(store, token, port, None).await
}

/// [`start_coord_admin_server_with_knowledge`] plus the task hand-off ledger
/// and its counters.
pub async fn start_coord_admin_server_with_tasks(
    store: Arc<ViolationStore>,
    token: SecretString,
    port: u16,
    knowledge: Option<Arc<crate::hooks::coordination_knowledge::IngestDiagnostics>>,
    tasks: Option<Arc<crate::hooks::coordination_task::CoordTaskLedger>>,
    task_diagnostics: Option<Arc<crate::hooks::coordination_task::TaskDiagnostics>>,
) -> Result<SocketAddr, std::io::Error> {
    let addr = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), port);
    let listener = tokio::net::TcpListener::bind(addr).await?;
    let bound = listener.local_addr().unwrap_or(addr);
    let app = coord_admin_router_with_surfaces(store, token, knowledge, tasks, task_diagnostics);
    tokio::spawn(async move {
        if let Err(err) = axum::serve(listener, app).await {
            tracing::error!(error = %err, "Coordination admin server stopped unexpectedly");
        }
    });
    tracing::info!(addr = %bound, "Coordination admin server listening (localhost only)");
    Ok(bound)
}

/// [`start_coord_admin_server`] with optional knowledge-share ingest
/// diagnostics; when supplied, `GET /coord/knowledge` reports bounded,
/// body-free drop counters.
pub async fn start_coord_admin_server_with_knowledge(
    store: Arc<ViolationStore>,
    token: SecretString,
    port: u16,
    knowledge: Option<Arc<crate::hooks::coordination_knowledge::IngestDiagnostics>>,
) -> Result<SocketAddr, std::io::Error> {
    let addr = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), port);
    let listener = tokio::net::TcpListener::bind(addr).await?;
    let bound = listener.local_addr().unwrap_or(addr);
    let app = match knowledge {
        Some(diagnostics) => coord_admin_router_with_knowledge(store, token, diagnostics),
        None => coord_admin_router(store, token),
    };
    tokio::spawn(async move {
        if let Err(err) = axum::serve(listener, app).await {
            tracing::error!(error = %err, "Coordination admin server stopped unexpectedly");
        }
    });
    tracing::info!(addr = %bound, "Coordination admin server listening (localhost only)");
    Ok(bound)
}

/// Port from `COORD_ADMIN_PORT`, falling back to [`DEFAULT_COORD_ADMIN_PORT`].
pub fn coord_admin_port_from_env() -> u16 {
    std::env::var("COORD_ADMIN_PORT")
        .ok()
        .and_then(|v| v.trim().parse().ok())
        .unwrap_or(DEFAULT_COORD_ADMIN_PORT)
}

/// Admin bearer token from [`COORD_ADMIN_TOKEN_ENV`].
///
/// Returns `None` when unset or empty; the caller must then skip starting the
/// admin server (fail closed) rather than expose unauthenticated mutations.
pub fn coord_admin_token_from_env() -> Option<SecretString> {
    std::env::var(COORD_ADMIN_TOKEN_ENV)
        .ok()
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
        .map(SecretString::from)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gate::violation_store::ViolationStoreConfig;

    const TEST_TOKEN: &str = "test-coord-admin-token";

    fn test_store() -> Arc<ViolationStore> {
        let dir = std::env::temp_dir().join(format!(
            "coord-admin-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        Arc::new(ViolationStore::new(
            dir.join("violations.json"),
            ViolationStoreConfig {
                max_violations: 2,
                disable_duration_secs: 3600,
                decay_secs: 600,
            },
        ))
    }

    fn authed(client: &reqwest::Client, req: reqwest::RequestBuilder) -> reqwest::RequestBuilder {
        let _ = client;
        req.bearer_auth(TEST_TOKEN)
    }

    #[test]
    fn test_status_labels() {
        assert_eq!(status_label(&ViolationStatus::Active), "active");
        assert_eq!(status_label(&ViolationStatus::Warning), "warning");
        assert_eq!(
            status_label(&ViolationStatus::FinalWarning),
            "final_warning"
        );
        assert_eq!(
            status_label(&ViolationStatus::Disabled {
                until_secs: u64::MAX
            }),
            "disabled_manual"
        );
        assert_eq!(
            status_label(&ViolationStatus::Disabled { until_secs: 42 }),
            "disabled_until:42"
        );
    }

    #[test]
    fn test_valid_agent_id() {
        assert!(valid_coordination_agent_id("agent-1"));
        assert!(valid_coordination_agent_id(
            "luna@conference.example/resource"
        ));
        assert!(valid_coordination_agent_id("a"));
        assert!(!valid_coordination_agent_id(""));
        assert!(!valid_coordination_agent_id(
            &"x".repeat(MAX_COORD_AGENT_ID_LEN + 1)
        ));
        assert!(!valid_coordination_agent_id("bad id"));
        assert!(!valid_coordination_agent_id("bad%20id"));
        assert!(!valid_coordination_agent_id("bad\nid"));
        assert!(!valid_coordination_agent_id("bad?id"));
    }

    #[tokio::test]
    async fn test_admin_server_requires_auth() {
        let store = test_store();
        let addr = match start_coord_admin_server(
            Arc::clone(&store),
            SecretString::from(TEST_TOKEN.to_string()),
            0,
        )
        .await
        {
            Ok(addr) => addr,
            Err(err) => panic!("failed to start admin server: {err}"),
        };
        let base = format!("http://{addr}");
        let client = reqwest::Client::new();

        // Missing credentials: every route rejects.
        for path in [
            "/coord/status",
            "/coord/status/agent-x",
            "/coord/clear/agent-x",
            "/coord/disable/agent-x",
            "/coord/enable/agent-x",
        ] {
            let resp = match client.get(format!("{base}{path}")).send().await {
                Ok(r) => r,
                Err(err) => panic!("GET {path} failed: {err}"),
            };
            assert_eq!(resp.status(), StatusCode::UNAUTHORIZED, "GET {path}");
        }
        let resp = match client
            .post(format!("{base}/coord/disable/agent-x"))
            .send()
            .await
        {
            Ok(r) => r,
            Err(err) => panic!("POST without auth failed: {err}"),
        };
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
        assert!(!store.is_disabled("agent-x"));

        // Wrong token rejects too.
        let resp = match client
            .get(format!("{base}/coord/status"))
            .bearer_auth("wrong-token")
            .send()
            .await
        {
            Ok(r) => r,
            Err(err) => panic!("GET with wrong token failed: {err}"),
        };
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);

        // Authorized calls work.
        let resp = match authed(&client, client.get(format!("{base}/coord/status")))
            .send()
            .await
        {
            Ok(r) => r,
            Err(err) => panic!("authorized GET failed: {err}"),
        };
        assert_eq!(resp.status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn test_admin_server_rejects_bad_agent_ids() {
        let store = test_store();
        let addr = match start_coord_admin_server(
            Arc::clone(&store),
            SecretString::from(TEST_TOKEN.to_string()),
            0,
        )
        .await
        {
            Ok(addr) => addr,
            Err(err) => panic!("failed to start admin server: {err}"),
        };
        let base = format!("http://{addr}");
        let client = reqwest::Client::new();

        // Overlong identifier.
        let long = "x".repeat(MAX_COORD_AGENT_ID_LEN + 1);
        let resp = match authed(&client, client.post(format!("{base}/coord/disable/{long}")))
            .send()
            .await
        {
            Ok(r) => r,
            Err(err) => panic!("POST overlong id failed: {err}"),
        };
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
        // Illegal character (space, percent-encoded).
        let resp = match authed(
            &client,
            client.post(format!("{base}/coord/disable/bad%20id")),
        )
        .send()
        .await
        {
            Ok(r) => r,
            Err(err) => panic!("POST encoded id failed: {err}"),
        };
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    }

    /// `/coord/knowledge` requires bearer auth exactly like every other
    /// coordination admin route: no credentials and a wrong token both reject.
    #[tokio::test]
    async fn test_knowledge_diagnostics_route_requires_auth() {
        let store = test_store();
        let diagnostics =
            Arc::new(crate::hooks::coordination_knowledge::IngestDiagnostics::default());
        let addr = match start_coord_admin_server_with_knowledge(
            Arc::clone(&store),
            SecretString::from(TEST_TOKEN.to_string()),
            0,
            Some(diagnostics),
        )
        .await
        {
            Ok(addr) => addr,
            Err(err) => panic!("failed to start admin server: {err}"),
        };
        let base = format!("http://{addr}");
        let client = reqwest::Client::new();

        let resp = match client.get(format!("{base}/coord/knowledge")).send().await {
            Ok(r) => r,
            Err(err) => panic!("unauthenticated GET /coord/knowledge failed: {err}"),
        };
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);

        let resp = match client
            .get(format!("{base}/coord/knowledge"))
            .bearer_auth("wrong-token")
            .send()
            .await
        {
            Ok(r) => r,
            Err(err) => panic!("wrong-token GET /coord/knowledge failed: {err}"),
        };
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
    }

    /// `/coord/knowledge` reports the four stable, body-free drop counters
    /// in enum declaration order, reflecting the shared diagnostics handle.
    #[tokio::test]
    async fn test_knowledge_diagnostics_route_reports_stable_shape() {
        use crate::hooks::coordination_knowledge::IngestDropReason;

        let store = test_store();
        let diagnostics =
            Arc::new(crate::hooks::coordination_knowledge::IngestDiagnostics::default());
        diagnostics.record_drop(IngestDropReason::NotAllowedPublisher);
        diagnostics.record_drop(IngestDropReason::NotAllowedPublisher);
        diagnostics.record_drop(IngestDropReason::GlobalRateLimited);
        let addr = match start_coord_admin_server_with_knowledge(
            Arc::clone(&store),
            SecretString::from(TEST_TOKEN.to_string()),
            0,
            Some(Arc::clone(&diagnostics)),
        )
        .await
        {
            Ok(addr) => addr,
            Err(err) => panic!("failed to start admin server: {err}"),
        };
        let base = format!("http://{addr}");
        let client = reqwest::Client::new();

        let resp = match authed(&client, client.get(format!("{base}/coord/knowledge")))
            .send()
            .await
        {
            Ok(r) => r,
            Err(err) => panic!("authorized GET /coord/knowledge failed: {err}"),
        };
        assert_eq!(resp.status(), StatusCode::OK);
        let body: serde_json::Value = match resp.json().await {
            Ok(v) => v,
            Err(err) => panic!("invalid JSON from /coord/knowledge: {err}"),
        };
        let dropped = body["dropped"].as_array().cloned().unwrap_or_default();
        let shape: Vec<(String, u64)> = dropped
            .iter()
            .map(|entry| {
                (
                    entry["reason"].as_str().unwrap_or_default().to_string(),
                    entry["count"].as_u64().unwrap_or(u64::MAX),
                )
            })
            .collect();
        assert_eq!(
            shape,
            vec![
                ("invalid_sender".to_string(), 0),
                ("not_allowed_publisher".to_string(), 2),
                ("sender_rate_limited".to_string(), 0),
                ("global_rate_limited".to_string(), 1),
            ]
        );
    }

    fn test_task_ledger(tag: &str) -> Arc<crate::hooks::coordination_task::CoordTaskLedger> {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|elapsed| elapsed.as_nanos())
            .unwrap_or(0);
        let path = std::env::temp_dir().join(format!(
            "coord-admin-tasks-{tag}-{}-{nanos}.json",
            std::process::id()
        ));
        Arc::new(crate::hooks::coordination_task::CoordTaskLedger::new(path))
    }

    #[tokio::test]
    async fn task_routes_require_auth_and_report_ledgered_tasks() {
        use crate::hooks::coordination_task::{TaskApply, parse_task_op};

        let store = test_store();
        let ledger = test_task_ledger("routes");
        let diagnostics = Arc::new(crate::hooks::coordination_task::TaskDiagnostics::default());
        let op = parse_task_op(
            "TASK: NEW | rarity-a2c3d4 | @applejack | ship WI#1081",
            crate::hooks::coordination::DEFAULT_MAX_MESSAGE_LENGTH,
        )
        .expect("test fixture parses");
        assert_eq!(
            ledger.apply("coord@conference.example", "rarity", &op, false),
            TaskApply::Applied
        );

        let addr = match start_coord_admin_server_with_tasks(
            Arc::clone(&store),
            SecretString::from(TEST_TOKEN.to_string()),
            0,
            None,
            Some(Arc::clone(&ledger)),
            Some(Arc::clone(&diagnostics)),
        )
        .await
        {
            Ok(addr) => addr,
            Err(err) => panic!("failed to start admin server: {err}"),
        };
        let base = format!("http://{addr}");
        let client = reqwest::Client::new();

        // Unauthenticated reads must reject.
        for path in [
            "/coord/tasks",
            "/coord/tasks/rarity-a2c3d4",
            "/coord/tasks/diagnostics",
        ] {
            let resp = match client.get(format!("{base}{path}")).send().await {
                Ok(resp) => resp,
                Err(err) => panic!("unauthenticated GET {path} failed: {err}"),
            };
            assert_eq!(resp.status(), StatusCode::UNAUTHORIZED, "path {path}");
        }

        let resp = match authed(&client, client.get(format!("{base}/coord/tasks")))
            .send()
            .await
        {
            Ok(resp) => resp,
            Err(err) => panic!("authorized GET /coord/tasks failed: {err}"),
        };
        assert_eq!(resp.status(), StatusCode::OK);
        let body: serde_json::Value = match resp.json().await {
            Ok(value) => value,
            Err(err) => panic!("invalid JSON from /coord/tasks: {err}"),
        };
        let tasks = body["tasks"].as_array().cloned().unwrap_or_default();
        assert_eq!(tasks.len(), 1);
        assert_eq!(tasks[0]["task_id"].as_str(), Some("rarity-a2c3d4"));
        assert_eq!(tasks[0]["state"].as_str(), Some("offered"));
        assert_eq!(tasks[0]["owner"].as_str(), Some("applejack"));

        let resp = match authed(
            &client,
            client.get(format!("{base}/coord/tasks/rarity-a2c3d4")),
        )
        .send()
        .await
        {
            Ok(resp) => resp,
            Err(err) => panic!("authorized GET /coord/tasks/{{id}} failed: {err}"),
        };
        assert_eq!(resp.status(), StatusCode::OK);

        // Unknown id is a 404; a malformed id never reaches the ledger.
        let resp = match authed(
            &client,
            client.get(format!("{base}/coord/tasks/rarity-a2c3d4x")),
        )
        .send()
        .await
        {
            Ok(resp) => resp,
            Err(err) => panic!("authorized GET malformed task id failed: {err}"),
        };
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
        let resp = match authed(
            &client,
            client.get(format!("{base}/coord/tasks/other-a2c3d4")),
        )
        .send()
        .await
        {
            Ok(resp) => resp,
            Err(err) => panic!("authorized GET unknown task id failed: {err}"),
        };
        assert_eq!(resp.status(), StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn test_admin_server_status_and_actions() {
        let store = test_store();
        store.record_violation("agent-x", "r", "hook", "chan");
        let addr = match start_coord_admin_server(
            Arc::clone(&store),
            SecretString::from(TEST_TOKEN.to_string()),
            0,
        )
        .await
        {
            Ok(addr) => addr,
            Err(err) => panic!("failed to start admin server: {err}"),
        };
        let base = format!("http://{addr}");
        let client = reqwest::Client::new();

        let resp = match authed(&client, client.get(format!("{base}/coord/status")))
            .send()
            .await
        {
            Ok(r) => r,
            Err(err) => panic!("GET /coord/status failed: {err}"),
        };
        assert_eq!(resp.status(), StatusCode::OK);
        let body: serde_json::Value = match resp.json().await {
            Ok(v) => v,
            Err(err) => panic!("invalid JSON from /coord/status: {err}"),
        };
        assert_eq!(body["agents"][0]["agent"], "agent-x");
        assert_eq!(body["agents"][0]["status"], "warning");

        let resp = match authed(&client, client.get(format!("{base}/coord/status/agent-x")))
            .send()
            .await
        {
            Ok(r) => r,
            Err(err) => panic!("GET /coord/status/agent-x failed: {err}"),
        };
        assert_eq!(resp.status(), StatusCode::OK);

        // Second strike disables (max_violations = 2).
        store.record_violation("agent-x", "r2", "hook", "chan");
        let resp = match authed(&client, client.get(format!("{base}/coord/status/agent-x")))
            .send()
            .await
        {
            Ok(r) => r,
            Err(err) => panic!("GET after disable failed: {err}"),
        };
        let body: serde_json::Value = match resp.json().await {
            Ok(v) => v,
            Err(err) => panic!("invalid JSON after disable: {err}"),
        };
        assert!(
            body["status"]
                .as_str()
                .unwrap_or_default()
                .starts_with("disabled")
        );

        // Clear re-enables.
        let resp = match authed(&client, client.post(format!("{base}/coord/clear/agent-x")))
            .send()
            .await
        {
            Ok(r) => r,
            Err(err) => panic!("POST /coord/clear failed: {err}"),
        };
        let body: serde_json::Value = match resp.json().await {
            Ok(v) => v,
            Err(err) => panic!("invalid JSON from clear: {err}"),
        };
        assert_eq!(body["status"], "active");

        // Manual disable/enable round-trip.
        let _ = authed(
            &client,
            client.post(format!("{base}/coord/disable/agent-y")),
        )
        .send()
        .await;
        assert!(store.is_disabled("agent-y"));
        let _ = authed(&client, client.post(format!("{base}/coord/enable/agent-y")))
            .send()
            .await;
        assert!(!store.is_disabled("agent-y"));
    }

    #[tokio::test]
    async fn task_diagnostics_route_reports_a_refused_ledger_load() {
        use crate::hooks::coordination_task::{LOAD_FAILURE_LABEL, TaskApply, parse_task_op};

        let store = test_store();
        let ledger = test_task_ledger("paused-diagnostics");
        let path = ledger.path().to_path_buf();
        std::fs::write(&path, "{\"tasks\": {\"a\": ").expect("test fixture writes");
        let paused = Arc::new(crate::hooks::coordination_task::CoordTaskLedger::new(
            path.clone(),
        ));
        let diagnostics = Arc::new(crate::hooks::coordination_task::TaskDiagnostics::default());
        diagnostics.record_load_failure();
        let op = parse_task_op(
            "TASK: NEW | rarity-a2c3d4 | @applejack | ship WI#1341",
            crate::hooks::coordination::DEFAULT_MAX_MESSAGE_LENGTH,
        )
        .expect("test fixture parses");
        assert_eq!(
            paused.apply("coord@conference.example", "rarity", &op, false),
            TaskApply::Ignored(crate::hooks::coordination_task::TaskDropReason::LedgerUnavailable)
        );

        let addr = match start_coord_admin_server_with_tasks(
            Arc::clone(&store),
            SecretString::from(TEST_TOKEN.to_string()),
            0,
            None,
            Some(Arc::clone(&paused)),
            Some(Arc::clone(&diagnostics)),
        )
        .await
        {
            Ok(addr) => addr,
            Err(err) => panic!("failed to start admin server: {err}"),
        };
        let client = reqwest::Client::new();
        let resp = match authed(
            &client,
            client.get(format!("http://{addr}/coord/tasks/diagnostics")),
        )
        .send()
        .await
        {
            Ok(resp) => resp,
            Err(err) => panic!("authorized GET /coord/tasks/diagnostics failed: {err}"),
        };
        assert_eq!(resp.status(), StatusCode::OK);
        let body: serde_json::Value = match resp.json().await {
            Ok(value) => value,
            Err(err) => panic!("invalid JSON from /coord/tasks/diagnostics: {err}"),
        };
        // Body-free: the pause reason and the counter, never file contents.
        assert_eq!(body["ledger_paused"].as_str(), Some("ledger_corrupt"));
        let counts = body["counts"].as_array().cloned().unwrap_or_default();
        let load_failures = counts
            .iter()
            .find(|entry| entry["label"].as_str() == Some(LOAD_FAILURE_LABEL))
            .and_then(|entry| entry["count"].as_u64());
        assert_eq!(load_failures, Some(1));
        let unavailable = counts
            .iter()
            .find(|entry| entry["label"].as_str() == Some("ledger_unavailable"))
            .and_then(|entry| entry["count"].as_u64());
        assert_eq!(unavailable, Some(0));
        // The refused file is still exactly what the operator needs to recover.
        assert_eq!(
            std::fs::read_to_string(&path).expect("refused file is readable"),
            "{\"tasks\": {\"a\": "
        );
    }
}
