# SSH Delivery Mechanisms

Worker socket
mounts are owned by `ic/scripts/mt-admin-lib/09-worker-config.sh` and generated
units; direct execution by `ic/src/tools/builtin/{ssh,ssh_git}.rs` and
`ic/src/bridge/ssh_client.rs`; WASM access by `ic/src/tools/wasm/wrapper.rs`.
Since the WI#454 non-root split, the agent-socket mount is attached to the
lane's **task** container (`TASK_MOUNTS` in `09-worker-config.sh`), not a single
worker container. WI#424 adds a separate network requirement for worker SSH: the
tenant's egress allowlist must permit the destination host and port. The signing
socket does not grant network reachability. Pebble, OpenCode and OpenCode2
install `openssh-client` in their runtime images. Kimi and LunarDepth receive
no SSH-agent mount; Kimi still ships `openssh-client` for direct SSH operations
without harness-agent authentication, so an installed client alone does not
imply agent-socket access.
**Core design:** [`SSH_AGENT_HARNESS.md`](SSH_AGENT_HARNESS.md) — the per-tenant bridge, agent socket, secrets, and host-key verifier that all three mechanisms share.
**Operator setup:** [`../ops/SSH-HARNESS-SETUP.md`](../ops/SSH-HARNESS-SETUP.md)

The SSH harness gives the agent one shared foundation (host config in
`config.toml`, private keys in the encrypted secrets store, an in-process
ssh-agent, and a host-key verifier — see the core design doc). On top of that
foundation there are **three ways the agent actually runs SSH work**. This doc
covers all three as-built: what each is, when to use it, its security posture,
and how to enable it.

> **Shared key-handling invariant:** runtime credentials are loaded from the
> encrypted secrets store inside the daemon; these mechanisms do not hand raw
> private keys to the model or worker containers. Default mt-admin provisioning
> still leaves a mode-0600 source key in the tenant's `~/.ssh/` and retains a
> staging copy until upload succeeds; see the core design's provisioning caveat.
> Host targeting differs by mechanism. Built-in `ssh`, `ssh_git`, and WASM `ssh` require a configured
> `[[ssh.hosts]]` alias (and WASM narrows it again per tool). Worker mode receives
> a generic signing socket: its ordinary SSH client chooses the destination, so
> the configured host map is **not** an egress allowlist for that path.

---

## At a glance

| | **Worker mode** (Option 1) | **`ssh` / `ssh_git` tools** (Option 2) | **WASM `ssh` tool** (Option 3) |
|---|---|---|---|
| How the agent invokes it | `create_job(mode="pebble"/"opencode"/"opencode2")` with SSH commands (the kimi lane no longer mounts the socket — WI#206) | the `ssh` / `ssh_git` built-in tools | the `ssh` WASM tool |
| Runs where | worker **container** | **gateway process** (in-process) | gateway process (host fn) |
| Transport | worker's own `git`/`ssh` via `SSH_AUTH_SOCK` | `ssh`: in-process russh; `ssh_git`: shell-out `git` | host fn reuses the in-process russh client |
| Isolation of the SSH op | **High** (container) | Low (gateway process) | Low (russh runs host-side) |
| Latency | High (container spin-up) | Low | Low |
| Filesystem writes | worker's own FS | `ssh_git` only, confined to `<base_dir>/ssh-git/` | none (one-shot exec) |
| Host-key verification | worker's own `known_hosts` | **`HostKeyVerifier`** (live) | `HostKeyVerifier` (live, host-side) |
| Approval | per the job/tool policy | `ssh`: prompt with explicit **Always** option; `ssh_git`: every call | **Every call** |
| Key algorithms | Ed25519/ECDSA (RSA rejected when the daemon loads the key) | Ed25519/ECDSA (RSA rejected by the shared decoder) | Ed25519/ECDSA (RSA rejected host-side) |
| Enable | `mt-admin` bind-mounts the socket | on when `[[ssh.hosts]]` + secrets store exist | build the guest wasm + grant the `ssh` capability |
| Best for | heavy/long jobs, strong isolation | quick remote command / git ops, no container | capability-scoped per-tool host allowlist; WASM extensibility |

**Quick decision:**
- **A whole task on a remote host** (multi-step, long-running, wants container isolation) → **worker mode**.
- **One remote command, right now, no container** → the **`ssh`** tool.
- **A git operation** (clone/fetch/pull/push) → the **`ssh_git`** tool.
- **You want a per-tool host allowlist / are exploring sandboxed tools** → the **WASM `ssh`** tool.

---

## Mechanism 1 — Worker mode (Option 1)

**What it is.** The agent creates a background job on an external worker
(pebble/opencode/opencode2; the kimi lane no longer mounts the agent socket —
WI#206) with `create_job(mode="opencode", …)`. Since WI#454 each lane runs as a
non-root **bridge/task pair** rather than a single container: the task
container — the one that runs agent code — has the harness's ssh-agent socket
directory bind-mounted and `SSH_AUTH_SOCK` set. Each of these three runtime
images installs `openssh-client`, so ordinary `git`/`ssh` can execute and
authenticate through the daemon's agent. The Pebble image smoke requires
`command -v ssh` to succeed (WI#1089). The bridge identity holds the hub
credential and does not get the agent socket, while the task container gets
neither the bridge home nor its PID namespace; keys stay in the daemon, and only
the task identity gets signing capability via the socket.

**How it's enabled.** `ic/scripts/lunarwing-mt-admin.sh` wires this (post-split
implementation in `mt-admin-lib/04-tenant-lifecycle.sh` and
`mt-admin-lib/09-worker-config.sh`): it
pre-creates the socket directory, starts the daemon (which binds the real
socket inside it), then starts the lane's task container with `-v
<run_dir>/ssh-agent:/tmp/ssh-agent:ro,z
-e SSH_AUTH_SOCK=/tmp/ssh-agent/ssh-agent.sock` (the `TASK_MOUNTS` the
`lunarwing-<lane>-task-<tenant>` container is launched with). `<run_dir>` is
`/home/<tenant>/lunarwing/run`. The directory mount means a daemon restart's
fresh socket inode is picked up at connect time — no worker recreate needed.
Read-only prevents the task container from unlinking/replacing the host socket
while preserving connections to the socket inode.
Nothing for the operator to do beyond provisioning the host + key (see the ops
guide).

**Security.** Highest process/filesystem isolation — the SSH operation runs in a
separate container. Host-key verification is whatever the worker's own `ssh`
client does with its container-local `known_hosts` (the harness
`HostKeyVerifier` is **not** in this path). Raw keys never enter the container,
but the mounted agent socket is a broad signing capability: it is not bound to a
configured host alias or remote destination. Container network policy and the
worker's own command/host-key policy must provide the egress boundary.

**When to use.** Multi-step or long-running remote work, or anything that
benefits from container isolation and the worker's toolchain. The cost is
container spin-up latency and resource use.

**Agent usage.** `create_job(title, description, mode="opencode")` with a
description that runs the git/ssh commands. See the worker docs
(`docs/ops/WORKER-CONTAINERS.md`).

---

## Mechanism 2 — Built-in Rust tools (Option 2)

Two agent-visible built-in tools that run **in the gateway process** — no
container, low latency. Both take a configured `host` alias, both retain
`requires_approval = Always`, both mark output for sanitization, and both are
the **first live consumers of the harness `HostKeyVerifier`**. Built-in `ssh`
explicitly permits user-selected **Always**; `ssh_git` remains per-call.

Code: `ic/src/bridge/ssh_client.rs` (russh client), `ic/src/tools/builtin/ssh.rs`
and `ic/src/tools/builtin/ssh_git.rs` (the tools).

### 2a. The `ssh` tool — run a remote command

Runs a single command on a configured host using the in-process **russh 0.65**
client (the first live use of the client half — the harness otherwise only used
`russh::keys` agent server).

```jsonc
// parameters
{ "host": "prod-web", "command": "systemctl is-active nginx" }
// output
{ "host": "prod-web", "output": "<stdout>", "stderr": "…", "exit_code": 0, "success": true, "truncated": false }
```

- **Auth:** loads the key from the secrets store (`SSHBridge::load_key`) and
  decodes it (`russh::keys::decode_secret_key`) — **credential path (a)**.
- **Host-key verification:** wired into russh's `Handler::check_server_key`,
  delegating to `HostKeyVerifier::verify_from_config_with_key_type` (Strict /
  AcceptFirst, byte-exact comparison of the wire key). AcceptFirst stores the
  algorithm and wire key in the tenant's encrypted pin set before accepting the
  handshake.
- **Private-key algorithms:** **Ed25519 and ECDSA only.** The shared decoder
  rejects RSA by parsed algorithm before connecting; the vulnerable RSA
  implementation is not compiled because LunarWing disables russh's optional
  `rsa` feature.
- **Host-key algorithms:** **Ed25519 and ECDSA only.** The client does not offer
  RSA host key algorithms during negotiation. An RSA-only server therefore fails
  before host-key verification or authentication with an error that explicitly
  names the unsupported RSA host key, rather than the misleading
  `WrongServerSig`. Use an Ed25519 or ECDSA host key. Host key certificates
  are not offered, and a server that presents one is refused.
- **Limits:** connect/operation timeouts from the host config; stdout/stderr
  capped at 1 MiB each (`truncated` flag).
- **Approval:** first call prompts with **Approve**, **Always**, and **Deny**.
  **Always** is per user and applies to every future built-in `ssh` command and
  every configured host alias. It persists only after successful execution.
  Research and mission threads cannot use this grant; built-in `ssh` remains
  denied outside interactive foreground threads. Shared rooms cannot approve
  SSH calls or create grants; use a direct message.
  Host allowlisting, host-key verification, sanitization, and rate limiting stay
  active. Global auto-approve and autonomous execution cannot create this grant;
  supervised mode continues to prompt every time. Revoke by returning `ssh` to
  `ask_each_time` through tool permissions.

**When to use.** A quick one-off remote command where a full worker/container is
overkill.

### 2b. The `ssh_git` tool — git over SSH

Runs `git clone/fetch/pull/push` over SSH by shelling out to the system `git`
binary, authenticating via the harness ssh-agent socket (not by re-decoding the
key). Keys never leave the agent.

```jsonc
// parameters
{ "operation": "clone", "host": "git-host", "repo": "org/project.git", "path": "project", "ref": "main", "depth": 1 }
```

- **Auth:** sets `SSH_AUTH_SOCK` to `SSHBridge::get_agent_socket_path()` — the
  in-process agent signs; git/ssh only ever see the socket.
- **Host-key verification:** an explicit configured `known_host_key` is
  authoritative. Otherwise it materializes an ephemeral `known_hosts` from the
  verifier's encrypted persistent pin. For an unpinned AcceptFirst host it first
  completes a russh key-exchange-only preflight, persists the presented key,
  then launches Git with `StrictHostKeyChecking=yes` against that exact key. A
  Strict host with no known key is refused. This extra connection occurs only
  while learning the first pin. That russh preflight offers only Ed25519 and
  ECDSA host key algorithms: RSA host keys are not supported there, and an
  RSA-only server receives the explicit unsupported-host-key error. Once a pin
  has been materialized, the subsequent Git connection uses OpenSSH's own
  algorithm policy to enforce it.
- **Hermetic SSH config:** invokes `ssh -F /dev/null`, so it ignores the host's
  `/etc/ssh/ssh_config` (and its `ssh_config.d/*` includes) and the user's
  `~/.ssh/config` — everything it needs comes from `[[ssh.hosts]]` + the agent
  socket. This makes `ssh_git` immune to host-side ssh_config breakage (e.g. a
  drop-in with bad owner/permissions, which OpenSSH treats as fatal). The `ssh`
  and WASM tools don't read `/etc/ssh` at all (russh), so this class of failure
  only ever reached `ssh_git`.
- **Filesystem sandbox:** the local `path` is confined under
  `<base_dir>/ssh-git/` via the `validate_path` helper (absolute paths, `..`
  traversal, and symlink escape are rejected).
- **Safety extras:** env-scrubbed subprocess (no gateway secrets leak to git),
  `GIT_TERMINAL_PROMPT=0`, `pull --ff-only`, **force-push (`+ref`) blocked**,
  option-injection guards, a 64 KiB capture cap per stream, and child kill
  on timeout. Push also refuses refspecs with an empty source, including the
  bare matching-branches `:`.
- **Private-key algorithms:** **Ed25519 and ECDSA only**, as in the russh command
  path. `ssh_git` does not inspect `SSHHostConfig.key_type`, but the shared agent
  decoder rejects RSA by parsed algorithm before any identity can be loaded.
  OpenSSH therefore never receives an RSA identity from this harness.
- **Approval:** every invocation requires approval; no **Always** option.

**When to use.** Any git operation over SSH from a chat turn, without a worker.

> **RSA policy (WI#368, WI#616):** the built-in and WASM command tools retain
> their declared-key-type fail-fast guard, while the shared parsed-algorithm
> check is authoritative for every mechanism, including worker mode and
> `ssh_git`. Mislabeled RSA key material is rejected, and russh's RSA
> implementation is compiled out. The russh client shared by built-in `ssh`,
> WASM `ssh`, and `ssh_git`'s pin-learning preflight offers only Ed25519 and
> ECDSA host key algorithms; RSA host keys are not supported on those paths.
> Existing encrypted `ssh-rsa` pins are retained rather than silently deleted,
> but loading them logs a warning because they cannot authenticate a russh
> connection; replace them with Ed25519 or ECDSA pins. Worker-mode OpenSSH and
> `ssh_git`'s post-pin OpenSSH transport retain their own algorithm policies.

---

## Mechanism 3 — WASM `ssh` tool (Option 3)

**What it is.** A sandboxed WASM tool that runs a remote command. Because raw
SSH can't run in the wasm32 sandbox (no sockets; russh doesn't compile to
wasm32), the design is a **thin guest that calls a host function**: the guest
(`ic/tools-src/ssh/`) parses `{host, command}` and calls `ssh-exec`; the host
implementation (`ic/src/tools/wasm/wrapper.rs`) runs it by **reusing the same
`ssh_client::connect_and_exec` as the `ssh` tool**. Keys, the agent, and
host-key verification stay host-side — the guest never sees key material.

```jsonc
{ "host": "prod-web", "command": "uptime" }
```

- **Capability model:** a WASM tool must be granted the `ssh` capability with a
  per-tool **host allowlist** (`SshCapability.allowed_hosts`) — a second,
  tool-scoped narrowing on top of `[[ssh.hosts]]`.
- **Approval:** any WASM tool granted the `ssh` capability is forced to
  `requires_approval = Always` (WASM tools otherwise default to no approval).
- **Output:** stdout/stderr are leak-scanned host-side before crossing back into
  WASM.
- **WIT:** adds an `ssh-exec` import to `wit/tool.wit` at package `@0.3.0` — a
  pure import addition, so **existing WASM guests do not need rebuilding**.

**How to enable / build.** Build the guest with Cargo and the
`wasm32-wasip2` Rust target. `cargo-component` is not required:

```bash
cd ic
rustup target add wasm32-wasip2
taskset -c 0-11 cargo build --locked --release -j12 \
  --target wasm32-wasip2 --manifest-path tools-src/ssh/Cargo.toml
# -> tools-src/ssh/target/wasm32-wasip2/release/ssh_tool.wasm
# or, registry-driven for all tools: scripts/build-wasm-extensions.sh --tools
```

The registry entry is `ic/registry/tools/ssh.json`; the capability sidecar
(`tools-src/ssh/ssh-tool.capabilities.json`) declares the `ssh.allowed_hosts`
list. On mt-admin tenants the installed copy's allowlist is auto-patched to the
tenant's `[[ssh.hosts]]` hosts; the shipped `"myhost"` placeholder only needs
hand-editing for non-mt-admin installs. In dev mode the tool is auto-discovered from `tools-src/ssh/`.

**Honest caveat.** The WASM sandbox adds **near-zero isolation for the SSH
operation itself** — russh runs host-side with full privilege inside the host
function. The boundary only bounds the *guest* (CPU/memory) and narrows access
to the single `ssh-exec` waist. Also: one-shot exec only (no PTY/interactive/
streaming). This mechanism is best seen as **exploratory / capability-scoped**;
for most cases the `ssh` built-in tool (Mechanism 2a) does the same job with less
plumbing.

---

## Shared foundation & security summary

All three mechanisms sit on the same harness (see
[`SSH_AGENT_HARNESS.md`](SSH_AGENT_HARNESS.md)):

- **Host config** in `config.toml` `[[ssh.hosts]]` — the hard target allowlist
  for built-in `ssh`, `ssh_git`, and WASM `ssh`; worker-mode OpenSSH does not
  consult this map.
- **Private keys** in the AES-256-GCM secrets store; decrypted only inside the
  daemon; workers/guests never receive raw key bytes.
- **In-process ssh-agent** at `/home/<tenant>/lunarwing/run/ssh-agent/ssh-agent.sock`.
- **`HostKeyVerifier`** — consulted directly by the built-in/WASM russh paths;
  AcceptFirst pins are tenant-scoped in the encrypted secrets store and loaded
  when `SSHBridge` starts. `ssh_git` preflights through the same verifier when it
  must learn a pin, then uses the stored pin (or authoritative configured
  `known_host_key`) to materialize an ephemeral OpenSSH `known_hosts`. The
  worker path uses the worker's own `known_hosts`.
- **Per-tenant isolation** — the bridge derives an internal
  `tenant_id = UUIDv5(NAMESPACE_DNS, owner_id)`; secret-store lookups are scoped
  by the string `owner_id`, and the socket lives in the tenant-owned run dir.

Security posture by mechanism:
- **Worker mode** — best isolation (container), but host-key checking is the
  worker's responsibility.
- **Built-in `ssh`** — runs in the gateway process, requires explicit approval,
  supports a persistent user grant only in interactive foreground use, accepts
  Ed25519/ECDSA, verifies the live host key, rate-limits, and sanitizes output.
  Its credential path briefly holds a decoded private key in process memory.
- **`ssh_git`** — also runs in the gateway process and requires approval on every
  call. It delegates authentication algorithm negotiation to agent/OpenSSH,
  learns first-use host keys through russh, enforces the persisted pin through
  an ephemeral `known_hosts`, sanitizes output, confines local paths, scrubs the
  child environment, and blocks a leading-`+` force-push refspec.
- **WASM `ssh`** — same host-side russh surface and Ed25519/ECDSA restriction as
  built-in `ssh`, plus a per-tool host allowlist; the sandbox does not contain
  the SSH operation itself.

**Recommended host-key posture for all mechanisms:** obtain the host key through
a trusted channel, pin `known_host_key`, and use `host_key_mode = "Strict"`.
AcceptFirst is durable across restarts but cannot authenticate its initial
connection.

---

## File reference

| Concern | File |
|---|---|
| Harness core (bridge/agent/secrets/host-key/API) | `ic/src/bridge/ssh*.rs` |
| In-process russh client (used by `ssh` + WASM tool) | `ic/src/bridge/ssh_client.rs` |
| `ssh` built-in tool | `ic/src/tools/builtin/ssh.rs` |
| `ssh_git` built-in tool | `ic/src/tools/builtin/ssh_git.rs` |
| WASM `ssh-exec` host function + capability | `ic/src/tools/wasm/wrapper.rs`, `capabilities.rs`, `host.rs` |
| WASM `ssh` guest | `ic/tools-src/ssh/` + `ic/registry/tools/ssh.json` |
| WIT (`ssh-exec` import) | `ic/wit/tool.wit` |
| Worker socket injection | `ic/scripts/lunarwing-mt-admin.sh` + `ic/scripts/mt-admin-lib/{04-tenant-lifecycle,07-units-systemd,08-units-openrc,09-worker-config}.sh` |
| Core design | [`SSH_AGENT_HARNESS.md`](SSH_AGENT_HARNESS.md) |
| Operator setup | [`../ops/SSH-HARNESS-SETUP.md`](../ops/SSH-HARNESS-SETUP.md) |
