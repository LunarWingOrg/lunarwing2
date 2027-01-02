# Pebble Worker — Operational Guide

The Pebble worker (`pebble4lunarwing/`) integrates the Pebble agentic coding harness as a LunarWing external worker. It speaks the `lunarwing-agent-v1` WebSocket protocol (the legacy `ironclaw-agent-v1` alias is no longer accepted) and spawns `pebble prompt --output-format ndjson` per task. Because the alias is gone, recreate/upgrade worker containers in the same maintenance window as the daemon (see the upgrade-ordering note in [`WORKER-CONTAINERS.md`](WORKER-CONTAINERS.md)).

## Workspace Confinement

The daemon-supplied `context.project_dir` is never used verbatim as the
subprocess working directory. Both the bridge and the executor resolve it
through `src/workspace_path.rs` (a port of the kimi worker's
`workspace_path.ts`):

- `~` and `~/...` map under `WORKSPACE_ROOT`; relative paths join it.
- The candidate is canonicalized through the filesystem, so `..` segments
  and symlinks are resolved before the check.
- A resolved path that escapes `WORKSPACE_ROOT` is rejected fail-closed:
  the bridge answers with a `task_result` error envelope
  (`Workspace path escapes WORKSPACE_ROOT: ...`) and `spawn_pebble`
  refuses to spawn (defense in depth).
- One task at a time owns a workspace subtree: a second task whose
  project dir overlaps (equal to, parent of, or child of) an in-flight
  task's workspace is rejected until the first finishes or is cancelled.
  This mirrors the kimi bridge's `activeWorkspaces` guard and applies
  across worker connections.

This matters most under the default `PEBBLE_PERMISSION_MODE=danger-full-access`,
where an unconfined `project_dir` would otherwise point the pebble CLI at
any host directory (the native-mode quick-start has no container boundary
at all).

## Cancellation

The bridge keeps its WebSocket read loop live for the whole lifetime of a
connection: task handling is spawned, never awaited inline, and all
outbound envelopes (progress, results, pongs) flow through an internal
channel drained by a single writer task. A mid-task `cancel` envelope from
the daemon is therefore received while the pebble subprocess is still
running, not after it finishes.

Cancels are keyed by `task_id` (a per-connection map of oneshot channels,
mirroring the kimi bridge's `activeTasks`). On cancel the executor kills
the subprocess and the task handler emits a `task_result` envelope with
status `cancelled`. A cancel for an unknown or already-finished task is
logged and ignored. Since WI#149 the daemon waits bounded (3s) for that
terminal `task_result` (or socket close) after sending the cancel envelope
on both the user-cancel and timeout paths, so the ack is normally
delivered and consumed; if the deadline expires — a worker from before
the WI#101 read-loop fix — the daemon proceeds with teardown and
`kill_on_drop` remains the backstop.

Before v2.1.2.0 the read loop was parked inside the running task, so
mid-task cancels queued unread and every task ran to its full timeout
(work item #101).

## Task Shell and SSH Image Smoke

The Pebble runtime installs `openssh-client` for the task container's wired
`SSH_AUTH_SOCK`. Every mt-admin build runs the SSH-only smoke below, failing
when `command -v ssh` cannot resolve (WI#1089). It is independent of the
optional fat toolchain profile:

```bash
pebble4lunarwing/scripts/smoke-task-shell-toolchain.sh ssh lunarwing-worker-pebble:latest
```

## Task-Shell Toolchain PATH (WI#334)

Upstream pebble's Bash tool spawns every task command as `/bin/sh -lc <cmd>`
with the process environment inherited — there is no env_clear
(`pebble/crates/runtime/src/bash.rs` at the pinned `PEBBLE_REF`). On the
Debian base `/bin/sh` is dash; as a login shell it reads `/etc/profile`,
which resets `PATH` to the system default — dropping the Dockerfile `ENV
PATH` entries for the toolchains (the WI#320 gauntlet F6 failure) — and
then sources `/etc/profile.d/*.sh`. The rest of the image `ENV` survives.
Exporting PATH from `entrypoint.sh` cannot help — the reset happens after
the entrypoint. The fat image (`WITH_TOOLCHAINS=true`) therefore anchors
the toolchains in three places:

- `/etc/profile.d/lunarwing-toolchain.sh`
  (`pebble4lunarwing/scripts/toolchain-profile.sh`) re-adds the toolchain
  variables and PATH entries — including `$GOPATH/bin`, so `go install`ed
  tools survive — for login shells, sourcing after the `/etc/profile`
  reset. The snippet must stay dash-clean: dash aborts the whole task
  command on a syntax error in a sourced profile.d file. It restores the
  image `ENV PATH` order (rustup proxies first, ahead of `/usr/local/bin`
  so `rust-toolchain.toml` keeps working, then `GOROOT/bin`, then
  `GOPATH/bin`), so login shells resolve `go` through the snippet's GOROOT
  restore rather than the symlinks. It is existence-guarded, so it is inert
  in the slim image, and it skips non-absolute homes and never adds an
  empty PATH entry. The fat image pre-creates `/root/go/bin`, so
  `go install`ed tools resolve from the very first task command.
- `/usr/local/bin/{cargo,rustc,go,gofmt}` are symlinks to the real
  toolchain binaries (not the rustup shims), so they resolve without
  `RUSTUP_HOME`/`CARGO_HOME` from any shell whose fallback PATH includes
  `/usr/local/bin`; a fully sanitised non-login shell is the only mode that
  actually resolves through them.
- `/usr/local/bin/rustup`
  (`pebble4lunarwing/scripts/rustup-wrapper.sh`) is a wrapper that
  re-exports `RUSTUP_HOME`/`CARGO_HOME` before delegating to the real
  rustup, keeping it resolvable from sanitised shells.

The image build checks both `/bin/sh -lc` with the image environment and
`env -i /bin/sh -c` with only the symlinks and wrapper. Both print the
resolved paths and versions, compare `GOTOOLCHAIN=local go version` with
the pinned release and Linux architecture, and compile and run a standalone
Go program with `GOPROXY=off`. Rust checks stop at the version commands:
without an exported `PATH`, Cargo's subprocesses cannot locate `rustc`.

`mt-admin build-pebble-worker --with-toolchains` runs the operator's smoke
script on the candidate with the build's own runtime, `--pull=never` and
`--network=none`. Both shells must pass before mt-admin retags the image.
A failure leaves the previous `:latest` untouched.

Manual checks default to Go 1.27.5. For an older image, pass the version
from its release Dockerfile as the last argument. The live `container`
check is diagnostic and uses the running container's network settings.

```bash
pebble4lunarwing/scripts/smoke-task-shell-toolchain.sh image lunarwing-worker-pebble:latest
pebble4lunarwing/scripts/smoke-task-shell-toolchain.sh image <older-image-ref> 1.24.3
pebble4lunarwing/scripts/smoke-task-shell-toolchain.sh container <pebble-container>
```

## Single-Instance Setup

### Native (no Docker)

On the Linux dev VM, keep Cargo limited to six CPUs and six jobs:

```bash
cd pebble
taskset -c 0-5 cargo build --release -j6
cd ../pebble4lunarwing
taskset -c 0-5 cargo build --release -j6

PEBBLE_BIN=../pebble/target/release/pebble \
WORKSPACE_ROOT=/tmp/pebble-workspace \
./target/release/pebble4lunarwing
```

On platforms without `taskset`, omit only the `taskset -c 0-5` prefix and keep
`-j6`.

### Docker

```bash
cd pebble4lunarwing
docker compose build
docker compose up -d pebble-worker
```

### LunarWing Config

Add to `config.toml` under `LUNARWING_BASE_DIR`:

```toml
[[sandbox.external_workers]]
name = "pebble"
url = "ws://localhost:9090/ws/agent"
timeout_ms = 3600000
prompt_context = { max_messages = 12, max_chars_per_message = 2000, max_total_chars = 12000 }
```

`create_job(..., mode: "pebble", context_scope: "recent")` opts into scoped
user/assistant history. Default `none` preserves prompt-only behavior.

## Multi-Tenant Setup

### Select and Build

Worker selection is per tenant and defaults off. Select Pebble while provisioning,
or re-run the idempotent add command for an existing tenant:

```bash
sudo ic/scripts/lunarwing-mt-admin.sh add-tenant <name> --with-pebble
```

This flips `workers.pebble=true` in `/etc/lunarwing/ports.json`; building the
shared image alone does not select it. Run long worker-image builds in `tmux`:

```bash
sudo ic/scripts/lunarwing-mt-admin.sh build-pebble-worker
```

That standalone command builds from the operator checkout. Tenant builds
(`build-tenant <name> --with-pebble`, `build-all --with-pebble`, and worker
candidate builds during `upgrade-tenant`) resolve the tenant clone's clean HEAD
for the `SOURCE_REVISION` stamp, but do not build from that tenant-writable
directory. The commit must already exist in the operator checkout and be an
ancestor of the release ref being deployed. Default builds use the operator's
current local branch, or its HEAD commit as the ref when detached. They accept
ancestors behind that ref tip, including an older tenant commit with a detached
operator checkout; a 40-hex default ref does not select an exact revision.

Both upgrade paths instead resolve the explicit target in the operator checkout
before checking out the tenant. For an unqualified name,
`refs/remotes/origin/<name>` is tried before the local branch and tag, so a
stale local branch cannot silently select an older installation. They keep the
operator release ref for the ancestry check and pass its resolved full commit
separately as the exact selected revision. The tenant is checked out at and
must remain at that commit; its own target-name resolution cannot choose an
older or off-release build.
Fast-forward the operator's local branch before default builds: `--source-repo`
/ `LUNARWING_MT_SOURCE_REPO` updates the tenant clone's source, not the operator
archive's provenance anchor. The Dockerfile and build context come from a
private, root-owned `git archive` of the selected commit in the operator
checkout; links are refused and the archive is removed on exit. Thus tenant and
operator working-tree edits cannot enter the image, while the image still names
the tenant's commit. The smoke helper always executes from the operator
checkout (WI#507/WI#539). Its `ssh` mode gates every image profile (WI#1089).

For toolchain builds, including upgrades that inherit the profile from
`:latest`, mt-admin reads the Go archive pin from that private Dockerfile
before building (WI#1346). It requires exactly one reviewed pin and checks
both task shells against that version. For example, `v2.2.6.0` requires
1.24.3; the current recipe requires 1.27.5. The older compiler is out of
upstream support. Use a current release for new deployments. Slim builds
skip Go pin selection and the toolchain probe.

### Port Allocation

`lunarwing-mt-admin.sh` initializes and migrates the ports registry before its
normal tenant operations. The historical v3 → v4 migration assigns
`pebble_wss` at offset +8; operators should not run `migrate-ports-v4.sh`
directly during routine provisioning.

### Start/Stop

Pebble starts and stops with the tenant. For worker-only lifecycle operations,
use the dedicated commands:

```bash
sudo ic/scripts/lunarwing-mt-admin.sh start-worker <name> pebble
sudo ic/scripts/lunarwing-mt-admin.sh stop-worker <name> pebble
sudo ic/scripts/lunarwing-mt-admin.sh restart-worker <name> pebble
```

Since v2.1.1.0 (work item #128), a Pebble stop/restart shuts down the owning
systemd user unit first (with a container-stop fallback) and clears any
`StartLimitBurst` lockout before restarting, so a tenant bounce no longer
leaves the tenant without its Pebble worker.

### Per-Tenant Configuration

Use the supported configuration command; it writes the tenant-owned
`pebble.env` with mode `0600`:

```bash
sudo ic/scripts/lunarwing-mt-admin.sh configure-pebble <name> \
  --nanogpt-api-key '<key>' \
  --model openai/gpt-5.2
sudo ic/scripts/lunarwing-mt-admin.sh restart-worker <name> pebble
```

Pass only the raw token value, not an env-file assignment or literal quote
characters copied from one. The command rejects leading/trailing whitespace,
`NANOGPT_API_KEY=...` assignments (including `export NANOGPT_API_KEY=...`),
literal single or double quotes at either end (even one stray quote or a lone
quote), and CR/LF before writing `pebble.env`.
Normal shell quoting, as in the example above, is fine because the shell removes
it before mt-admin receives the value.

The current command accepts the NanoGPT key on argv, so run it only from a
private administrative shell and avoid recording the command in shared history
or logs.

#### Model backend and the worker egress allowlist (WI#506)

On a multi-tenant host every worker runs behind the per-tenant egress filter
(`lw-egress-<tenant>`, recursive DNS disabled), so the pebble lane can reach
only hosts that are in its allowlist. `configure-pebble` therefore pins the
model backend into `pebble.env`:

| key | role |
| --- | --- |
| `PEBBLE_BASE_URL` | LunarWing-side declaration; `worker-egress <name>` derives it into the allowlist |
| `NANOGPT_BASE_URL` | the same value in the key the pebble binary honours, so the declared backend is the one that is dialled |

The default is the binary's own NanoGPT endpoint (`https://nano-gpt.com/api`).
Point the lane elsewhere with `--base-url`; an omitted `--base-url` preserves
the current backend, so rotating a key never silently re-points the worker.

```bash
sudo ic/scripts/lunarwing-mt-admin.sh configure-pebble <name> \
  --nanogpt-api-key '<key>' --base-url https://nano-gpt.com/api
sudo ic/scripts/lunarwing-mt-admin.sh restart-tenant <name>   # re-renders the static host mapping
sudo ic/scripts/lunarwing-mt-admin.sh worker-egress <name>    # shows the derived allowlist targets
```

The allowlist is never widened automatically: the backend is derived only from
what `configure-pebble` (or an operator) declared. If a tenant has no declared
backend, the backend is malformed, or the host does not resolve to IPv4 on the
tenant host, the pebble lane refuses to start and names the exact remediation —
it does not start and then fail every dispatched job with an opaque connect
error. This status-4 refusal is lane-local (WI#552): `start-tenant` and
`restart-tenant` still attempt the other selected workers, then report pebble
as failed. A worker that was provisioned before this change carries no backend
key; re-run `configure-pebble` (or allow the host yourself with
`configure-worker-egress <name> --allow nano-gpt.com:443`) before the next
pebble start.

#### Parallel tool calls and the nano-gpt validator (WI#1327)

The nano-gpt `/v1/messages` endpoint validates tool-use pairing strictly. An
assistant reply that makes **parallel** tool calls (for example the `bash` tool
twice in one turn) produces one `tool_result` block per call; the provider
requires all of them in the single user message that follows the assistant
turn. Upstream Pebble stores every tool result as its own message, so before
WI#1327 the conversion emitted several consecutive user messages and the
provider answered `400 Bad Request (invalid_request_error): missing
tool_result blocks for tool_use ids`, which the worker surfaced as
`pebble exited with code 1` within seconds. Single-tool turns were unaffected,
so the lane could look healthy on trivial one-command probes while failing on
any turn that issued two tools at once.

The worker image applies `pebble4lunarwing/patches/wi1327-merge-tool-results.patch`
(after the WI#477 patch) to merge adjacent tool-result-only user messages in
`convert_messages`, and carries a unit test for the parallel case. The image
build runs those `convert_messages_` tests after the release build and fails if
the filter matches nothing, so a build cannot ship without the regression test.
A tenant running an image built before the patch keeps hitting the 400 until
the image is rebuilt and the worker recreated.

The first verified protected Pebble candidate carrying the patch is pipeline
10908 at `509b70d5d` (tree equal to release `6004737d2`, job 294574): its
uncached rebuild matches digest
`sha256:de129800545cd6a446d0619e0510d07de21025c7dbcdb182498aea97c6387ebb`,
the patch hash is one of the 23 `worker-inputs.sha256` entries, and the SSH
probe, negative control and scan jobs passed. `PEBBLE_IMAGE_REF` and the
`org.lunarwing.pebble.revision` label stay at the upstream pin `2d0f3786…`
across this change, so identify a deployed image by its digest together with
`org.opencontainers.image.revision` (the LunarWing revision; `509b70d5d` for
that candidate). Image selection, tenant worker recreation and recording three
consecutive successful daemon dispatches (including a confirmed parallel tool
call) remain operator steps.

This is separate from the worker egress allowlist: for the tested `antelope`
tenant (2026-12-31) the kernel layer admits `nano-gpt.com:443` (WI#506) and the
provider was reachable from the task container, as `worker-egress antelope` and
a direct in-container request showed.

### Split bridge/task containers (WI#454)

On a systemd user manager with rootless podman, mt-admin renders **two**
Quadlet containers per lane instead of one:

| unit | image user | role |
| --- | --- | --- |
| `lunarwing-pebble-<t>.service` | `10104:10004` (`PEBBLE_BRIDGE_UID`) | bridge: binds the tenant's `pebble_wss` port, owns the hub credential |
| `lunarwing-pebble-task-<t>.service` | `10004:10004` (`PEBBLE_CONTAINER_UID`) | task runner: executes tasks as the unprivileged task uid |

The two halves share the named volume
`lunarwing-pebble-<tenant>-ipc-v2` at `/run/lunarwing-shared`. Inside it:

- `runner/task-runner.sock` — the task runner's Unix socket. The bridge
  (`entrypoint-split.sh`) waits up to 120s for it and *then* execs the bridge
  binary; nothing listens on `pebble_wss` until that socket exists.
- `runner/task-runner-state.json` — the runner heartbeat.
- `tool-proxy/` — the per-task tool-proxy sockets (WI#324).

The bridge unit is `Requires=` the task unit and restarts on failure
(`RestartSec=5`, `StartLimitBurst=5` / `StartLimitIntervalSec=300`), so a task
runner that cannot bind its socket burns the burst in about ten minutes and
leaves the lane failed.

The daemon's boot liveness window covers that same budget (WI#994): it logs
`WARN ... (still starting?)` 30s after boot and only promotes the lane to
`ERROR` once the 120s startup budget has elapsed, so a lane that binds late
is not reported as dead while its units are still starting. A lane that is
still unreachable after that is a startup defect; read the task container's
log before the bridge's (the bridge log only shows its wait).

**The volume survives `podman rm`/recreate**, so anything wrong at that path
outlives the container. Both halves therefore clear a stale runner socket
before they start (WI#994): the `split-task` entrypoint removes it, and the
runner itself unlinks the path before `bind()` — a dead socket it owns, a
partial file, a FIFO or a symlink. Only a socket owned by a *different* uid
and a directory at that path are still refused, and the refusal now names the
path and the uid.

If a lane refuses to start, `worker_quadlet_start_failed` names both
containers, and one command shows the first-failure evidence for both halves:

```bash
sudo ic/scripts/lunarwing-mt-admin.sh worker-failure-log <tenant> pebble 80
```

The **task** container's log is the one that carries the runner's own error
(the bridge log only shows its wait). A `stale runner socket` line there means
the path could not be cleared — remove it from the volume:

```bash
sudo -u <tenant> podman volume inspect lunarwing-pebble-<tenant>-ipc-v2 \
  --format '{{.Mountpoint}}'
sudo -u <tenant> rm -f '<mountpoint>/runner/task-runner.sock'
sudo ic/scripts/lunarwing-mt-admin.sh restart-worker <tenant> pebble
```

### Status

```bash
sudo ic/scripts/lunarwing-mt-admin.sh status <name>
sudo ic/scripts/lunarwing-mt-admin.sh list-tenants
```

## Health Endpoints

- `GET /health` — `{"status":"ok","uptime_seconds":...,"worker_id":"...","version":"...","mode":"websocket"}`
- `GET /ready` — `{"ready":true,"connections":1}` (200) or `{"ready":false,"connections":0}` (503)

## Troubleshooting

### Worker not starting

Check the image exists:
```bash
docker image inspect lunarwing-worker-pebble:latest
```

If missing, build it:
```bash
sudo ic/scripts/lunarwing-mt-admin.sh build-pebble-worker
```

### Task failures

Start with the init-agnostic tenant status rather than calling Docker or Podman
directly:

```bash
sudo ic/scripts/lunarwing-mt-admin.sh status <tenant>
```

Then inspect the service/container logs through the host's configured init and
container runtime. The bridge logs task start/completion and subprocess stderr.

### Agent can't connect

The same status command reports the allocated `pebble_wss` port and worker
state. Check that `config.toml` points at that port.

On a multi-tenant host, mt-admin writes the block itself with the tenant's
published port — the single-instance `ws://localhost:9090/ws/agent` default
above is the *in-image* port and is never what the daemon dials:

```toml
[[sandbox.external_workers]]
name = "pebble"
url = "ws://127.0.0.1:<pebble_wss>/ws/agent"
```

`Connection refused (os error 111)` from the daemon means nothing is listening
behind that port. Do not chase the bridge first: on the split lane the bridge
waits for the task runner's socket and binds only after it appears, so the
error is normally in the task container. Start with:

```bash
sudo ic/scripts/lunarwing-mt-admin.sh worker-failure-log <tenant> pebble 80
```

then follow "Split bridge/task containers" above.

To answer the two questions the error leaves open — *is this the right port*,
and *does anything inside the container bind it* — run, in this order, after
the lane's 120s start window has elapsed:

```bash
sudo ic/scripts/lunarwing-mt-admin.sh status <tenant>          # port + "listening"/"dead (...)"
sudo ic/scripts/lunarwing-mt-admin.sh worker-listeners <tenant> # published mapping + in-netns binds
```

`status` reports the lane's allocated `pebble_wss` port and whether that
published loopback port answers. `worker-listeners` prints the published host
mapping and the container's own listening sockets, and now fails with
`MISSING: registry port <n> (published on host loopback) has no TCP listener
in the container` when the bridge is running but never bound it,
`UNREACHABLE: published port <n> is bound to container loopback only` when it
bound the wrong address, `MISMATCH` when the registry port is not in the
container's published mappings, and `UNCONFIRMED` when a selected lane has no
running bridge to inspect at all (an OpenRC lane deliberately stopped with
`stop-worker` is skipped, and a running bridge whose container publishes no
ports at all reports `MISMATCH` for its registry WSS port). All are read-only;
none starts or restarts anything.

The start-time readiness pass polls the remaining part of each lane's 120s
start budget (WI#994): a split lane that is still waiting for its
task-runner socket is not reported as `not listening`, while a bridge that has
already been up longer than the budget is probed once. Set
`LUNARWING_MT_WORKER_READY_WAIT_SECS=0` to force the old single immediate probe.

