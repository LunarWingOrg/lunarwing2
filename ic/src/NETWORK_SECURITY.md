# LunarWing Network Security Reference

This document catalogs every network-facing surface in LunarWing, its authentication mechanism, bind address, security controls, and known findings. Use this as the authoritative reference during code reviews that touch network-facing code.

**Last updated:** 2026-11-15 (NetBird managed resolver and `wt0`-only DNS, WI#695)

---

## Threat Model

LunarWing operates across four trust boundaries:

| Boundary | Trust Level | Examples |
|----------|------------|---------|
| **Local user** | Fully trusted | In-process REPL, CLI commands, Unix-socket REPL clients (`lunarwing repl`) |
| **Gateway client** | Authenticated (bearer token) | Web UI in a browser and Wingtip, the terminal client (`tui/`), over HTTP + SSE; the gateway is loopback-bound by default, but multi-tenant gateways can listen on every interface (below). Browsers are additionally subject to CORS, Origin validation, CSRF protections |
| **Docker containers** | Untrusted (sandboxed) | Worker containers executing user jobs; isolated via per-job tokens, allowlisted egress, dropped capabilities |
| **External services** | Untrusted | Webhook senders (XMPP bridge); authenticated via shared secret |

**Key assumptions:**

- The local machine is single-user. The web gateway and OAuth listener bind to loopback and do not defend against other local users.
- **Multi-tenant hosts break that assumption.** Every tenant runs as its own uid on one host, so other local users exist: each tenant gateway's loopback port is reachable from every other tenant uid, and the bearer token is the only barrier between them. A tenant gateway can also listen on every interface (`lunarwing-mt-admin.sh add-tenant ... --gateway-host 0.0.0.0`, or a preserved `GATEWAY_HOST`), which is how NetBird peers reach it. Keep the host firewall closed to the gateway ports on the LAN side: on any interface the firewall leaves open, the bearer token is again the only barrier, and there is no TLS (F-2). Rebind a tenant to `127.0.0.1` only if nothing reaches it from another host, including over NetBird. Local clients use loopback URLs and check the listening socket's owner uid before sending a token (the TUI and `tui-access` do), because another uid can bind the port while the daemon restarts.
- Docker containers are adversarial. A compromised container should not be able to access other jobs, exfiltrate secrets, or reach the host network beyond the orchestrator API.
- Webhook senders must prove knowledge of the shared secret. The secret is never transmitted in the clear by LunarWing itself.
- MCP server URLs are operator-configured and treated as trusted destinations (see [MCP Client](#mcp-client)).

---

## Network Surface Inventory

| Listener | Default Port | Default Bind | Auth Mechanism | Config Env Var | Source |
|----------|-------------|-------------|----------------|----------------|--------|
| Web Gateway | 3000 | `127.0.0.1` | Bearer token (constant-time) | `GATEWAY_HOST`, `GATEWAY_PORT`, `GATEWAY_AUTH_TOKEN` | `server.rs` — `start_server()` |
| HTTP Webhook Server | 8080 | `0.0.0.0` | Shared secret (body field) | `HTTP_HOST`, `HTTP_PORT`, `HTTP_WEBHOOK_SECRET` | `webhook_server.rs` — `start()` |
| Orchestrator Internal API | 50051 | `127.0.0.1` (macOS/Win) / `0.0.0.0` (Linux) | Per-job bearer token (constant-time) | `ORCHESTRATOR_PORT` | `api.rs` — `OrchestratorApi::start()` |
| OAuth Callback Listener | 9876 | `127.0.0.1` | None (ephemeral, 5-min timeout) | N/A (hardcoded) | `oauth_defaults.rs` — `bind_callback_listener()` |
| Sandbox HTTP Proxy | OS-assigned (ephemeral) | `127.0.0.1` | None (loopback only) | N/A (auto-assigned) | `proxy/http.rs` — `SandboxProxy::start()` |

---

## 1. Web Gateway

**Source:** `src/channels/web/server.rs`, `src/channels/web/auth.rs`

### Bind Address

Configurable via `GATEWAY_HOST` (default `127.0.0.1`) and `GATEWAY_PORT` (default `3000`). The gateway is designed as a local-first, single-user service.

On multi-tenant hosts each tenant has its own gateway on its ports-registry port. mt-admin renders `GATEWAY_HOST=127.0.0.1` unless `--gateway-host` is given (for example `0.0.0.0`, the bind NetBird peers use) or an existing value is preserved; see the multi-tenant assumption under [Threat Model](#threat-model) and the 0.0.0.0 note in `docs/ops/MULTITENANCY-PRODUCTION.md`.

**Reference:** `src/config.rs` — `gateway_host` default (`"127.0.0.1"`), `gateway_port` default (`3000`)

### Authentication

Bearer token middleware applied to all `/api/*` routes via `route_layer`. Token checked in two locations:

1. `Authorization: Bearer <token>` header (primary)
2. `?token=<token>` query parameter (fallback for SSE `EventSource` which cannot set headers)

Both paths use **constant-time comparison** via `subtle::ConstantTimeEq` (`ct_eq`).

**Reference:** `src/channels/web/auth.rs` — `auth_middleware()`, header check and query-param fallback both use `ct_eq`

Each gateway accepts a single owner token. The daemon uses `GATEWAY_AUTH_TOKEN`
if set, otherwise a saved token or a random hex token generated at startup.
Daemon startup rejects a non-empty `GATEWAY_USER_TOKENS` value, even when the
gateway is disabled or an owner token is configured. Unset the unsupported
setting before restarting; the error does not include any token values.

### Owner-only cron worker recovery (WI#325 / MR !1531)

`GET/POST /api/workers/{worker}/cron` lives on the authenticated gateway
router. The handler compares `AuthenticatedUser.user_id` with
`GatewayState.owner_id` before any worker/manager lookup, then invokes the
manager's independent mission-owner gate. POST accepts only a typed
`pause|resume|status` action and rejects unknown JSON fields; callers cannot
choose their identity. Query-string bearer tokens are not accepted on this
route. Existing CORS/body limits apply, and waits are bounded to 10 seconds.
Enqueue and status-reply are separate phases within that budget: if the
command was accepted by the supervisor queue but not confirmed in time, the
route answers `202 Accepted` (`queued: true`) rather than a misleading 504 —
the mutation may already be applied or still queued, so re-query status
before retrying (pause/resume are idempotent; a repeated resume resets the
circuit breaker again and writes a duplicate audit row). 504 means the
command never entered the queue. Lifecycle audit rows record the origin
(`owner_api` here versus `owner_tool` for the `cron_mission` LLM tool) and a
`durable` flag (WI#371): pause/resume state writes retry with bounded
backoff, and a write that exhausts its budget is reported on the mission
status (`durability_error`, top-level `durable: false` on this route) instead
of being claimed as durable — a 200 with `durable: false` means the applied
state would be lost on restart. The route works independently of Engine V1/V2
and creates no tool/worker credential bypass. See `handlers/cron_workers.rs`
and the cron-mode design doc.

### Unauthenticated Routes

| Route | Purpose | Response |
|-------|---------|----------|
| `/api/health` | Health check endpoint | `{"status":"healthy","channel":"gateway"}` — no version, uptime, or fingerprinting data |
| `/` | Static HTML (embedded) | Single-page app shell |
| `/style.css` | Static CSS (embedded) | Stylesheet |
| `/app.js` | Static JS (embedded) | Client-side app |

### CORS Policy

Restricted to a two-origin allowlist (not browser same-origin policy, but a CORS allowlist that achieves equivalent protection):

- `http://<bind_ip>:<bind_port>`
- `http://localhost:<bind_port>`

Allowed methods: `GET`, `POST`, `PUT`, `DELETE`. Allowed headers: `Content-Type`, `Authorization`. Credentials allowed.

**Reference:** `src/channels/web/server.rs` — `CorsLayer::new()` block

### WebSocket Origin Validation

The `/api/chat/ws` endpoint has two layers of protection:

1. **Bearer token auth** — the route is inside the `protected` router with `route_layer`, so `auth_middleware` runs before the handler. The token is passed via the `Authorization: Bearer` header on the HTTP upgrade request (not via query parameter).

2. **Origin header validation** (inside the handler) as a defense-in-depth guard against cross-site WebSocket hijacking (CSWSH):
   - Origin header is **required** — missing Origin returns 403 (browsers always send it for WS upgrades; absence implies a non-browser client)
   - Origin host is extracted by stripping scheme and port, then compared **exactly** against `localhost`, `127.0.0.1`, and `[::1]`
   - Partial matches like `localhost.evil.com` are rejected because the check extracts the host portion before the first `:` or `/`

**Reference:** `src/channels/web/server.rs` — `chat_ws_handler()` (origin validation block)

### Rate Limiting

Chat and voice use **per-user** sliding windows (`PerUserRateLimiter`, keyed by the authenticated `user_id`, not by IP or by credential). The window sizes are `CHAT_RATE_LIMIT` and `VOICE_RATE_LIMIT` in `src/channels/web/mod.rs`; `GET /api/chat/capabilities` advertises them.

| Bucket | Routes | Window |
|--------|--------|--------|
| Chat | `POST /api/chat/send` (messages and the `/interrupt`, `/stop`, `/steer` controls) and `POST /v1/chat/completions` | **30 requests per 60 s** per user |
| Voice | `POST /api/voice/transcribe` and `POST /api/voice/synthesize` together | **10 requests per 60 s** per user; the slot is taken before the handler checks that voice is configured and before validation |

A user's buckets are shared by all of that user's clients (web UI, TUI, desktop) and every token that authenticates as that user, so one client can exhaust the budget of the others. Not rate-limited: `POST /api/chat/approval`, `auth-token`, `auth-cancel`, the read routes (`events`, `history`, `threads`, `pending-gates`, `capabilities`, `GET /api/voice/status`) and WebSocket messages.

**Reference:** `src/channels/web/server.rs` — `PerUserRateLimiter`, `chat_send_handler()`; `src/channels/web/voice.rs` — `voice_transcribe_handler()`, `voice_synthesize_handler()`

### Body Limits

- Global: **10 MiB** max request body (`MAX_REQUEST_BODY_BYTES`, sized for image uploads in `POST /api/chat/send`; advertised as `max_request_bytes`)
- Per-route overrides: `POST /api/voice/transcribe` **32 MiB**, `POST /api/voice/synthesize` **1 MiB**
- Inside the chat body: at most 5 images, 5 MiB each and 7 MiB in total (decoded), base64 lengths checked before decoding (see below)
- **Reference:** `src/channels/web/server.rs` — `.layer(DefaultBodyLimit::max(...))`; `src/channels/image_mime.rs` — `GATEWAY_IMAGE_LIMITS`

### Chat client contract (TUI design, milestone M2a)

The normative contract is [`docs/guides/GATEWAY_CHAT_API.md`](../../docs/guides/GATEWAY_CHAT_API.md). Security-relevant points:

- **Capabilities route.** `GET /api/chat/capabilities` is protected, read-only and not rate-limited. It reveals the daemon version, the engine, voice availability and the limits, to authenticated callers only.
- **Correlation ids.** `client_turn_id` must match `^[A-Za-z0-9_-]{1,64}$` (`lunarwing_common::client_caps::is_valid_client_id`); anything else is rejected with 400, never rewritten. The ids are opaque, not secrets, and echoed only in the owning user's SSE events; `Correlation::from_metadata` drops an invalid id instead of echoing it. `message_id` is a server UUID. WebSocket frames carry no ids.
- **Narrower scoping.** Approval continuations (`POST /api/chat/approval`) used to be queued without metadata, so their events went to every subscriber; they now carry the same metadata as a send and their events are scoped to the user. Engine V2 credential resumes (`POST /api/chat/auth-token`) were already user-scoped and only gain the correlation ids.
- **Image validation.** Images are identified by magic bytes; only PNG, JPEG, GIF and WebP pass. SVG (active content that would otherwise be stored in the search-indexed workspace), BMP, TIFF and everything else are refused, the sniffed type replaces the declared one, attachment ids are random (`web-image-<uuid>`) and file names are server-generated. A rejection fails the whole request (413 for size, 422 otherwise) and is logged at debug level with positions and limits only. The WebSocket path applies the same validation. Accepted images are stored in the tenant workspace. Client-supplied file names (REPLv3, other channels' attachments) never carry control characters or invisible ones (zero-width and bidirectional controls, tag characters, variation selectors, other default-ignorable and format characters) into the model-visible attachment block: `decode_images` strips them, and `format_attachment` (`src/agent/attachments.rs`) strips them again for every channel.
- **Generated images.** `image_generated` events forward only `data:image/{png,jpeg,gif,webp};base64,` URLs of at most 16 MiB, on both engines. The server does not sniff the bytes, so clients must; the optional `path` is informational and must never be fetched or opened by a client.
- **No remote daemon stop.** `/quit`, `/exit` and `/shutdown` from the `gateway` and `unix_socket_repl` channels are refused with an `Error: ...` reply. WI#550 maps both model-driven silent outcomes (V1 `NO_REPLY`, V2 `Completed { response: None }`) to the empty-response suppression sentinel on every channel, so neither can stop the daemon. The DEC-1 guard (`none_result_control` in `src/agent/agent_loop.rs`) remains a backstop for any other `Ok(None)` on the two client channels.

### Project File Serving

The `/projects/{project_id}/*` routes serve files from project directories. These are **behind auth middleware** to prevent unauthorized file access.

**Reference:** `src/channels/web/server.rs` — project file routes in `protected` router

### Security Headers

The gateway sets the following security headers on all responses (via `SetResponseHeaderLayer::if_not_present`, so handlers can override):

- `X-Content-Type-Options: nosniff` — prevents MIME-sniffing
- `X-Frame-Options: DENY` — prevents clickjacking via iframes

**Reference:** `src/channels/web/server.rs` — `SetResponseHeaderLayer` calls

### Graceful Shutdown

Shutdown is triggered via a `oneshot::Sender` stored in `GatewayState::shutdown_tx`. The server uses `axum::serve(...).with_graceful_shutdown(...)` to drain in-flight requests before closing the listener.

**Reference:** `src/channels/web/server.rs` — `shutdown_tx` / `shutdown_rx` setup

---

## Unix-socket REPL (protocol 1, M3)

**Source:** `src/channels/unix_socket_repl/`, `src/cli/repl.rs`, `src/sandbox/mount_guard.rs`

The daemon's Unix-socket REPL is a same-uid local control interface, not a cross-tenant access path. Protocol 1's newline-delimited JSON and legacy response bytes remain unchanged; REPLv3 is a separate M4 transport.

- **Path ownership and permissions.** A missing parent is created with permissions no broader than 0700 and then re-inspected; no follow-up chmod can follow a swapped symlink. An existing parent must be a directory owned by the daemon's effective uid with no group/other write bits and is never chmodded. The listener socket is chmodded 0600 immediately after bind. `lunarwing repl` uses `symlink_metadata` before connecting and refuses symlinks, non-sockets and sockets owned by another uid, then verifies the connected listener's uid with `UnixStream::peer_cred()` before sending its handshake. The standalone `ic/unix-socket-client` does not perform this owner check; its README states that limitation.
- **Peer identity.** Every accepted stream passes `SO_PEERCRED` through Tokio's `UnixStream::peer_cred()` before any byte is read. A uid other than the daemon's effective uid is closed and logged with peer uid/pid only. Credentials are mapped into the daemon's user namespace, so a rootless keep-id container can appear as the daemon uid; sandbox path isolation below is therefore still required.
- **Bind and shutdown lifecycle.** A lock file beside the socket is held for the listener's lifetime. Bind happens before any unlink. On `EADDRINUSE`, only a same-uid socket inode is probed, with a 500 ms connect budget; a live listener is never stolen, a symlink/non-socket or foreign-owned path is never removed, and only a stale socket is unlinked and rebound. Shutdown cancels acceptance and pending handshakes, and removes the path only when its device/inode still matches the one this instance bound. Another serving daemon, an insecure parent, a foreign/non-socket path, or a replaced/missing inode is logged and reported healthy but not serving so the single-node watchdog cannot create a restart loop. Other I/O failures still fail startup.
- **Bounded I/O.** The first frame must be `Connect`; logging is limited to its kind and sanitized, truncated version/client-info fields. No message, attachment, audio, response or credential payload is logged. Handshakes are capped at 16 KiB and 10 s with at most 8 pending; accept errors back off from 10 ms to 1 s. Subsequent frames are capped at 16 MiB + 64 KiB and close on overflow. Protocol 1 has no idle timeout. Each connection has a 1024-frame/32 MiB outbound queue, status shedding above 2 MiB, and a 15 s write deadline. Control overflow disconnects only the slow consumer; `respond`, status and lifecycle delivery enqueue synchronously and never hold the channel registry lock across a socket write.
- **Legacy compatibility.** Approval and authentication prompts arrive as ordinary `Response` frames so lockstep clients do not hang. Approval parameter text over 8 KiB ends with an explicit omitted-byte marker directing the user to review the full request in the web UI. Silent turns yield `(no reply)` or `Nothing is waiting for approval.` as appropriate. Attachments and v3-only frames receive legacy error responses. Both Rust clients are pinned to golden protocol-1 fixtures.
- **Sandbox isolation.** `$XDG_RUNTIME_DIR`, `/run/user/<uid>`, the configured REPL socket's parent, `/tmp/.X11-unix`, and the tmux socket directory join the protected mount paths; tenant `run/` was already protected. The whole custom parent is protected, so a socket directly under `$HOME` makes workspaces below `$HOME` ineligible as sandbox mount roots; use a dedicated owner-only directory. `/`, `/run` and `/var/run` are refused as mount roots, and protected socket directories are shadowed beneath any mounted ancestor. The plan-time mask walk also shadows every reachable Unix socket, including through read-only mounts. It stops at depth 5 or 10 000 entries and warns once per root rather than rejecting large source trees. Thus no socket in a known socket directory is intended to be reachable from the sandbox; a socket deeper inside another large tree can remain a residual risk. The tenant-log source is refused if this walk finds a credential file or socket.

---

## 2. HTTP Webhook Server

**Source:** `src/channels/webhook_server.rs`, `src/channels/http.rs`

### Bind Address

Configurable via `HTTP_HOST` (default `0.0.0.0`) and `HTTP_PORT` (default `8080`).

**WARNING:** The default bind address is `0.0.0.0`, meaning the webhook server listens on **all interfaces** by default. This is intentional (webhooks must be reachable from external services like XMPP), but operators should be aware of the exposure.

**Reference:** `src/config.rs` — `http_host` default (`"0.0.0.0"`), `http_port` default (`8080`)

### Authentication

Webhook secret is passed **in the JSON request body** (`secret` field), not as a header. The secret is compared using **constant-time** `subtle::ConstantTimeEq` (`ct_eq`).

The secret is required to start the channel — if `HTTP_WEBHOOK_SECRET` is not set, `start()` returns an error.

**CSRF note:** Because the secret is in the JSON body (not a cookie or header that browsers auto-attach), a cross-origin form POST cannot forge a valid request. Browsers would send `application/x-www-form-urlencoded`, which the `Json<T>` extractor rejects with HTTP 415. Even if `Content-Type` were spoofed via CORS preflight, the attacker would need the secret value, which is never stored in the browser.

**Reference:** `src/channels/http.rs` — `webhook_handler()` (secret validation with `ct_eq`), `start()` (required-secret check)

### Content-Type Validation

The webhook endpoint uses axum's `Json<WebhookRequest>` extractor, which enforces `Content-Type: application/json`. Requests with missing or incorrect Content-Type are rejected with **HTTP 415 Unsupported Media Type** before the handler body executes. Malformed JSON bodies are rejected with **HTTP 422 Unprocessable Entity**.

**Reference:** `src/channels/http.rs` — `webhook_handler()` function signature (`Json(req): Json<WebhookRequest>`)

### Rate Limiting

**60 requests per minute**, enforced via a mutex-protected sliding window.

**Reference:** `src/channels/http.rs` — `MAX_REQUESTS_PER_MINUTE` constant, rate-limit check in `webhook_handler()`

### Body Limits

- JSON body: **64 KB** max (`MAX_BODY_BYTES`)
- Message content: **32 KB** max (`MAX_CONTENT_BYTES`)
- Pending synchronous responses: **100 max** (`MAX_PENDING_RESPONSES`)
- Synchronous response timeout: **60 seconds**

**Reference:** `src/channels/http.rs` — constants block (`MAX_BODY_BYTES`, `MAX_CONTENT_BYTES`, `MAX_PENDING_RESPONSES`, `MAX_REQUESTS_PER_MINUTE`)

### Routes

| Route | Auth | Purpose | Response |
|-------|------|---------|----------|
| `/health` | None | Health check | `{"status":"healthy","channel":"http"}` — no fingerprinting data |
| `/webhook` | Webhook secret | Receive messages | Webhook response |

### Graceful Shutdown

Shutdown is triggered via a `oneshot::Sender` stored on the `WebhookServer` struct. The server uses `axum::serve(...).with_graceful_shutdown(...)`. The public `shutdown()` method sends the signal and awaits the task join handle, ensuring a clean drain-and-wait.

**Reference:** `src/channels/webhook_server.rs` — `shutdown()` method

---

## 3. Orchestrator Internal API

**Source:** `src/orchestrator/api.rs`, `src/orchestrator/auth.rs`

### Bind Address

Platform-dependent:

- **macOS / Windows**: `127.0.0.1:<port>` — Docker Desktop routes `host.docker.internal` through its VM to `127.0.0.1`
- **Linux**: `0.0.0.0:<port>` — containers reach the host via the Docker bridge gateway (`172.17.0.1`), which is not loopback

Default port: `50051`.

**Reference:** `src/orchestrator/api.rs` — `OrchestratorApi::start()`, platform-conditional bind address block

### Authentication

Per-job bearer tokens validated by `worker_auth_middleware`:

1. Tokens are **cryptographically random** (32 bytes, hex-encoded = 64 chars)
2. Tokens are **scoped to a specific job_id** — a token for job A cannot access endpoints for job B
3. Comparison uses **constant-time** `subtle::ConstantTimeEq`
4. Tokens are **ephemeral** (in-memory only, never persisted to disk or DB)
5. Tokens and associated credential grants are **revoked** when the container is cleaned up

**Reference:** `src/orchestrator/auth.rs` — `TokenStore::create_token()`, `TokenStore::validate()`, `generate_token()`

### Token Extraction

The middleware extracts the job UUID from the URL path (`/worker/{job_id}/...`) and validates the `Authorization: Bearer` header against the stored token for that specific job.

**Reference:** `src/orchestrator/auth.rs` — `worker_auth_middleware()`, `extract_job_id_from_path()`

### Credential Grants

The orchestrator can grant per-job access to specific secrets from the encrypted secrets store. Grants are:

- Stored alongside the token in the `TokenStore`
- Scoped to specific `(secret_name, env_var)` pairs
- Revoked when the job token is revoked
- Decrypted on-demand when the worker requests `/worker/{job_id}/credentials`

**Reference:** `src/orchestrator/auth.rs` — `CredentialGrant` struct, `src/orchestrator/api.rs` — `get_credentials_handler()`

### Rate Limiting

**None.** The orchestrator API has no rate limiting. All `/worker/*` endpoints are authenticated via per-job bearer tokens, but a compromised container could spam authenticated endpoints without throttling.

**Mitigation:** Tokens are scoped per-job so a compromised container can only abuse its own job's endpoints. Container execution is time-bounded (see [Container Security](#container-security)), which limits the window for abuse.

### Routes

| Route | Auth | Purpose | Response |
|-------|------|---------|----------|
| `/health` | None | Health check | `"ok"` (plain text) — no fingerprinting data |
| `/worker/{job_id}/job` | Per-job token | Get job description | Job JSON |
| `/worker/{job_id}/llm/complete` | Per-job token | Proxy LLM completion | LLM response |
| `/worker/{job_id}/llm/complete_with_tools` | Per-job token | Proxy LLM tool completion | LLM response |
| `/worker/{job_id}/status` | Per-job token | Report worker status | Ack |
| `/worker/{job_id}/complete` | Per-job token | Report job completion | Ack |
| `/worker/{job_id}/event` | Per-job token | Send job events (SSE broadcast) | Ack |
| `/worker/{job_id}/prompt` | Per-job token | Poll for follow-up prompts | Prompt or empty |
| `/worker/{job_id}/credentials` | Per-job token | Retrieve decrypted credentials | Credentials JSON |

### Graceful Shutdown

**None.** The orchestrator calls `axum::serve(listener, router).await?` without `.with_graceful_shutdown()`. The server stops only when the task is dropped (process exit or tokio task cancellation). In-flight requests may be interrupted.

**Reference:** `src/orchestrator/api.rs` — `OrchestratorApi::start()`

---

## 4. OAuth Callback Listener

**Source:** `src/cli/oauth_defaults.rs`

### Bind Address

Always binds to **loopback only**: `127.0.0.1:9876`. Falls back to `[::1]:9876` (IPv6 loopback) if IPv4 binding fails for reasons other than `AddrInUse`. If the port is already in use, the error is returned immediately (fail-fast).

Both IPv4 and IPv6 loopback addresses are security-equivalent — they are only reachable from the local machine.

**Reference:** `src/cli/oauth_defaults.rs` — `OAUTH_CALLBACK_PORT` constant, `bind_callback_listener()`

### Lifecycle

The listener is **ephemeral** — it is started only when an OAuth flow is initiated (e.g., `lunarwing tool auth <name>`) and shut down after the callback is received or the timeout expires.

### Timeout

**5-minute timeout** (`Duration::from_secs(300)`). If the user does not complete the OAuth flow in the browser within 5 minutes, the listener shuts down.

**Reference:** `src/cli/oauth_defaults.rs` — `tokio::time::timeout(Duration::from_secs(300), ...)`

### Security Controls

- **HTML escaping**: Provider names displayed in the landing page are HTML-escaped to prevent XSS (escapes `&`, `<`, `>`, `"`, `'`)
- **Error parameter checking**: The handler checks for `error=` in the callback query string before extracting the auth code
- **URL decoding**: Callback parameters are URL-decoded safely

**Reference:** `src/cli/oauth_defaults.rs` — `html_escape()`

### Built-in OAuth Credentials

Google OAuth client ID and secret are compiled into the binary (with compile-time override via `IRONCLAW_GOOGLE_CLIENT_ID` / `IRONCLAW_GOOGLE_CLIENT_SECRET`). As noted in the source, Google Desktop App client secrets are [not actually secret](https://developers.google.com/identity/protocols/oauth2/native-app) per Google's documentation.

**Reference:** `src/cli/oauth_defaults.rs` — `GOOGLE_CLIENT_ID` / `GOOGLE_CLIENT_SECRET` constants

### Graceful Shutdown

Implicit. The listener is a raw `TcpListener` (not axum) inside a `tokio::time::timeout` future. Once the authorization code or error is received, the future returns and the `TcpListener` is dropped, closing the port. No explicit shutdown signal is needed.

**Reference:** `src/cli/oauth_defaults.rs` — `wait_for_callback()`

---

## 5. Sandbox HTTP Proxy

**Source:** `src/sandbox/proxy/http.rs`, `src/sandbox/proxy/allowlist.rs`, `src/sandbox/proxy/policy.rs`

### Runtime model (generic podman sandbox)

The generic sandbox executes commands from the `shell` tool in ephemeral
hardened containers driven by the **podman (preferred) or docker CLI** — no
daemon API socket is required (`src/sandbox/cli_runner.rs`). This is the same
rootless-CLI pattern the mt-admin external-worker tooling uses, and it keeps
the sandbox usable on OpenRC hosts where no `podman system service` socket
exists.

Client-version detection uses `podman version --format` rather than
`podman --version`. The subcommand bypasses Podman's rootless namespace
constructor; on Podman 6.1.2, the flag form can delete a valid `pause.pid` when
the hardened daemon cannot inspect the pause process. Runtime operations still
use the isolated workload context, including the background reaper's list and
remove commands with bounded execution and guarded process-tree cleanup. See
`docs/bugs/BUG-workload-scope-podman-userns.md` for the live reproduction.

> **BOUNDARY:** the generic sandbox (`src/sandbox/`, CLI runner,
> `lunarwing.sandbox` container labels) is separate from the orchestrator's
> live worker-container path (`src/orchestrator/job_manager.rs`, bollard,
> `lunarwing.job_id` labels). The two must not be wired together; the reaper
> (`src/orchestrator/reaper.rs`) is the only shared component.

### Declarative capability manifest (WI#797 / WI#752)

The generic shell accepts an optional JSON version-1 `capability_manifest`;
see [`docs/guides/SANDBOX_CAPABILITY_MANIFEST.md`](../../docs/guides/SANDBOX_CAPABILITY_MANIFEST.md)
for the schema, owners, precedence, omitted-field rules, migration, and
rollback. A present manifest defaults network and secrets to none and cannot
select FullAccess or bypass an absent/disabled sandbox. The host policy decides
whether to grant a network reduction, existing enforced network mode, or
narrower resource limits before runtime or egress setup; unknown versions and
keys, selector conflicts, and unsupported secret/extension requests fail closed.
The canonical host workspace and protected-path checks are retained. Each
decision emits secret-free `capability_audit` JSON and accepted shell calls
return `capability_evidence`. They record effective limits and named capabilities,
not secret values or permissions inferred for other lanes.

The explicit `legacy:configured-worker-policy` compatibility decision preserves
old calls that omit the manifest. This does not connect the generic shell to
persistent worker containers or mt-admin external-worker credential and egress
contracts. Existing worker tokens and approved job credential grants are
unchanged; generic-shell named secret injection and arbitrary mounts or devices
are not implemented.

### Git remote grant (WI#816, WI#860, WI#875)

`git-remotes` is an opt-in grant for manifest-backed shell calls. The tenant
operator sets `SANDBOX_GIT_REMOTES` (`name=url[,name=url...]`); unset or empty
grants nothing. `git.remotes` selects names from that list. Calls without a
manifest retain the configured legacy behavior, including any existing egress.

- **The proxy enforces hosts, and for `http://` remotes git writes.** A
  granted HTTP(S) remote requires `proxy-enforced`. A per-call proxy only
  permits the selected exact hosts, which must already be on the tenant egress
  allowlist. It keeps DNS pinning and, unless the grant carries an allowance,
  the public-IP check. It neither changes nor falls back to the shared proxy.
  HTTPS CONNECT does not expose repository paths or operation types.
- **Non-public destinations need an explicit, per-remote allowance**
  (WI#875). `SANDBOX_GIT_PRIVATE_REMOTES=name[,name...]` names granted
  remotes whose URL host is a LAN (RFC 1918) or overlay (CGNAT
  `100.64.0.0/10`, IPv6 ULA) IP literal. A host name is a load error, and
  `resolve_egress` refuses a non-public answer for any name, so the allowance
  trusts no DNS answer. The allowance travels on the
  grant to the per-call git proxy only: the shared tenant proxy keeps
  `public_only` and refuses every non-public destination. It opens the named
  remote's exact host and port, never its subnet: another private address and
  another port on the granted host are still refused. Loopback, link-local
  and the metadata addresses (`169.254.169.254`, and `100.100.100.200` inside
  the CGNAT range) stay refused even when the operator names them. An unknown name, or a
  `file://` remote, is a configuration load error. Evidence records
  `private_destination: true` per allowed remote.
- **Write grant.** `SANDBOX_GIT_WRITE_REMOTES` names the remotes whose
  operation class includes `write`; every other remote stays read-only and
  refuses `git push` with `capability_denied` before any credential or network
  work. A write name outside `SANDBOX_GIT_REMOTES` is a configuration load
  error, so write can never broaden read. Force push is refused in every
  preflight spelling (`-f`, `--force`, `--force-with-lease`,
  `--force-if-includes`, `--mirror`, `-qf`, a `+` refspec). Ref deletion
  (`:ref`, `+:ref`, `:`, `--delete`) is always refused; there is no switch.
- **The transport decides for `http://` remotes** (WI#860, ALM-1;
  `sandbox/proxy/git_transport.rs`). The per-call proxy forwards
  `git-receive-pack` only to a write-granted remote's own repository, host and
  port, and refuses it everywhere else (any spelling or percent-encoding, any
  client). It refuses a push whose command list deletes a ref (all-zero new
  id), signed pushes and compressed or malformed push bodies, every method
  but `GET`, `HEAD`, `POST` and `OPTIONS`, a `Host` header that is not the
  request's own host and port, and every `CONNECT` except to a granted
  `https://` remote's host and port. A bound credential is the matched
  remote's own, even when two remotes share a host. A non-fast-forward
  update is not visible in the request and
  is left to the forge's branch protection; for `https://` remotes the forge
  is the only write boundary (read-only keys for read grants, protected
  branches).
- **The shell scan is best-effort preflight.** It checks recognizable Git
  commands for a granted alias or literal URL, and refuses force and deletion
  spellings before execution. It also refuses in-command configuration that
  could change what a later word means (`alias.*`, `include.*`,
  `includeIf.*`, and the redirecting `remote.*`, `url.*`, `credential.*`,
  `http.extraheader` keys), `git config` calls that write or rename those
  keys, and `git config edit`. Literal reads are allowed. It recognizes
  common assignments and wrappers, clustered shell options such as `-ce`,
  and literal Git shell bodies. It does not fully model expansion,
  substitutions, shell input, or evaluated text, so an unread form is not
  guaranteed to be refused. It cannot enforce arbitrary shell behavior or
  Git history policy; a script can still write `.git/config`. A
  network-disabled manifest needs no grant for ordinary local clone, fetch,
  or pull.
- **File remotes** must initially canonicalize inside the call's workspace.
  They work in `none`, `proxy-enforced` (no upstream hosts for a file-only
  grant), or `tunnel` (existing tunnel policy unchanged). Advisory `proxy`
  is unsupported by manifest v1.
- **Credentials stay host-side.** `SANDBOX_GIT_CREDENTIALS=remote=ENV_NAME`
  binds a granted remote to a daemon environment variable. `ENV_NAME` must be
  a dedicated `SANDBOX_GIT_TOKEN_*` name (WI#876): any other name — including
  a `LLM_API_KEY`/`DATABASE_URL` that also reaches the resolver through the
  runtime-override map — is a load error, so a binding cannot send an
  unrelated daemon secret as that remote's `Authorization` header. The
  per-call proxy resolves that variable and adds the `Authorization` header to
  the outgoing plain-HTTP request, so no credential value enters the
  container: not in its environment, files, arguments, process listings or
  output, and there is no helper socket a process in the run can query. The
  header is added only to the bound repository's own smart-HTTP endpoints
  (exact host, port, path and method); another repository or API path on the
  same host gets none. Only `http://` remotes can be bound; an `https://`
  binding is a load error because CONNECT is opaque to the proxy. The hop is plain HTTP, so it belongs
  on a trusted network or an encrypted overlay. The per-call proxy keeps the
  public-only destination check unless the remote is named in
  `SANDBOX_GIT_PRIVATE_REMOTES` (WI#875), which admits that remote's exact
  IP-literal LAN or CGNAT (NetBird's `100.64.0.0/10`) address and port.
  Loopback and link-local stay refused in every case. A
  binding is applied only when its remote is selected. Modes that cannot carry
  a network remote (`none`, `tunnel`) fail closed at authorization, so a
  credential is never silently absent.
- **Evidence.** Configured URLs cannot include userinfo, queries, or
  fragments; errors do not echo supplied values. `capability_evidence.git`
  records the grant ID, supported egress modes and remote names, transports,
  hosts and operation classes (`read`, plus `write` where granted), the
  non-public destination allowance per remote (`private_destination`), and
  each credential binding as remote plus variable *name* — never a value. It is a
  record of the grant, not of actual Git operations. The separate `ssh_git`
  tool is unchanged.

### Network egress tiers

Sandboxed policies (`readonly`, `workspace_write`) select an egress mode via
`SANDBOX_NETWORK` / `[sandbox].network`:

| Mode | Mechanism | Enforcement |
|------|-----------|-------------|
| `none` (default off Linux) | `--network none` on the container | **Kernel-enforced** — no egress at all; the proxy is not started |
| `proxy-enforced` (Linux default; WI#155/537) | Container keeps `--network none`; egress only through a per-execution **Unix-socket relay** to the allowlist proxy | **Enforced** — no direct egress path exists anywhere (loopback included); the proxy rejects non-public destinations and pins DNS |
| `tunnel` (WI#248/592) | Commands join the verified container ID of their daemon's NetBird/WireGuard sidecar netns; `nft` `input`/`output` base chains have policy drop; only loopback, tunnel interfaces, marked provider traffic and provider-specific DNS pass; link-local IPv4 drops; WireGuard custom joined-run DNS removes direct uplink DNS rules, NetBird allows only its `wt0` resolver and rejects custom DNS | **Kernel-enforced egress-only** — joined commands reach what the tunnel routes plus the provider-specific DNS path; non-DNS uplink, host loopback, LAN and cloud metadata are unreachable and new inbound drops. Core NetBird interoperability is live-validated in WI#600 against 0.82.0; the default pin moved to 0.85.0 in WI#1188; NetBird custom DNS is rejected before runtime |
| `proxy` | HTTP proxy + `http_proxy`/`https_proxy` env vars in the container | **Advisory (legacy)** — a process that ignores proxy env vars can still egress directly |

**Default policy (WI#537, v2.2.0.0):** on Linux the in-code default and new
mt-admin tenant envs use `SANDBOX_NETWORK=proxy-enforced`. Other platforms
default to `none` because the local Unix relay is unsupported; explicitly
selecting `proxy-enforced` there fails closed rather than degrading. mt-admin
preserves every operator-set value on re-render: `none`, `proxy-enforced`,
`tunnel`, or legacy `proxy`. Select `none` to disable egress completely. Never
use advisory `proxy` or a bridged network as the default: those reopen the
WI#154 host-loopback and cross-tenant exposure. `proxy-enforced` is
kernel-isolated everywhere except one per-execution Unix socket relay to the
public-only validating proxy:

- relay placement: `$XDG_RUNTIME_DIR` when it exists and belongs to our euid
  (fallback: process temp dir). This keeps the socket resolvable across mount
  namespaces: a `PrivateTmp` single-node daemon and a manager-forked
  transient-service workload namespace both share `/run/user/<uid>`. Managed
  tenant daemons run without `PrivateTmp=` (WI#991) but with a per-tenant
  `TMPDIR` that the transient service does not inherit, so the shared parent
  is still the only safe choice.
- relay interior: Python-in-container `--network none` runs a loopback-only
  socket server bound to `127.0.0.1:3128` and forwards to the host-side proxy.
  Only the socket directory is bind-mounted (read-only), Python runs in isolated
  mode (`python3 -I`), and a failed relay fails closed — it never degrades to
  advisory or direct egress.
- relay labels (WI#641): the runtime still mounts only the channel with
  `:ro,z`. Lowercase `:z` applies a shared SELinux label to mounted inodes;
  uppercase `:Z` is the private relabel. SELinux may separately require
  `sock_file` access to the socket inode and `unix_stream_socket connectto`
  permission to the listening socket's security context. A shared inode
  label does not change the listener's context. The measured denial on an
  enforcing Fedora host is the second check: `container_t` against the
  daemon's `unconfined_t`, which no inode relabel can change.
- relay listener label (WI#641): on a host with SELinux enabled, the listener
  is created on a dedicated daemon thread whose `sockcreate` attribute is
  pinned to `system_u:system_r:container_t:s0`, then to
  `system_u:system_r:container_t:s0:c0.c1023`. The first makes the
  container's connect a same-type check that stock container policy already
  allows. The second is kept for a policy that also compares the two levels;
  that such a policy accepts it was not verified against any policy source
  (the Fedora targeted policy sources put no level constraint on
  `unix_stream_socket connectto`), and the self-test decides it on each host.
  Before a container starts, the daemon replays that connect from a client
  socket created under a container-shaped source context (a runtime category
  pair, then the base level) and checks `accept` plus one byte each way. The
  daemon tries the next candidate on refusal and binds an unlabeled socket if
  neither candidate works or the label thread cannot run. A host without
  selinuxfs starts no label thread and binds exactly as before.
- what the relay label opens (WI#641): at the SELinux layer, on the targeted
  policy, any process of type `container_t`, at any level, now passes the
  socket check for this listener; before the label, no container did on an
  enforcing host. What keeps other containers out is unchanged, and is the
  same as on a host without SELinux: the private `0700` parent directory, and
  that only this run mounts `channel`. Sandbox confinement is unchanged: no
  `label=disable`, no permissive domain, and no permission a container does
  not already have for its own sockets. The daemon does not relabel the
  channel itself or change SELinux policy.
- relay label refusals (WI#641): the labeled attempt is repeated on every
  sandbox execution, so a corrected policy takes effect without a daemon
  restart. The daemon warns once per process, with the kernel's own error for
  each refused candidate, and logs later refusals at debug level. An enforcing
  host whose policy denies a step of the attempt still records that denial in
  its audit log on every call.
- relay label tests (WI#641): `sandbox::proxy::relay` unit tests use a fake
  for the SELinux attribute I/O and real Unix sockets. They check the context
  writes and clears on `relay-label`. The bind is shown to fall between the
  listener's set and clear. For the two self-connects only the set-and-clear
  pairs and their order are checked, not where the connect falls between them.
  A simulated refusal to set a client context exercises probe failure: the
  rejected socket is removed before retrying, the second candidate can win,
  and two probe refusals leave no socket before the unlabeled fallback. A
  refused bind is also checked to clear the create context, with the stale
  entry still present when the clear is written, and a label thread that
  panics after the bind is shown to leave the unlabeled socket connectable
  (its orphaned entry is removed before the fallback). Other cases cover
  listener-context write failures, filesystem bind collisions and the
  unlabeled path with no selinuxfs. Both permissive `0` and enforcing `1`
  trigger labeling, but these tests do not verify real SELinux context writes
  or access decisions. WI#641 still needs the sandbox shell check on an
  enforcing host.
- relay failure text: startup errors use `lunarwing-proxy-relay:` and map to
  `sandbox:proxy_error`. A failed transport probe reports the errno, container
  UID/GID, mount and socket metadata, and available SELinux state. The probe
  makes one bounded attempt before running the command. Mid-run failures use
  `lunarwing-proxy-relay transport: …` so they do not hide the command's exit
  status.
- relay failure attribution (WI#836): the sandboxed command shares stderr
  with the relay wrapper, so the marker alone cannot name the proxy. A run is
  classified `proxy_error` only when the exit code is 125, a line *starts*
  with `lunarwing-proxy-relay:`, and the host relay accepted no container
  connection during the run. `ProxyRelay` counts accepts; `relay.py` binds its
  listener before the startup probe, so a failed startup leaves the count at
  zero while any run that reached the proxy has at least one. A command that
  prints the marker itself is reported with its own exit code and stderr.
- relay connection cap (WI#834): the host relay serves at most 32 container
  connections at once, the same cap `relay.py` holds in-container. Finished
  connections are reaped, so the cap bounds live connections only; the
  execution's lifetime accept count is unbounded. That lifetime count is the
  WI#836 contact record above; reaping never lowers it. A connection over
  the cap waits on the socket until a slot frees. A failed `accept` (for example
  `EMFILE`) is logged and retried after a delay that doubles from 10 ms to 1 s
  and resets on the next success, instead of ending the relay.
- diagnosing WI#641: `EACCES` alone does not establish a cause. From a trusted
  checkout on the affected host, run
  `sudo ic/scripts/lunarwing-sandbox-proxy-diag.sh <tenant> [--watch]` while
  reproducing the failure. It reads the configured network mode from the
  mt-admin tenant env as the tenant, reports the daemon's process context and
  relay inode metadata, and shows candidate AVC denials. Match the time and
  contexts to the failed call, and use the denied permission and object class
  to distinguish inode access from `connectto`. A label or an empty audit
  result on its own is not proof of the cause. This is a diagnostics change;
  resolving WI#641 requires the affected host's evidence and a successful
  sandbox shell check there while keeping confinement intact.
- destination policy: the proxy rejects non-public destinations (private,
  loopback, link-local, multicast, CGNAT, and IPv4-mapped forms) and pins DNS
  to the resolved public addresses for both HTTP forwarding and CONNECT.
  Redirects are not followed on the host; environment proxies cannot bypass
  DNS pinning.

The opt-in `tunnel` mode (WI#248) is separate from both the gateway's inbound
`src/tunnel/` abstraction and external-worker exposure. One daemon-owned
sidecar establishes NetBird or kernel WireGuard; one-shot commands join its
network namespace with every existing hardening flag. The sidecar name and
NetBird state volume are instance-scoped from `LUNARWING_BASE_DIR`, and an
ownership label prevents cross-daemon removal. Manager initialization is
single-flight. Starts, recovery, stops, and cancelled-start cleanup share a
fair lifecycle lock per container name across handles in one daemon; cleanup is
queued before the next start can proceed. Runs join only the exact container ID
returned by health/firewall verification. There are no published ports or
host-network joins. The required `nftables` table has two base chains,
installed after provider startup and verified rule by rule before every run; no
healthy ID is available before that installation. A table that already verifies
is not rewritten. Any required installation uses one `nft -f -` transaction to
replace the complete table atomically, with no unfiltered delete/rebuild window:

- `input`, policy `drop`: accepts loopback and `established,related` return
  traffic only. A sandbox process cannot bind an inbound service reachable
  from the host, the LAN or the overlay (WI#357).
- `output`, policy `drop`: accepts loopback, the tunnel interfaces (`wg0`,
  `wt0`), IPv6 neighbour discovery, DNS (`udp`/`tcp` 53) only to the
  provider-specific permitted resolver, and packets carrying the provider's
  socket mark (NetBird's control-plane mark `0x1bd00`, or the WireGuard device
  fwmark; the sidecar sets `0x4c57` on a device whose config left it off).
  `169.254.0.0/16` (cloud metadata, podman's host alias) is dropped before the
  mark accept. Joiners have no `NET_ADMIN`, so they cannot set a socket mark or
  alter either chain.

WireGuard's default runtime-resolver DNS allowance is one residual uplink
channel: recursive DNS can carry query-based exfiltration even though other
uplink, host-loopback, LAN, and metadata connections are unreachable.
For WireGuard, `SANDBOX_TUNNEL_DNS` mounts non-secret mode-`0644` overlay
resolver files `ro,z` into joined runs only and removes every direct uplink DNS
accept. The sidecar retains its runtime resolver file for bootstrap, but the
same chain drops its own unmarked post-start lookups too.

NetBird has no runtime-resolver allowance. A credential-free helper reads the
initial file from the inspected hashed image ID with `--pull=never`; LunarWing
stages mode-`0644` resolver and backup files and mounts them `rw,z` for NetBird.
Joined runs mount the resolver `ro,z`, readable under every supported keep-id
mapping. Within the provider deadline, startup requires exactly one valid
nameserver equal to NetBird's `wt0` IPv4 listener. The initial runtime resolver,
any other or malformed nameserver, and DNS management left off fail closed
before firewall installation. Installation and every later health check derive
the expected DNS rules from `wt0`, never from a later file rewrite, so retaining
the same listener does not invalidate the table. WI#695 note **17394** measured
the old unmanaged file's uplink DNS and confirmed direct NetBird-listener peer
and in-overlay primary resolution with zero uplink packets; it is not a staged
live-pass claim. Outside-upstream writes remain unmarked and fail closed.
`SANDBOX_TUNNEL_DNS` stays rejected during configuration validation, before any
runtime call.

**Shared-loopback decision (WI#592):** concurrent commands of one daemon share
loopback, listeners, and port space. This is accepted because one daemon/tenant
is one trust domain; separate daemons have separate sidecars. Per-run
netns/veth pairs or per-run enrollment would add routing/capability complexity
and credential/peer churn without improving the cross-tenant boundary. Do not
run mutually untrusted workloads in one tenant or treat loopback as private
between its commands.

The manager health-gates sidecar startup and rechecks provider health,
configuration hash and both chains before each execution. Peerless WireGuard
requires `wg0`; peered WireGuard requires a nonzero handshake no more than 180
seconds old or a successful operator-configured overlay canary. Without a
canary, at least one peer must configure `PersistentKeepalive` from 1 through
60 seconds. Health-relevant parsing follows `wg`: comments and whitespace are
normalized, decorated `[Peer]` headers count, digits-only keepalives use the
last value in each peer, and malformed values fail with a line number rather
than degrading to a peerless probe. DNS/canary validation rejects loopback,
link-local, broadcast, unspecified, and multicast addresses, and the canary is
re-probed after the firewall is installed. NetBird's default image is the
digest-pinned 0.85.0 OCI index; mutable references warn with auto-pull enabled.
The 0.82.0 rollback pin requires ML-KEM off. When ML-KEM is requested, the
sidecar must report matching `mlkemEnabled` and `mlkemStrict` booleans at
startup, adoption and each join. Unknown or mismatched local policy fails
closed. Peer negotiation is a separate observation.
The NetBird sidecar adds only `NET_ADMIN`, `NET_RAW`, and `NET_BIND_SERVICE`,
never `SYS_ADMIN`; joined commands receive none of them.
`NB_DISABLE_FIREWALL=true` prevents NetBird's interface allower from inserting
and reapplying its own `wt0` accept in LunarWing's verified input chain, while
advanced-routing socket marks remain active. This also disables NetBird's access
control on the peer: its policies are not evaluated there, so LunarWing's
`input` chain (`policy drop`; loopback and `ct state established,related`
only) is the sole inbound filter for the sidecar peer. Any inbound accept added
to that chain has no NetBird policy behind it, so treat such a change as a
boundary weakening. NetBird ACLs still bound what the sandbox can reach:
destination and routing peers enforce them, not this peer.
Every start/health check hashes the resolved local image ID so tag rotation
recreates the sidecar. Missing `nft`, an unhealthy provider, or an
altered/missing chain returns `[sandbox:sandbox_unavailable]` without degrading
to another tier. Cold starts re-probe an existing sidecar for at most 6 seconds
and keep the full configured startup timeout for a fresh provider, capped at
600 seconds; image pull, runtime start, and provider readiness have separate
bounds rather than one cold
wall-clock cap, so the default 90-second setting's cold-start worst case is the
270 seconds documented in the sandbox tunnel guide. Per-run health verification
has no aggregate ceiling beyond its individual probes and never pulls an image
(WI#651): a missing image fails the check fast and the single-flight recovery
pulls it under its per-run budget. Each probe has a 10-second deadline.
NetBird has six probes (60 seconds), plus a seventh for ML-KEM confirmation
when enabled (70 seconds total). WireGuard also has seven probes. Per-run
recovery uses the same 6-second re-probe, allows a fresh provider at most 20
seconds (or the
lower configured timeout), and retains its own 60-second budget. During
recovery, an existing sidecar that cannot prove its health inside the 6-second
window is removed and recreated even when it is healthy but only slow. A
recovery pull is capped by the remaining recovery budget when that is smaller than the
configured pull timeout, and its diagnostic names the pull. Final verification
has the same probe bounds as initial verification and never pulls. The three
stages therefore total at most 200 seconds for WireGuard or NetBird with
ML-KEM, or 180 seconds for NetBird without ML-KEM,
plus the wait for the lifecycle lock. The lifecycle operation lock is
acquired before the recovery budget starts and has no timeout of its own. Only
the queued cleanup of a cut-off start can hold it ahead of a command, for up
to about 40 seconds (45 with a retried spawner probe). The 30-second failure
back-off starts when that cleanup takes the lock, so a command normally waits
at most about 10 to 15 seconds, and about 50 to 55 when two cleanups are
queued. Joining an
independent cold
start can exceed these per-run totals
because its phases have separate bounds rather than one cold wall-clock cap.
A provider that needs longer after recreation requires a daemon restart. Only
an actual recovery failure retains its probe reason in a 30-second back-off:
subsequent commands fail immediately until one retries after the window. A slow
health check neither records a recovery failure nor claims that recovery ran
when it did not. Recovery runs in a sidecar-owned task that survives caller
cancellation, finishes partial-start cleanup, and records the result before
waking later callers. A result channel that closes without completion also
records a failure matched to its own attempt. Shutdown marks recovery stopping,
uses bounded waits, and checks before/after starts to remove late containers;
an explicit cold start can later clear the stop and cached failure. No
container ID becomes joinable before the firewall verifies.

Provider readiness and health re-probing keep the last completed provider
failure if a later provider probe exceeds the deadline. Expired budgets never
start another provider probe, and readiness sleeps are clamped to the time
remaining. The 6-second re-probe spaces its final retry halfway into the last
remaining polling interval, leaving time for provider/firewall verification
under the same deadline rather than probing twice at once. A failed final retry
returns without spending the unused interval; if no provider error completed,
the deadline error remains generic. If the provider answers healthy but the
firewall check is cut by that deadline, the error names the egress firewall
check rather than claiming that the sidecar remained unhealthy. Unverified
sidecars are still removed.

NetBird management URL/setup key travel through an atomically created
mode-0600 `--env-file` under the private runtime directory (no `/tmp`
fallback); WireGuard uses a regular non-symlink mode-0600 config mounted
read-only with a private SELinux label. Key material never enters argv, joiner
filesystems/environments, or LunarWing log/error text; the configuration label
on the container is a salted digest. NetBird's peer identity volume uses a
separate salted hash of instance, management URL, and setup key only. Its
32-byte identity salt is a regular, non-symlink mode-0600 file at
`<base>/sandbox-tunnel-identity.salt`, inside the base directory already masked
from sandbox mounts; it is independent of the ephemeral runtime label salt.
Host reboots, runtime-directory replacement, and image changes do not spend
another setup key. Upgrading from the former runtime-salted volume
name causes one deliberate re-enrolment; subsequent URL/key rotation alone
changes the identity. After a removal, and only once
the runtime reports the container gone, the deterministic transient helper unit
is freed: helpers get up to three seconds to exit, and leftovers are signalled
with `systemctl --user kill` (SIGTERM, then SIGKILL). Ordinary daemon exit does
not currently invoke `SandboxManager::shutdown()` and is not documented as
cleanup.
See `docs/guides/SANDBOX_TUNNEL_NETWORKING.md` and
`docs/proposals/PODMAN_SANDBOX_TUNNEL_NETWORKING.md`.

The advisory `proxy` mode remains supported for single-node backwards
compatibility but is no longer any default.

In legacy proxy mode on Podman, the container keeps its normal network and
uses the same per-execution Unix-socket relay as enforced mode. Its proxy
variables point to `http://127.0.0.1:3128`, where an in-container relay
forwards through the mounted socket to the proxy's host-loopback listener.
The container's normal network is what makes this tier advisory: a process
that ignores or bypasses those variables can still egress directly. Python 3
is required in the image, and relay setup failure stops the command.

Rootless Podman with pasta resolves `host.containers.internal` to a gateway
address (for example `169.254.1.2`), not to the host's loopback. A listener
bound only to `127.0.0.1` on the host is therefore not reachable through that
alias; legacy Podman mode does not use it for proxy transport. The Docker CLI
fallback retains `http://host.docker.internal:<port>` plus
`--add-host host.docker.internal:host-gateway`.
FullAccess keeps full, unsandboxed network.

Policy denials returned by the proxy carry the stable body prefix
`sandbox-proxy denied: <reason>` so a sandboxed agent reading command output
can attribute the failure to the proxy rather than the remote service.

Forwarding failures (502) never echo the outbound request URL in the body or
the host-side log: injected query-param credentials live in that URL, so
reqwest errors are stripped with `without_url()` before either use (WI#395).
The same rule applies to WASM-tool send errors and to http-tool log lines,
which log the URL without query, fragment, or userinfo (the http tool's
redirect-hop debug lines included).

Forwarded response headers are also scrubbed: an upstream can echo the
injected credential back to the container (an always-HTTPS edge answering a
plain-HTTP request with `301 Location: https://host/path?name=<form-encoded
secret>`), so the raw and form-encoded spellings of the injected credential
are replaced with `[REDACTED]` in header values before they reach the
container, with a host-side warn naming the header only (WI#395).
Re-encoded echoes that evade that exact two-spelling matching (lowercase
hex, double percent-encoding, `+` read as a space) are detected by
percent-decoding up to two rounds and replace the whole header value;
spellings shorter than 4 bytes are never spliced into header values (a
1-3 byte "secret" corrupts unrelated headers for no security gain), and
`Content-Length` is dropped rather than rewritten. Re-encodings outside
those two percent-decode rounds (base64, HTML numeric entities, JSON `/`
escapes) are not detected — a recorded residual on WI#395.

Response *bodies* are scrubbed too (WI#395): 3xx bodies echo the redirect
target URL on common edges (Go `net/http`, Apache, Express), so a
credential-injected exchange requests `Accept-Encoding: identity`,
byte-scrubs the body, drops the stale upstream `Content-Length` (hyper
re-frames), and refuses — with 502 — a non-empty body whose coding it
cannot inspect (WI#419): every `Content-Encoding` and `Transfer-Encoding`
field is checked — a duplicate field cannot hide a coding behind an
`identity` first field — with each comma-joined token checked individually;
only `identity` content codings and a single `chunked` transfer coding that
hyper removes (the last element of the last field) pass. `chunked,` or a
trailing empty field leave chunk framing intact; repeated `chunked` can
leave an inner layer. These are refused, and any other transfer-coding
token (`gzip`, `identity`, `chunked;x=1`) is refused regardless of whether
hyper removes the framing. An unreadable coding value is refused too. The
refusal runs only after successful body collection; body-read failures
remain 502. Empty bodies cannot carry a credential echo and are exempt
([WI#429](https://git.lunarwing.org/lunarwing/lunarwing2/-/work_items/429)):
HEAD/304 with `Content-Encoding: gzip` and HEAD/204 with
`Transfer-Encoding: chunked,` preserve the upstream status and empty body,
while response headers still go through the scrub path above.
Unlike headers, the body scrub matches only the raw and form-encoded spellings
exactly; re-encoded body echoes (e.g. a double-encoded `redirect_to`
parameter carried inside a 3xx body) are not detected — a recorded
residual on WI#395. Range/If-Range requests are forwarded, so an upstream
that splits an echo across multipart range boundaries can evade the exact
match the same way (same residual).

### Bind Address

Always binds to **`127.0.0.1`** (localhost only). Port is OS-assigned (port `0`, ephemeral). Falls back to `[::1]` (IPv6 loopback) if IPv4 is unavailable.

Both IPv4 and IPv6 loopback addresses are security-equivalent — they are only reachable from the local machine.

**Reference:** `src/sandbox/proxy/http.rs` — `HttpProxy::start()`, `TcpListener::bind("127.0.0.1:0")`

### Purpose

Acts as an HTTP/HTTPS proxy for sandbox containers. Containers are configured with `http_proxy` / `https_proxy` environment variables pointing to this proxy, so outbound HTTP traffic is routed through it (see the advisory-enforcement caveat above).

### Domain Allowlisting

All requests are validated against a domain allowlist before being forwarded:

- **Empty allowlist = deny all** (fail-closed default)
- Supports exact matches and wildcard patterns (`*.example.com`)
- Validates URL scheme (HTTP/HTTPS only, rejects `ftp://`, `file://`, etc.)

**Reference:** `src/sandbox/proxy/allowlist.rs` — `DomainAllowlist` struct, `is_allowed()` method

### HTTPS Tunneling (CONNECT)

- CONNECT requests for HTTPS tunneling are subject to the same allowlist
- **30-minute timeout** on established tunnels to prevent indefinite holds
- **No MITM**: the proxy cannot inspect or inject credentials into HTTPS traffic (by design — containers that need credentials must use the orchestrator's `/worker/{job_id}/credentials` endpoint)

**Reference:** `src/sandbox/proxy/http.rs` — `handle_connect()` function

### Credential Injection (legacy proxy, HTTP only)

`proxy-enforced` is built with **zero credential mappings**: untrusted sandbox
code cannot make it resolve or inject the daemon's OpenAI, Anthropic, or
LunarWing Cloud keys. Only the explicitly selected legacy `proxy` mode installs
those default mappings. Its resolver reads the daemon's layered environment at
request time: the process environment first, then runtime overrides, then
injected secrets, with empty values treated as unset. It supports bearer tokens,
custom headers such as `X-API-Key`, and query parameters. Injection works only
on plain-HTTP forward requests; CONNECT is
opaque. Consequently a legacy-mode injected secret is sent on the cleartext
network path, even though it never enters the container environment or
filesystem. Operators who do not explicitly accept that risk must use
`proxy-enforced` or `none`.

**References:** `src/sandbox/proxy/mod.rs` — mode-specific credential mappings;
`src/sandbox/proxy/http.rs` — injection block in `forward_request()`

### Hop-by-Hop Header Filtering

The proxy strips hop-by-hop headers to prevent header-based attacks: `connection`, `keep-alive`, `proxy-authenticate`, `proxy-authorization`, `te`, `trailers`, `transfer-encoding`, `upgrade`.

**Reference:** `src/sandbox/proxy/http.rs` — `is_hop_by_hop_header()`

### Container Security

Containers that the generic sandbox spawns (`podman run`/`docker run`) are configured with defense-in-depth:

| Control | Setting | Reference |
|---------|---------|-----------|
| Capabilities | Drop ALL, add only CHOWN | `src/sandbox/cli_runner.rs` — `build_run_args()` |
| Privilege escalation | `no-new-privileges` | `src/sandbox/cli_runner.rs` — `build_run_args()` |
| Root filesystem | Read-only | `src/sandbox/cli_runner.rs` — `--read-only` |
| User | Non-root (`--user 1000:1000`, keep-id userns on podman ≥ 5; docker rootless runs `0:0` inside the userns, rootful docker uses the daemon's uid/gid) | `src/sandbox/cli_runner.rs` — `KeepIdMode`, `user_for()` |
| Process limit | `--pids-limit 256` (explicit; runtime defaults vary) | `src/sandbox/cli_runner.rs` — `build_run_args()`, `default_pids_limit()` |
| Stop grace | `--stop-timeout 10` so kill/rm terminates PID 1 instead of orphaning | `src/sandbox/cli_runner.rs` — `build_run_args()` |
| Seccomp | Runtime default profile (podman/docker default seccomp) — **supported contract**, no custom profile | this document |
| Workspace mount | Policy-selected `ro`/`rw` + SELinux relabel (`,z`) | `src/sandbox/cli_runner.rs` — `build_run_args()` |
| Daemon log mount | `/tenant-logs`, **always `ro`**: the daemon's own secret-scrubbed log copy (`<base>/logs/sandbox/`), daemon-chosen and vetted to expose no protected path (WI#287). Mounted only when `SANDBOX_TENANT_LOGS` is not `off` and the runtime maps the sandbox user onto the daemon uid (docker; podman ≥ 5; podman 4.3+ when the daemon uid is 1000). The copy is capped at INFO, or at DEBUG with `SANDBOX_TENANT_LOGS=debug` | `src/sandbox/mount_guard.rs` — `tenant_logs_mount_source()`; `src/sandbox/cli_runner.rs` — `daemon_owned_mounts_readable()`; `src/tracing_fmt.rs` — `SandboxLogWriter`, `sandbox_log_cap()` |
| Network | `none`, public-only `proxy-enforced`, egress-only `tunnel`, or legacy advisory `proxy` | `src/sandbox/cli_runner.rs`, `src/sandbox/tunnel_sidecar.rs`, this document above |
| Tmpfs | `/tmp` (512 MB), `/home/sandbox/.cargo/registry` (1 GB) | `src/sandbox/cli_runner.rs` — `build_run_args()` |
| Auto-remove | `--rm` + kill-by-name on timeout **and on cancellation** (drop guard) + reaper sweep | `src/sandbox/cli_runner.rs` — `run_container()`, `ContainerCleanupGuard`; `src/orchestrator/reaper.rs` |
| Labels | `lunarwing.sandbox=<RFC3339 created>` for the reaper | `src/sandbox/cli_runner.rs` — `SANDBOX_CONTAINER_LABEL` |
| Output limits | Capped stdout/stderr collection (UTF-8-safe) | `src/sandbox/cli_runner.rs` — `CappedBuf` |
| Timeout | Enforced with process-tree kill + `podman kill` | `src/sandbox/cli_runner.rs` — `run_container()` |

**Seccomp decision (WI#179 concern 5):** the supported contract is the
runtime's default seccomp profile. Podman and Docker both apply a default
seccomp profile that blocks the majority of syscalls; the sandbox does not
set a custom profile because none of the candidate profiles would be portable
across podman and docker without shipping a JSON file to every host. The
explicit `--pids-limit` is set because process limits are NOT covered by
runtime defaults uniformly (docker historically had no default pid limit),
whereas seccomp IS applied by default on both runtimes.

Fail-closed semantics: when the sandbox is enabled and the runtime CLI or
image is unavailable, shell commands **error** with a structured
`[sandbox:<kind>]` envelope (see `SandboxError::kind()`) instead of silently
running on the host.

### Graceful Shutdown

Shutdown is triggered via a `oneshot::Sender` stored on the proxy. The accept loop uses `tokio::select!` to race `listener.accept()` against the shutdown signal. The `stop()` method fires the signal; the loop breaks on the next iteration. Note: `stop()` does not await a join handle, so there is no drain-and-wait for in-flight connections.

**Reference:** `src/sandbox/proxy/http.rs` — `stop()` method, `tokio::select!` loop

---

## Egress Controls

### WASM Tool HTTP Requests

WASM tools execute HTTP requests through the host runtime, subject to:

1. **Endpoint allowlist** — declared in `<tool>.capabilities.json`, validated by `AllowlistValidator`
   - Host matching (exact or wildcard)
   - Path prefix matching
   - HTTP method restriction
   - HTTPS required by default
   - Userinfo in URLs (`user:pass@host`) rejected to prevent allowlist bypass
   - Path traversal (`../`, `%2e%2e/`) normalized and blocked
   - Invalid percent-encoding rejected
   - **Reference:** `src/tools/wasm/allowlist.rs`

2. **Credential injection** — secrets injected at the host boundary by `CredentialInjector`
   - WASM code never sees actual credential values
   - Secrets must be in the tool's `allowed_secrets` list
   - Injection supports: Bearer header, Basic auth, custom header, query parameter
   - **Reference:** `src/tools/wasm/credential_injector.rs`

3. **Leak detection** — `LeakDetector` scans both outbound requests and inbound responses for secret patterns
   - Runs at two points: before sending and after receiving
   - Uses Aho-Corasick for fast multi-pattern matching
   - Blocking errors name only the matched pattern; error values and heuristic logs omit secret-derived previews (WI#432)
   - **Reference:** `crates/lunarwing_safety/src/leak_detector.rs`

4. **Guest-facing redaction (WI#395)** — everything the WASM tool sees from
   one HTTP exchange is redacted once at the trait boundary
   (`Host::http_request`): send errors (URL stripped via `without_url()`),
   early validator errors that quote the injected URL (allowlist deny
   reasons), response headers (a redirect `Location` can echo the
   urlencoded query credential), and response bodies (3xx bodies echo the
   redirect target URL on common edges). Headers are redacted per field
   before serialization — a secret containing `"` or `\` is JSON-escaped in
   the serialized form and would slip past string-level replacement — and
   bodies are scrubbed at the byte level (bodies are not guaranteed UTF-8).
   Because the guest chooses `Accept-Encoding` and this build cannot
   decompress, a credential-injected exchange sends exactly one
   `accept-encoding: identity` (replacing every guest spelling) and removes
   every `TE` offer. A **non-empty** response with any non-identity
   `Content-Encoding` or a `Transfer-Encoding` that keeps chunk framing is
   refused — the guest could otherwise decode an echoed credential itself.
   hyper removes a single `chunked` layer only when the last element of the
   last field is `chunked`, so only that form is inspectable: `chunked,`, a
   `chunked` field followed by an empty field, repeated `chunked`, and
   `gzip, chunked` are refused (WI#430), while `,chunked`, whitespace
   variants, mixed case and an empty field followed by `chunked` pass.
   Empty bodies (including HEAD/204/304 responses) are exempt from this
   encoding refusal; ordinary exchanges keep the guest's own headers and answer.
   Duplicate response fields are comma-joined before the encoding check,
   including on the interceptor path; `Set-Cookie` retains its existing
   last-value behavior because the guest string-map ABI cannot represent
   separate cookies and comma-joining would corrupt them. Unreadable coding
   header values become an opaque sentinel, and malformed `headers_json`
   fails the encoding check closed.
   This also applies to host-managed scoped-service Bearer credentials
   (for example the OCR sidecar): a local service that gzips unconditionally
   must honor the identity request or its non-empty answer will be refused.
   WI#432 adds one deterministic needle plan for errors, headers and bodies:
   raw secrets shorter than four bytes are excluded to prevent response
   mangling, every raw/encoded needle is sorted longest-first, and the covered
   spellings include URL/form encoding, URL-parser forms, JSON string content,
   lower/uppercase hexadecimal, and injected-header credential tokens. An echo
   split across two response header fields replaces both complete values.
   Both hosts share the implementation in `src/tools/wasm/http_security.rs`
   rather than maintaining independent needle plans.
   Residuals: only **proxy headers** get the two-round percent-decode detector;
   proxy bodies and wrapper headers/bodies do not. The wrapper's heuristic
   response leak scan still skips bodies that are not valid UTF-8, but the
   independent byte-level credential scrub does not.
   **Reference:** `src/tools/wasm/wrapper.rs` —
   `StoreData::redact_http_outcome_for_guest`

### WASM Channel Host HTTP Requests

The WASM **channel** host (`src/channels/wasm/wrapper.rs`) applies the same
one-boundary redaction (WI#408): everything the channel guest sees from one
HTTP exchange passes through
`ChannelStoreData::redact_http_outcome_for_guest` at the
`Host::http_request` trait boundary — send and body-read errors (URL
stripped via `without_url()`), early validator errors that quote the
injected URL,
response headers (redacted per field before serialization, so JSON-escaped
secrets in **headers** are caught), and response bodies (byte-level). The
channel host logs response status and size or a fixed failure category.
It omits request URL and header value previews, response bodies and error
text even at debug level.

One deliberate difference from the tool wrapper: the channel host injects
query credentials with `query_pairs_mut().append_pair` — the
`application/x-www-form-urlencoded` spelling, which differs from
`urlencoding::encode` for space, `~` and `*` — so redaction scrubs the raw
spelling plus every encoded spelling the host itself can put on the wire:
`urlencoding::encode`, the form spelling, the WHATWG URL-parser spellings a
placeholder substituted raw into a URL path or query takes when reqwest
re-parses the injected URL, the upstream-parsed spellings of a raw query
placeholder (`+` read as a space, `%XX` escapes decoded), and the
credential token of every injected header value (the Basic-auth
`base64(user:secret)` token never contains the raw secret). The WI#432 plan
also covers JSON string content and lower/uppercase hexadecimal, excludes raw
secrets shorter than four bytes, sorts every needle longest-first, and
replaces both complete fields when an echo is split across two headers. Two further
placeholder rules keep parsed spellings of the secret out of guest-visible
text: a URL placeholder whose value contains `#` or an ASCII control
character is refused before injection (the WHATWG parser cuts the URL at
`#` and drops tab/newline, so such a substitution never delivered the
credential intact), and when a placeholder was injected the allowlist deny
reason is computed from the guest's own URL (naming `{PLACEHOLDER}`),
because a reason computed from the injected URL would quote parsed URL
parts — percent-decoded, Debug-escaped, cut at `#`/`?` — in spellings no
needle matches.

As in the tool wrapper (HJ-1/HQ-1/HQ-2 parity): a credential-injected
exchange (placeholder URL/header or host credential applied) sends exactly
one `accept-encoding: identity` (replacing every guest spelling) and
removes every `TE` offer; a **non-empty** response whose `Content-Encoding`
carries any non-identity token or whose `Transfer-Encoding` keeps framing
is refused at the boundary ("encoded body cannot be inspected"). Only a
single `chunked` coding that hyper removes (the last element of the
comma-joined value) is inspectable; `chunked,`, a trailing empty field,
repeated `chunked` fields, and `gzip, chunked` all leave framing or a
coding in the body and are refused. Duplicate response fields are
comma-joined before the check
(`Set-Cookie` keeps last-value behaviour — it cannot be comma-joined),
unreadable coding values become an opaque sentinel, and malformed
`headers_json` fails closed. Ordinary exchanges keep the guest's own
encoding and answer. The client never follows redirects
(`redirect::Policy::none()`): reqwest's default policy forwards custom
credential headers to the redirect target and would bypass the HTTP
allowlist, so the guest receives the (redacted) 3xx instead.

WI#432 closes the former WI#408 residuals. Credentialed exchanges also drop
`Range` and `If-Range`, and a `206 Partial Content` response is refused at the
redaction boundary, so a guest cannot reassemble an echo from byte ranges;
ordinary exchanges retain their range semantics. Both hosts use the shared
`vet_http_target` guard. It canonicalizes IPv4-mapped, IPv4-compatible,
NAT64-embedded, 6to4 and Teredo-embedded addresses before applying the
special-use IPv4/IPv6 and multicast blocklists, and reqwest clients (including
OAuth refresh) pin the exact vetted DNS answers instead of resolving a second
time. General
private-target access requires the separate, default-off
`WASM_HTTP_ALLOW_PRIVATE_IPS=1` opt-in; the daemon's `ALLOW_PRIVATE_IPS=1`
setting for Postgres, TensorZero and other private infrastructure does not
disable these WASM guards. The host-configured vision/voice sidecar is a
narrow tool-host exception tied to a **local** exact configured origin and
`/v1/` scope (with the extension allowlist and method restrictions still
applied). Each channel host independently exempts only the exact scheme, host
and port of its configured loopback bridge, adapter, relay or Multica URL;
other hostnames, wildcard targets and different origins stay guarded, so the
shipped local channels work without a blanket private-target bypass. Response
bodies stream through the same capped collector: declared lengths are checked
up front, actual chunks are checked as they arrive, and reading stops at the
first over-limit chunk instead of after full buffering. Stream errors still
pass through `without_url()`.

**Proxy behaviour of vetted requests (WI#503, WI#536).** A vetted WASM HTTP
target is always connected to directly: `VettedHttpTarget::pin_client` clears
every proxy (`reqwest::ClientBuilder::no_proxy()`) in addition to pinning the
vetted answers, so `HTTP_PROXY`/`HTTPS_PROXY`/`ALL_PROXY` in the daemon
environment cannot route the request to a proxy that resolves the hostname
itself and reopens the DNS-rebinding gap. The tool host, the channel host and
the OAuth refresh client all build their client through `pin_client`, so all
three are covered. The built-in skill fetch lane also clears every proxy on
its client, whether the URL contains a literal address or the client is pinned
to validated DNS answers. It delegates address classification to the same
`http_security::is_private_ip` helper as the WASM lane, including the 6to4,
Teredo and other embedded or special-use address checks; it has no
`WASM_HTTP_ALLOW_PRIVATE_IPS` opt-out. Requests that are not vetted (the
explicit `WASM_HTTP_ALLOW_PRIVATE_IPS=1` opt-in, channel bridge/loopback
exemptions, and the host-scoped local sidecar) keep their normal proxy
handling.

**Reference:** `src/channels/wasm/wrapper.rs` —
`ChannelStoreData::redact_http_outcome_for_guest`

### Daemon Log Scrubbing and `/tenant-logs` (WI#287)

**Decision: scrub at write time (option A), and give the sandbox only the
scrubbed copy.** Every daemon log sink goes through one `LogScrubber`
(`crates/lunarwing_safety/src/log_scrubber.rs`, built by
`tracing_fmt::daemon_log_scrubber`):

- process stderr, which lands in the journal on systemd (single-node and
  multi-tenant), in `<base>/logs/daemon.stderr.log` under
  `lunarwing service install` on OpenRC and launchd, in
  `/var/log/lunarwing/lunarwing.err` under the committed OpenRC template
  (`systemd/lunarwing.openrc`), and in `<tenant root>/logs/lunarwing.err` on
  multi-tenant OpenRC. It is scrubbed before the 500-byte terminal cut;
- the SSE log stream (`/api/logs/events` and its history);
- `<base>/logs/sandbox/daemon.log`, the copy the sandbox sees.

What is masked:

- **Shapes:** the default leak shapes, with the 64-hex heuristic promoted from
  warn to redact for logs because it is the gateway token's own shape. Any
  standalone 64-hex value, SHA-256 digests included, therefore shows as
  `[REDACTED]` in daemon logs. Log-only shapes add credentials in URLs
  (`scheme://user:password@`), secret-named query parameters (`?token=`,
  `&client_secret=`, `&password=`, `&pwd=`, `X-Amz-Signature=`, ...), and
  `Authorization:`/`Bearer` values containing `+`, `/`, `=` or `%`, also inside
  quoted header-map dumps. The log-only shapes do not change tool-output or
  outbound-HTTP scanning.
- **Known values** of at least 12 bytes: the values of secret-named
  environment variables (`*TOKEN*`, `*SECRET*`, `*PASSWORD*`, `*PASSWD*`,
  `*API_KEY*`, `*PRIVATE_KEY*`, `*MASTER_KEY*`; `*_FILE`, `*_PATH` and `*_DIR`
  names point at secrets and are skipped), and the password of any URL-valued
  environment variable such as `DATABASE_URL`, as written and percent-decoded.
  Values learned after startup are registered through
  `tracing_fmt::register_log_secret`: the gateway token in
  `GatewayChannel::new` (generated, or loaded from DB settings on single-node
  installs, so never in the environment there), every value of the
  secrets-store overlay (`config::inject_single_var`, `merge_injected_vars`:
  LLM keys, `HTTP_WEBHOOK_SECRET`, `SECRETS_MASTER_KEY`, wizard keys), and
  secret-named runtime overrides (`config::set_runtime_env`, e.g.
  `LUNARWING_CLOUD_API_KEY` after an interactive login).

Every occurrence of every known value is found, overlapping ones included,
and all ranges (known values and shapes, in the original record's
coordinates) are merged before one masking pass. `LeakDetector`'s own
redaction merges nested and overlapping ranges the same way, so no
combination of matches re-emits the tail of a secret. Block-class records are
replaced whole; redact-class matches are masked in place. The stderr layer
colors field names, so stderr events are scrubbed with their color (SGR)
sequences stripped: a clean event keeps its colors, a redacted one is written
plain. Only SGR sequences are stripped, so a stray escape in a field value
cannot swallow the first characters of a token and hide it.

**Raw logs are never mounted, and the agent cannot reach them as a
`workdir`.** systemd hosts have no log files (journal). The committed OpenRC
template exports its log directories as `LUNARWING_SERVICE_LOG_DIRS`, which
`mount_guard::resolve_protected_paths` adds to `SANDBOX_PROTECTED_PATHS`. It
never exports `SANDBOX_PROTECTED_PATHS` itself: the daemon loads `./.env` and
`<base>/.env` without overriding the environment, so an exported value would
silently shadow an operator's setting there. `lunarwing service install`
(OpenRC and launchd) logs inside `<base>`, which is protected; the multi-tenant
`<root>/logs` directory, which also holds other services' raw logs (proxy,
xmpp-bridge, weechat, darkirc, babysitters), is protected by the
`add_mt_tenant_siblings` rule and the mt-admin `SANDBOX_PROTECTED_PATHS`
render, and the harness layout (`TEST_ROOT/{logs,state}`) by the same sibling
rule. A custom redirect elsewhere belongs in `SANDBOX_PROTECTED_PATHS`.

`add_mt_tenant_siblings` (WI#441) no longer depends on the base component being
literally named `state`: that name is still honoured on its own, and a base
whose parent carries the structural MT tenant-root marker (the sibling
`env/lunarwing.env` credential file plus a `run/` or `logs/` directory) gets
`<root>/env`, `<root>/run` and `<root>/logs` covered too. A non-standard MT
layout (`data/state`, `var`, `store`) therefore
keeps sibling coverage instead of silently falling back to the unprotected
condition WI#209 fixed. An ordinary single-node home containing a Python
`env/` virtualenv and `run/` or `logs/` is not an MT root without that credential
file; its unrelated sibling directories remain mountable and unmasked. The
literal `state` base-name fallback remains available before tenant files exist,
and explicit protected paths are never removed by the heuristic.

When neither `SANDBOX_PROTECTED_PATHS` nor `LUNARWING_SERVICE_LOG_DIRS` names
anything, `resolve_protected_paths` logs **one `warn!` per boot** naming the
resolved base dir and whether coverage came from the structural heuristic
(WI#441). An absent list is correct for single-node installs but is a degrade
in multi-tenant ones, and it used to be invisible apart from reading source.
The boot banner prints the gateway URL with `?token=` on every start when the CLI
channel is enabled; when stdout is not a terminal (a redirect into one of
these files) the token is replaced by
`<hidden: GATEWAY_AUTH_TOKEN, or lunarwing config get channels.gateway_auth_token>`.

**The mount.** The shell sandbox mounts `<base>/logs/sandbox/` read-only at
`/tenant-logs` (`daemon.log`, rotated to `daemon.log.1` at 8 MiB; 4 KiB per
event). `SANDBOX_TENANT_LOGS` selects what the copy holds: `info` (default,
also rendered by mt-admin) caps it at INFO whatever the runtime level; `debug`
follows the runtime level up to DEBUG, where the per-tool-call lines are, and
never TRACE; `off` writes no copy and mounts nothing (for a single-node daemon
shared by several users, whose agents would otherwise all read one copy). The
mount stays for `--network none` runs, including both the explicit `none`
tier and `proxy-enforced`; no direct container network exists in either case.
The
file is `0600` in a `0700` directory owned by the daemon, so it is mounted
only where the runtime maps the sandbox user onto the daemon's uid
(`cli_runner::daemon_owned_mounts_readable`): docker (rootful runs as the
daemon's euid, rootless maps container root onto the host user), podman ≥ 5
(`keep-id:uid=1000`), or podman 4.3+ (`keep-id`) when the daemon uid is 1000.
Older podman and other uids get no mount, and the shell tool's description
only says the logs are there "if /tenant-logs exists".

Limits: only tracing output of the daemon is scrubbed. Raw
`println!`/`eprintln!` and panic output, and other processes (CLI commands,
workers, bridges, which use plain `fmt` subscribers), are not. A secret is
recognized only by a shape or a known value; values under 12 bytes are never
matched literally; URL userinfo whose password holds an unencoded `/` or `@`
is not matched by shape. Credentials decrypted on demand from the secrets
store (channel, MCP and OAuth credentials) are deliberately not registered:
`DecryptedSecret` zeroizes after use, and registering every decrypt would keep
the plaintext for the process lifetime, so they are caught by shape only.
Docker `userns-remap` is not detected (the copy is then unreadable, not
exposed). Log lines the agent reads are still untrusted text and pass through
the usual tool-output sanitization.

Short secrets therefore cannot rely on the scrubber, and DM pairing codes are
the case to watch: they are eight bytes from a 32-character alphabet, so no
shape and no literal match covers them. No pairing producer logs the code, or
any reversible form of it, on a first or a repeat request (WI#1170). The XMPP,
Signal, darkirc and WeeChat relay pairing events log only the sender and
whether the request was newly created; the code reaches the sender in the
pairing reply and the operator through `lunarwing pairing list <channel>`,
which needs the operator's own access. Guest upsert and send failures name
the failed operation only: an upstream error may echo the reply. The host
records a store or HTTP failure category, or the HTTP response status.
The scrubber's 12-byte floor is
unchanged: lowering it, or keeping pairing codes registered for the process
lifetime, would mask ordinary words in unrelated records.

### LunarVision Service Clients

`VISION_SERVICE_URL` is operator-controlled. Both the automatic XMPP enrichment
client and bundled `vision-analyze` WASM tool accept plaintext HTTP only for
loopback or `host.containers.internal`; external instances must use HTTPS. Base
URLs cannot contain userinfo, a path, query, or fragment.

The automatic client disables redirects and environment proxies, uses bounded
connect/request timeouts, caps responses at 1 MiB, and holds
`VISION_AUTH_TOKEN` in `SecretString`. The WASM host rewrites the tool's HTTP
capability to the configured host and `/v1/` POST path, then applies an additional
request-time exact-origin check covering scheme, host, and port. Its bearer token
is injected only after leak scanning and only for that exact origin/path. Local
service calls bypass proxies; external HTTPS calls retain normal outbound proxy
support. The managed external lifecycle accepts bearer tokens only through a
one-line file, health-gates the remote endpoint, and stores only its non-secret
URL/mode in the ports registry.

**References:** `src/vision_enrichment.rs`, `src/tools/wasm/wrapper.rs`,
`scripts/mt-admin-lib/02-containers.sh`

### Built-in HTTP Tool

The `http` tool (`src/tools/builtin/http.rs`) has its own SSRF protections:

| Protection | Details | Reference |
|-----------|---------|-----------|
| HTTPS only | Rejects `http://` URLs | `http.rs` — scheme check |
| Localhost blocked | Rejects `localhost` and `*.localhost` | `http.rs` — host check |
| Private IP blocked | Rejects RFC 1918, loopback, link-local, multicast, unspecified | `http.rs` — `is_disallowed_ip()` |
| DNS rebinding | Resolves hostname and checks all resolved IPs against blocklist | `http.rs` — DNS resolution block |
| Cloud metadata | Blocks `169.254.169.254` (AWS/GCP metadata endpoint) | `http.rs` — `is_disallowed_ip()` |
| Redirect blocking | Returns error on 3xx responses (prevents SSRF via redirect) | `http.rs` — status code check |
| Response size limit | **5 MB** max, enforced both via Content-Length header and streaming | `http.rs` — `MAX_RESPONSE_SIZE` constant, streaming cap |
| Outbound leak scan | Scans URL, headers, and body for secrets before sending | `http.rs` — `LeakDetector::scan_http_request()` |
| Approval required | Requires user approval before execution | `http.rs` — `requires_approval()` returns `true` |
| Timeout | 30 seconds default | `http.rs` — `reqwest::Client` builder |
| No redirects | `redirect::Policy::none()` — redirects are not followed | `http.rs` — `reqwest::Client` builder |

### MCP Client

MCP servers are external processes accessed via HTTP. The MCP client (`src/tools/mcp/client.rs`) uses `reqwest` with a 30-second timeout but has **no SSRF protections** — it connects to whatever URL is configured for the MCP server.

This is by design: MCP server URLs come from **operator-controlled configuration** (config files, environment variables, or the CLI `tool install` command), not from user input or LLM output. A compromised config file is outside LunarWing's threat model — it would imply the operator's machine is already compromised.

**Reference:** `src/tools/mcp/client.rs` — `reqwest::Client` builder

### Sandbox Domain Allowlists

In `proxy` and `proxy-enforced` modes, HTTP traffic uses the proxy's domain allowlist. `none` has no egress; `tunnel` bypasses this HTTP allowlist — its reachability is the tunnel's routes/ACLs behind the sidecar's output chain. The proxy allowlist is built from `default_allowlist()` plus additional domains from `SANDBOX_EXTRA_DOMAINS` (comma-separated) or `extra_allowed_domains`.

The WI#537 default set is deliberately limited to development and configured API destinations:

- Package registries: `crates.io`, `static.crates.io`, `index.crates.io`, `registry.npmjs.org`, `proxy.golang.org`, `pypi.org`, `files.pythonhosted.org`
- Documentation: `docs.rs`, `doc.rust-lang.org`, `nodejs.org`, `go.dev`, `docs.python.org`
- Version control: `github.com`, `raw.githubusercontent.com`, `api.github.com`, `codeload.github.com`
- APIs: `api.openai.com`, `api.anthropic.com`, `api.lunarwing.org`

In `proxy-enforced` mode these names are still subject to public-IP validation and DNS pinning; an allowlisted name cannot target host loopback, private networks, another tenant, or cloud metadata.

The allowlist restricts **destinations, not methods**. In particular, HTTPS
CONNECT hides the method, so GitHub pushes/API writes and `npm publish` are not
blocked. A prompt-injected process carrying an attacker's token can therefore
send workspace data to that attacker's account. This is inherent in standard
egress: operators who need no exfiltration path must select `none`.

**References:** `src/sandbox/config.rs` — `default_allowlist()`; `src/config/sandbox.rs` — sandbox allowlist assembly

---

## Authentication Mechanisms Summary

| Mechanism | Constant-Time | Used By | Reference |
|-----------|:------------:|---------|-----------|
| Gateway bearer token | Yes | Web gateway (header + query) | `src/channels/web/auth.rs` — `auth_middleware()` |
| Webhook shared secret | Yes | HTTP webhook (`ct_eq` comparison) | `src/channels/http.rs` — `webhook_handler()` |
| Per-job bearer token | Yes | Orchestrator worker API | `src/orchestrator/auth.rs` — `TokenStore::validate()` |
| OAuth callback | N/A | CLI OAuth flow (no auth, loopback-only) | `src/cli/oauth_defaults.rs` — `bind_callback_listener()` |
| Sandbox proxy | N/A | No auth (loopback-only, ephemeral) | `src/sandbox/proxy/http.rs` — `SandboxProxy::start()` |

---

## Known Security Findings

### Open

#### F-2. No TLS at the application layer

**Severity:** Low (for local deployment)
**Details:** None of the listeners terminate TLS. All communication is plain HTTP.
**Mitigation:** The web gateway and OAuth callback bind to loopback by default. For production, users are expected to front the gateway with a TLS reverse proxy (such as nginx or Caddy), NetBird Reverse Proxy, a custom managed tunnel, or an externally managed HTTPS tunnel configured through `TUNNEL_URL`.
**Recommendation:** Document the requirement for a TLS-terminating reverse proxy in deployment guides.

#### F-3. Orchestrator binds to `0.0.0.0` on Linux

**Severity:** Medium
**Location:** `src/orchestrator/api.rs` — platform-conditional bind in `OrchestratorApi::start()`
**Details:** On Linux, the orchestrator API binds to all interfaces because Docker containers reach the host via the bridge gateway (`172.17.0.1`), not loopback. This means the API is reachable from any network interface on the host.
**Mitigation:** All `/worker/*` endpoints require per-job bearer tokens (constant-time, cryptographically random). The `/health` endpoint is the only unauthenticated route and returns only `"ok"`. Firewall rules should block external access to port 50051.
**Recommendation:** Document firewall requirements for Linux deployments. Consider binding to the Docker bridge IP (`172.17.0.1`) instead of `0.0.0.0`.

#### F-6. WebSocket/SSE connection limit

**Severity:** Info
**Details:** The `SseManager` enforces a hard limit of **100 concurrent connections** (`MAX_CONNECTIONS` constant in `src/channels/web/sse.rs`). Both SSE subscribers and WebSocket connections share this counter. When exceeded, new WebSocket upgrades are rejected with a warning log and the connection is immediately closed.
**Reference:** `src/channels/web/sse.rs` — `MAX_CONNECTIONS`, `src/channels/web/ws.rs` — `handle_ws_connection()` early return

#### F-7. Orchestrator API has no rate limiting

**Severity:** Low
**Details:** The orchestrator API has no request-rate throttling. A compromised container could spam authenticated endpoints (e.g., `/worker/{job_id}/llm/complete`) to drive up LLM costs or degrade service for other jobs.
**Mitigation:** Tokens are scoped per-job, limiting blast radius. Container execution is time-bounded by the sandbox timeout, which caps the abuse window.
**Recommendation:** Consider adding per-token rate limiting on the LLM proxy endpoints.

#### F-8. Orchestrator API has no graceful shutdown

**Severity:** Info
**Details:** The orchestrator calls `axum::serve(listener, router).await?` without `.with_graceful_shutdown()`. In-flight requests (including LLM proxy calls) may be interrupted during process shutdown.
**Reference:** `src/orchestrator/api.rs` — `OrchestratorApi::start()`

### Resolved / Mitigated

<details>
<summary>Resolved and mitigated findings (click to expand)</summary>

#### F-1. ~~Webhook secret comparison is not constant-time~~ (Resolved)

**Severity:** Low
**Location:** `src/channels/http.rs` — `webhook_handler()`
**Status:** Resolved — webhook secret now uses `subtle::ConstantTimeEq` (`ct_eq`), consistent with web gateway and orchestrator auth.

#### F-4. ~~HTTP webhook server binds to `0.0.0.0` by default~~ (Mitigated)

**Severity:** Low
**Location:** `src/config.rs`, `src/main.rs`
**Status:** Mitigated — a `tracing::warn!` is now emitted at startup when the webhook server binds to an unspecified address (`0.0.0.0` or `::`), advising operators to set `HTTP_HOST=127.0.0.1` to restrict to localhost. The default bind address remains `0.0.0.0`, so webhook exposure is still controlled by operator configuration and external network controls (firewalls, ingress rules).

#### F-5. ~~Missing security headers on web gateway~~ (Mitigated)

**Severity:** Low
**Status:** Mitigated — `X-Content-Type-Options: nosniff` and `X-Frame-Options: DENY` are now set on all gateway responses via `SetResponseHeaderLayer::if_not_present`. Layer ordering ensures these headers are applied even to error responses generated by inner layers (e.g., `DefaultBodyLimit` 413 rejections).

</details>

---

## Review Checklist for Network Changes

Use this checklist for any PR that adds or modifies network-facing code.

### New Listener

- [ ] **Bind address**: Does it bind to loopback (`127.0.0.1`) or all interfaces (`0.0.0.0`)? Justify if `0.0.0.0`.
- [ ] **Port configuration**: Is the port configurable via env var? Is a sensible default set?
- [ ] **Authentication**: Is auth required? If yes, is it constant-time? If no, why not?
- [ ] **Rate limiting**: Is there a rate limiter? What are the limits?
- [ ] **Body size limit**: Is `DefaultBodyLimit` (or equivalent) set?
- [ ] **Content-Type validation**: Does the handler validate Content-Type (e.g., via axum `Json<T>` extractor)?
- [ ] **Graceful shutdown**: Does the listener support graceful shutdown via oneshot or similar?
- [ ] **Inventory update**: Is this document updated with the new listener?

### New Route on Existing Listener

- [ ] **Auth layer**: Is the route behind the auth middleware? If public, why?
- [ ] **Input validation**: Are path parameters, query parameters, and body fields validated?
- [ ] **Error responses**: Do error responses avoid leaking internal details?

### Egress (Outbound HTTP)

- [ ] **SSRF protection**: Does the code block private IPs, localhost, and cloud metadata endpoints?
- [ ] **DNS rebinding**: Are resolved IPs checked (not just the hostname)?
- [ ] **Redirect handling**: Are redirects blocked or validated?
- [ ] **Response size**: Is there a max response size?
- [ ] **Timeout**: Is a request timeout set?
- [ ] **Leak detection**: Is the outbound request scanned for secrets?

### Credential Handling

- [ ] **Constant-time comparison**: Are secrets compared with `subtle::ConstantTimeEq`?
- [ ] **No logging**: Are credentials excluded from log messages?
- [ ] **Ephemeral storage**: Are tokens stored in memory only (not persisted)?
- [ ] **Scope**: Are credentials scoped to the minimum necessary (per-job, per-tool)?
- [ ] **Revocation**: Are credentials revoked when no longer needed?

### Container / Sandbox

- [ ] **Capabilities**: Are all capabilities dropped except what's needed?
- [ ] **Filesystem**: Is the root filesystem read-only?
- [ ] **User**: Does the container run as non-root?
- [ ] **Network**: Is network access routed through the proxy?
- [ ] **Timeout**: Is there an execution timeout with forced cleanup?
- [ ] **Output limits**: Are stdout/stderr capped?
