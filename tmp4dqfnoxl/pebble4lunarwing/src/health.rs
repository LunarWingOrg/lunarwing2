use std::convert::Infallible;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use http::Response;
use hyper::body::Bytes;
use hyper::service::service_fn;
use hyper::{Method, Request};
use hyper_util::rt::TokioIo;
use tokio::net::TcpListener;

use crate::protocol::WORKER_VERSION;

pub struct WorkerState {
    worker_id: String,
    ready: AtomicBool,
    connections: AtomicUsize,
    start_time: Instant,
    runner_state_file: Option<PathBuf>,
}

impl WorkerState {
    pub fn new(worker_id: &str) -> Self {
        Self {
            worker_id: worker_id.to_string(),
            ready: AtomicBool::new(false),
            connections: AtomicUsize::new(0),
            start_time: Instant::now(),
            runner_state_file: std::env::var_os("LUNARWING_TASK_RUNNER_STATE_FILE")
                .filter(|value| !value.is_empty())
                .map(PathBuf::from),
        }
    }

    pub fn set_ready(&self, ready: bool) {
        self.ready.store(ready, Ordering::Relaxed);
    }

    pub fn increment_connections(&self) {
        self.connections.fetch_add(1, Ordering::Relaxed);
    }

    pub fn decrement_connections(&self) {
        self.connections.fetch_sub(1, Ordering::Relaxed);
    }

    fn runner_is_fresh(&self) -> bool {
        let Some(path) = &self.runner_state_file else {
            return true;
        };
        let Ok(body) = std::fs::read_to_string(path) else {
            return false;
        };
        let Ok(value) = serde_json::from_str::<serde_json::Value>(&body) else {
            return false;
        };
        let Some(stamp) = value["heartbeat_at"].as_f64() else {
            return false;
        };
        let Ok(now) = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|duration| duration.as_secs_f64())
        else {
            return false;
        };
        let age = now - stamp;
        value["ready"] == true && (-5.0..=30.0).contains(&age)
    }

    fn is_ready(&self) -> bool {
        self.ready.load(Ordering::Relaxed) && self.runner_is_fresh()
    }
}

/// Resolve the health listener's address (WI#1131).
///
/// `/health` and `/ready` are unauthenticated and disclose the worker
/// version, worker id, and task-runner readiness decomposition, so the
/// listener must never default to a routable bind: every peer on the
/// tenant's worker egress network is L2-switched to it and the per-tenant
/// forward chain never sees that traffic. `HEALTH_BIND_HOST` exists so an
/// operator can opt in deliberately, and its default is container loopback
/// — which is what the image `HEALTHCHECK` and every in-image consumer
/// already use.
///
/// WI#1145: the refusal is the *only* backstop for the tenant-writable
/// `pebble.env`, so it is applied through one funnel: every path out of this
/// function returns the result of [`checked_bind_addr`], which re-validates
/// the resolved address. An early `return` added above it therefore cannot
/// publish a routable listener — the address is checked on the way out, not
/// at one point in the middle.
pub fn bind_addr(health_port: u16) -> SocketAddr {
    let raw = std::env::var("HEALTH_BIND_HOST").ok();
    // An unusable value falls back to loopback, which is the safe direction but
    // must not be silent: an operator who sets a hostname expects it to take
    // effect and would otherwise get a loopback listener with no diagnostic.
    if let Some(value) = raw.as_deref().map(str::trim).filter(|v| !v.is_empty()) {
        if value.parse::<std::net::IpAddr>().is_err() {
            eprintln!("[health] ignoring unusable HEALTH_BIND_HOST={value:?}; binding loopback");
        }
    }
    checked_bind_addr(bind_addr_for(raw.as_deref(), health_port))
}

/// Enforce the routable-bind refusal on a resolved address (WI#1143, WI#1145).
///
/// No static check can close this: the source pin reads source, the env pin
/// reads the image, and the production value arrives in a tenant-writable
/// `pebble.env` outside the lane entirely. Refusing here — on the resolved
/// address rather than at one statement in the caller — means the refusal
/// covers "the resolver's default became routable" as well as "the operator
/// set a routable variable", and no early return can bypass it.
fn checked_bind_addr(addr: SocketAddr) -> SocketAddr {
    if addr.ip().is_loopback() {
        return addr;
    }
    if routable_publish_opted_in(
        std::env::var("HEALTH_BIND_HOST_ALLOW_ROUTABLE")
            .ok()
            .as_deref(),
    ) {
        eprintln!("[health] HEALTH_BIND_HOST publishes the unauthenticated listener on {addr}");
        return addr;
    }
    eprintln!(
        "[health] refusing to publish the unauthenticated listener on {addr}: \
         every peer on the tenant's worker egress network is L2-switched \
         straight to it and the per-tenant forward chain never sees that \
         traffic (WI#1131). Unset HEALTH_BIND_HOST to bind container \
         loopback, or set HEALTH_BIND_HOST_ALLOW_ROUTABLE=1 to opt in."
    );
    std::process::exit(1);
}

fn routable_publish_opted_in(raw: Option<&str>) -> bool {
    raw.is_some_and(|value| value == "1")
}

fn bind_addr_for(host: Option<&str>, health_port: u16) -> SocketAddr {
    let ip = host
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .and_then(|value| value.parse::<std::net::IpAddr>().ok())
        .unwrap_or(std::net::IpAddr::from([127, 0, 0, 1]));
    SocketAddr::new(ip, health_port)
}

pub async fn serve(
    addr: SocketAddr,
    state: Arc<WorkerState>,
) -> Result<(), Box<dyn std::error::Error>> {
    let listener = TcpListener::bind(addr).await?;
    eprintln!("[health] listening on http://{addr}");
    serve_listener(listener, state).await
}

async fn serve_listener(
    listener: TcpListener,
    state: Arc<WorkerState>,
) -> Result<(), Box<dyn std::error::Error>> {
    loop {
        let (stream, _) = listener.accept().await?;
        let state = Arc::clone(&state);
        tokio::spawn(async move {
            let io = TokioIo::new(stream);
            let service = service_fn(move |req| {
                let state = Arc::clone(&state);
                async move { handle_request(req, &state) }
            });
            let _ = hyper::server::conn::http1::Builder::new()
                .serve_connection(io, service)
                .await;
        });
    }
}

#[allow(clippy::unnecessary_wraps, clippy::needless_pass_by_value)]
fn handle_request(
    req: Request<hyper::body::Incoming>,
    state: &WorkerState,
) -> Result<Response<http_body_util::Full<Bytes>>, Infallible> {
    use http::StatusCode;

    if req.method() != Method::GET {
        return Ok(response(
            StatusCode::METHOD_NOT_ALLOWED,
            Bytes::from_static(b"Method Not Allowed"),
        ));
    }

    match req.uri().path() {
        "/health" => {
            let healthy = state.runner_state_file.is_none() || state.is_ready();
            let body = serde_json::json!({
                "status": if healthy { "ok" } else { "not_ready" },
                "uptime_seconds": state.start_time.elapsed().as_secs(),
                "worker_id": state.worker_id,
                "version": WORKER_VERSION,
                "mode": "websocket",
            });
            Ok(json_response(
                if healthy {
                    StatusCode::OK
                } else {
                    StatusCode::SERVICE_UNAVAILABLE
                },
                &body,
            ))
        }
        "/ready" => {
            let ready = state.is_ready();
            let connections = state.connections.load(Ordering::Relaxed);
            let body = serde_json::json!({
                "ready": ready,
                "connections": connections,
            });
            let status = if ready {
                StatusCode::OK
            } else {
                StatusCode::SERVICE_UNAVAILABLE
            };
            Ok(json_response(status, &body))
        }
        _ => Ok(response(
            StatusCode::NOT_FOUND,
            Bytes::from_static(b"Not Found"),
        )),
    }
}

fn response(status: http::StatusCode, body: Bytes) -> Response<http_body_util::Full<Bytes>> {
    let mut response = Response::new(http_body_util::Full::new(body));
    *response.status_mut() = status;
    response
}

fn json_response(
    status: http::StatusCode,
    body: &serde_json::Value,
) -> Response<http_body_util::Full<Bytes>> {
    let mut response = response(status, Bytes::from(body.to_string()));
    response.headers_mut().insert(
        http::header::CONTENT_TYPE,
        http::HeaderValue::from_static("application/json"),
    );
    response
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn health_bind_defaults_to_loopback() {
        // WI#1131: the unauthenticated listener must not reach the tenant's
        // worker egress network unless an operator opts in.
        let addr = bind_addr_for(None, 8443);
        assert!(addr.ip().is_loopback(), "{addr}");
        assert_eq!(addr.port(), 8443);
    }

    #[test]
    fn health_bind_honours_an_explicit_loopback_host() {
        let addr = bind_addr_for(Some("127.0.0.2"), 9443);
        assert!(addr.ip().is_loopback(), "{addr}");
        assert_eq!(addr.port(), 9443);
    }

    #[test]
    fn health_bind_falls_back_to_loopback_on_an_unusable_host() {
        for host in ["", "   ", "not-an-ip", "0.0.0.0.example"] {
            let addr = bind_addr_for(Some(host), 8443);
            assert!(addr.ip().is_loopback(), "{host}: {addr}");
        }
    }

    #[test]
    fn routable_publish_requires_an_explicit_opt_in() {
        // WI#1143: the startup refusal must not be defeated by a stray value;
        // only the exact opt-in token opens it.
        assert!(routable_publish_opted_in(Some("1")));
        for value in [
            None,
            Some(""),
            Some("0"),
            Some("true"),
            Some("yes"),
            Some(" 1"),
        ] {
            assert!(!routable_publish_opted_in(value), "{value:?}");
        }
    }

    #[test]
    fn checked_bind_addr_passes_loopback_through_unchanged() {
        // WI#1145: the refusal funnels every resolved address, so the
        // loopback case must stay a pass-through — that is the shape the
        // image HEALTHCHECK and every in-image consumer rely on.
        for addr in [
            SocketAddr::new(std::net::IpAddr::from([127, 0, 0, 1]), 8443),
            SocketAddr::new(std::net::IpAddr::from([127, 0, 0, 2]), 9443),
            SocketAddr::new(std::net::IpAddr::V6(std::net::Ipv6Addr::LOCALHOST), 8443),
        ] {
            assert_eq!(checked_bind_addr(addr), addr);
        }
    }

    #[tokio::test]
    async fn http_health_refuses_a_missing_runner_heartbeat() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind health");
        let addr = listener.local_addr().expect("health address");
        let state = Arc::new(WorkerState {
            worker_id: "http-probe".to_string(),
            ready: AtomicBool::new(true),
            connections: AtomicUsize::new(0),
            start_time: Instant::now(),
            runner_state_file: Some(
                std::env::temp_dir().join(format!("pbr-missing-http-{}", std::process::id())),
            ),
        });
        let server = tokio::spawn(async move { serve_listener(listener, state).await.is_ok() });
        for path in ["/health", "/ready"] {
            let mut stream = tokio::net::TcpStream::connect(addr)
                .await
                .expect("connect health");
            stream
                .write_all(
                    format!("GET {path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
                        .as_bytes(),
                )
                .await
                .expect("send probe");
            let mut reply = String::new();
            tokio::time::timeout(
                std::time::Duration::from_secs(2),
                stream.read_to_string(&mut reply),
            )
            .await
            .expect("probe deadline")
            .expect("probe response");
            assert!(reply.starts_with("HTTP/1.1 503"), "{reply}");
        }
        server.abort();
    }

    #[test]
    fn runner_heartbeat_is_required_when_configured() {
        let path = std::env::temp_dir().join(format!("pbr-health-{}.json", std::process::id()));
        let state = WorkerState {
            worker_id: "test".to_string(),
            ready: AtomicBool::new(true),
            connections: AtomicUsize::new(0),
            start_time: Instant::now(),
            runner_state_file: Some(path.clone()),
        };
        assert!(!state.is_ready());
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("clock")
            .as_secs_f64();
        std::fs::write(
            &path,
            serde_json::to_vec(&serde_json::json!({
                "ready": true,
                "heartbeat_at": now,
            }))
            .expect("state json"),
        )
        .expect("write state");
        assert!(state.is_ready());
        std::fs::write(
            &path,
            serde_json::to_vec(&serde_json::json!({
                "ready": true,
                "heartbeat_at": now - 31.0,
            }))
            .expect("state json"),
        )
        .expect("write stale state");
        assert!(!state.is_ready());
        std::fs::write(
            &path,
            serde_json::to_vec(&serde_json::json!({
                "ready": true,
                "heartbeat_at": now + 6.0,
            }))
            .expect("state json"),
        )
        .expect("write future state");
        assert!(!state.is_ready());
        std::fs::remove_file(path).ok();
    }
}
