# pebble4lunarwing

WebSocket bridge that integrates the [Pebble](https://github.com/nanogpt-community/pebble) agentic coding harness as a LunarWing external worker.

## Quick Start

### Native

```bash
cargo build --release
PEBBLE_BIN=../pebble/target/release/pebble \
WORKSPACE_ROOT=/tmp/workspace \
./target/release/pebble4lunarwing
```

### Docker

```bash
docker compose build
docker compose up -d pebble-worker
```

The Dockerfile pins upstream Pebble to a reviewed commit and supplies a
reviewed `PEBBLE_LOCK_SHA256` default for `upstream/Cargo.lock`. Plain Docker
builds, both Compose services, mt-admin's Docker/Podman builders, and CI use
that same default without an extra argument. The build rejects a digest
mismatch and compares complete parsed package records — keyed by
`(name, version, source)` so multi-version crates are fully covered — against
the pinned upstream lock. The reviewed allowlist is maintained in
`scripts/verify_upstream_lock.py` (`ALLOWED_PACKAGES`), whose header comment
records the reason and date for every entry; it currently holds eighteen
names, and only those may differ from the pinned upstream lock:

`chacha20`, `clipboard-win`, `fd-lock`, `form_urlencoded`, `hyper`,
`pin-project-lite`, `pulldown-cmark`, `quinn`, `quinn-proto`, `quinn-udp`,
`rustix`, `rustls`, `rustls-webpki`, `serde_json`, `tokio`, `url`, `want`,
`webpki-roots`.

Reasons, newest first: WI#1358 (2027-01-02) raises `tokio` 1.53.3 → 1.53.5 (the
newest patch on the 1.53 LTS line), `rustls` 0.23.46 → 0.23.49 and `hyper`
1.10.1 → 1.13.1; hyper 1.13.1 activates `futures-channel` only behind its
`client`/`server` features, which this lock does not resolve, so hyper's record
loses that one edge, and its raised `want ^0.3.2` requirement moves `want`
0.3.1 → 0.3.2 — `hyper` and `want` are the only allowlist additions this refresh
needs. `h2` stays absent (the `http2` feature is off), so hyper's raised
`h2 ^0.4.16` requirement adds no record. WI#1087 raised `serde_json` to 1.0.157
(RUSTSEC-2026-0649/0650); `pin-project-lite` 0.2.19 replaced a yanked pin;
`url` 2.5.9 (RUSTSEC-2026-0592) moved `form_urlencoded` 1.2.3 with it; WI#610
raised `rustix` to 1.1.6 (RUSTSEC-2026-0486), which re-pointed `fd-lock`'s rustix
edge; the 2026-10-24 refresh covered `quinn`/`quinn-proto`/`quinn-udp`
(RUSTSEC-2026-0338/0339/0340/0341/0342), `tokio` (RUSTSEC-2026-0386) and the
yanked `clipboard-win` pin; `pulldown-cmark` 0.13.6 clears
RUSTSEC-2026-0414/0433, both of which need the wikilinks option pebble enables
through `Options::all()`; rustls 0.23.46+ clears RUSTSEC-2026-0285 and WI#409's
RUSTSEC-2026-0346/0347/0348/0349; `rustls-webpki` 0.103.16 and `webpki-roots`
1.0.10 clear CVE-2026-111943 (RUSTSEC-2026-0382/0381, the distrusted emSign
intermediates pair); and `chacha20` 0.10.2 retires upstream's yanked 0.10.1 pin.
Package additions, removals, or source/checksum/dependency edits outside that
allowlist fail even when a caller supplies a matching digest override, and a
no-op override fails too, so the input is retired once upstream ships its own
fix. Update the reviewed digest together with any intentional lock change; CI
checks they match.

The build also applies `patches/wi477-request-events.patch` at that exact ref
and hashes it into CI worker inputs. Its request start/finish and retry markers
are emitted only when the bridge sets `PEBBLE_LUNARWING_REQUEST_EVENTS=1`, so
ordinary Pebble CLI JSON is unchanged. The bridge uses them for indexed,
elapsed-time heartbeats (`PEBBLE_PROGRESS_HEARTBEAT_MS`, default 120000) and
visible retry events. `PEBBLE_API_TIMEOUT_SECS=600` is the native per-attempt
API deadline; see `docs/ops/WORKER-CONTAINERS.md` → "LLM request latency,
heartbeats and timeouts".

`patches/wi1327-merge-tool-results.patch` (WI#1327, applied after the WI#477
patch and also hashed into CI worker inputs) fixes the nano-gpt `/v1/messages`
round trip for parallel tool calls. Upstream stores each tool result as its own
`ConversationMessage`, which converts into several consecutive `user` messages;
the provider's validator requires the `tool_result` blocks for an assistant
turn's `tool_use` blocks in the single following user message and rejects the
split form with `400 ... missing tool_result blocks for tool_use ids`. The
patch merges adjacent tool-result-only user messages in `convert_messages`, so
a multi-tool turn completes instead of exiting 1. A deployed worker image from
before this patch must be rebuilt to pick it up.

Fast regression checks (no image build):

```bash
# From the repository root, with Python >= 3.11 and PyYAML installed:
python3 .gitlab/scripts/validate_config.py
python3 -m unittest discover -s .gitlab/tests -p 'test_*.py'
bash ic/scripts/tests/test-mt-admin-pebble-build-inputs.sh
```

### CLI mode (one-shot)

```bash
docker compose --profile cli run pebble-cli prompt "hello world"
```

## LunarWing Configuration

Add to `config.toml` under `LUNARWING_BASE_DIR`:

```toml
[[sandbox.external_workers]]
name = "pebble"
url = "ws://localhost:9090/ws/agent"
timeout_ms = 3600000
prompt_context = { max_messages = 12, max_chars_per_message = 2000, max_total_chars = 12000 }
```

The agent logs `External workers configured: pebble` on startup.

## Usage

```
create_job(title: "Fix the tests", description: "Run cargo test and fix failures", mode: "pebble")
```

Add `context_scope: "recent"` to include bounded user/assistant messages from
current conversation. Default `none` sends no history. History is untrusted
reference JSON; task remains authoritative. Metadata, identity, environment,
system prompts, and tool results never enter worker prompt. Configured limits
cannot exceed 50 messages, 10,000 characters per message, or 50,000 total.

External jobs default to `wait=false`; use `job_events <id>` and `job_status <id>`
to monitor progress.

## Environment Variables

See `.env.example` for the full list with descriptions.

## Health Endpoints

- `GET /health` — Worker status, uptime, version
- `GET /ready` — WebSocket readiness and connection count

## Exposure Policy (WI#357)

Workers must never self-expose: no own tunnels, relays, pairing links, or
public listeners, and no publishing session content to third-party services.
LunarWing owns every public exposure path through the daemon's tunnel; the
only instruction channel into this worker is the daemon's job dispatch → the
bridge → pebble on loopback. Upstream pebble has no listener/pairing/sharing
surface; its one outbound footgun is `pebble self-update` (fetches GitHub
releases and replaces the binary). A PATH wrapper refuses that command and
honours no environment override; direct execution of
`/usr/local/lib/pebble/pebble` remains possible, but the root-owned binary
and parent directory prevent replacement. The wrapper is a naive-use guard,
not a boundary, and the fetch remains subject to the deferred egress
allowlist (WI#424). Spawned pebble processes drop to the task uid via
setpriv on the rootless lane (WI#400), while the rootful launch runs the
whole container as the tenant uid (WI#422). The rootless agent therefore
cannot replace the bridge binary; on the rootful lane the agent shares the
bridge's uid by design and can signal or trace it and read its environment.
**WI#425 AC4 remains open:** the rootless bridge still pins `USER 0:0`, so the
original non-root-container criterion is not met. Merely changing the bridge
to the task uid would collapse WI#400's credential split; the maintainer's
pending split-container decision must preserve separate non-root bridge and
task identities instead. Keep the pinned `PEBBLE_LOCK_SHA256` build contract
intact. Full policy, controls, and the per-bump checklist:
`docs/ops/WORKER-CONTAINERS.md` → "Worker exposure policy (WI#357)".

## Tool proxy (WI#324)

The bridge binary ships the worker-side half of the WI#324 tenant tool
proxy: a per-task unix-socket relay (`src/tool_proxy.rs`) plus a thin stdio
MCP server (`pebble4lunarwing mcp-shim`, `src/mcp_shim.rs`) that pebble
spawns (once for tool discovery, then once per tool call) from the baked
`mcpServers.lunarwing` entry in
`$PEBBLE_CONFIG_HOME/settings.json` (`/etc/lunarwing/pebble`; root-owned
0444 in a 0555 directory — with the WI#400 split, task code no longer
runs as container root, so the directory is no longer writable by it;
pebble's own state files in the same directory are the reason the config
home is otherwise read-only for the task uid).
The executor injects `LUNARWING_TASK_ID` / `LUNARWING_TOOL_PROXY_SOCKET`
into each pebble process (after task-supplied env, so they cannot be
shadowed; both keys are also stripped from inherited and task-supplied env
alongside `AGENT_AUTH_TOKEN`), and pebble passes its env through to the MCP
child. The shim translates MCP `tools/list` / `tools/call` into
`tool_list` / `tool_call` frames on the hub WebSocket; tools appear to the
agent as `mcp__lunarwing__<name>`. The hub stays deny-by-default until the
worker's `tool_allowlist` (or `cron.tool_allowlist` for tick jobs) grants
phase-1 names; without the proxy env the shim advertises zero tools.
Pebble merges project-scope `.pebble/settings.json` from the task
workspace, so workspace content can shadow or disable the `lunarwing`
entry — the hub stays authoritative either way. Design doc:
`docs/proposals/EXTERNAL-WORKER-TOOL-PROXY.md`.

## Protocol

Speaks the `lunarwing-agent-v1` WebSocket subprotocol (the legacy `ironclaw-agent-v1` alias is no longer accepted). See `../opencode4lunarwing/agent_comm_protocol.json` for the full spec.
