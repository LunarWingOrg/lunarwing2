# Worker Container Images

Several container images provide sandboxed and persistent job execution for LunarWing.

Nanocode is retired and has no active source, build, or runtime image definition.
See [`NANOCODE-REMOVAL.md`](NANOCODE-REMOVAL.md) for upgrade behavior.

## Brotli security refresh (WI#514, 2026-10-29)

Master pipeline 6719's four worker scans each found CVE-2026-111497 in
`libbrotli1`. The four original Dockerfiles and `CI_DEBIAN_SNAPSHOT` moved to
`20261105T082236Z` for that fix: Bookworm selected `1.0.9-2+deb12u1` and
Trixie `1.1.0-2+deb13u1`. The three existing scan suppressions were re-checked
against those indexes and Debian's tracker; Brotli is not suppressed.

On 2026-12-19, WI#1234 moved the shared pin to `20261219T084158Z` without
changing either `libbrotli1` version. See
[APT transport, retry, and client hardening](#apt-transport-retry-and-client-hardening-wi561-2026-11-05)
for the current pin. The validator requires every worker's snapshot to match CI
and rejects older snapshots.

The bundled decoders need separate pins because an OS-package scan does not
cover them. Kimi's builder/runtime, LunarDepth's builder/runtime and
`CI_NODE_IMAGE` use Node `24.24.0` (index
`sha256:57701ab7c5e907b8a28c043c4ae5dad66156fc2016bc05602f07d688cf2c0202`,
resolved from `registry-1.docker.io` on 2026-12-30 and checked then), moved from
Node `22.23.4` by WI#1312 for Kimi Code 2.11.1's `>=24.15.0` floor. Node
`24.24.0` is LTS Krypton, released 2026-12-07, and satisfies LunarDepth's
`^22.19 || >=24` toolchain range unchanged; the previous `22.23.4` pin's
[security release](https://nodejs.org/en/blog/release/v22.23.4) backported the
Brotli fix while its `process.versions.brotli` still reported `1.1.0`, so the
new base must be re-scanned rather than assumed equivalent. Both
OpenCode builders/runtimes and `CI_BUN_IMAGE` use Bun `1.4.4`
(index `sha256:93d5032fe06d163427822dc1598f420363759bb18155c9cc90eb1be05a64a19e`).
The image's source revision `38afee6c` pins
[Brotli v1.2.1](https://github.com/oven-sh/bun/blob/38afee6c84fcf48c0edb2466aa4b27d287a59c30/scripts/build/deps/brotli.ts),
replacing Bun 1.4.2's vulnerable v1.1.0. Both OCI indexes include amd64 and arm64.

At the OpenCode v1.18.25 / v2.1.2 pins, Bun 1.4.4 rejected the upstream
photon-node patch's hunk-10 context whitespace, and each builder ran
`python3 /build/fix_photon_patch_context.py /build/opencode` immediately after
checkout and before `bun install --frozen-lockfile`, backporting upstream
`61845b0`'s three-space repair. **The builders retired that workaround at
v1.19.5 / v2.2.5 (WI#531). It remains retired at v1.19.6 / v2.7.0
(WI#775; WI#947; WI#984; WI#1031; WI#1159; WI#1231; WI#1312):**
both trees carry the repair in content (a
content-equivalent backport — neither tag contains the commit itself, so do
not test it with `merge-base --is-ancestor`), so the fixer's exact-match
guard reports the repair as redundant. The fixer files, their
Dockerfile `COPY`/`RUN` and self-test invocations, and the two `input_files`
entries per lane are gone together; Bun was not downgraded and the drift
guard was not weakened. See bump checklist item 7 below before moving either
pin.

Rebuild worker images and recreate tenant containers to deploy these fixes.
Each worker must pass its protected reproducibility and scan checks before
promotion; local runtime/package checks do not replace those gates.

## Snapshot apt time bounds (WI#559, 2026-11-05; install bound raised WI#1176, 2026-12-14)

All five worker Dockerfiles time each command separately. In both builder
and runtime stages, `apt-get update` gets 240 s, the `apt` bootstrap install
gets 1200 s and the remaining package install gets another 1200 s. The larger
`WITH_TOOLCHAINS` install gets 1800 s. By contrast, `worker-kimi-ts` uses
`ci-apt-with-retry.sh`, which defaults to 240 s for the update and **600 s
shared by both installs**. Both paths allow 30 s between TERM and KILL.

The image-build wrapper allows up to three snapshot attempts. It retries a
timeout (exit 124 or 137) only when the failed command itself names
`snapshot.debian.org`. An earlier snapshot step cannot make an unrelated
compile failure retryable. This classification does not establish an outage.

**Why 1200 s is provisional.** In [master pipeline 9907](https://git.lunarwing.org/lunarwing/lunarwing2/-/pipelines/9907),
OpenCode, OpenCode 2 and LunarDepth hit the old 600 s install limit on
runner 13 while `dpkg` was unpacking. Between `Fetched` and the last install
message, 563–598 s elapsed. All three stopped with exit 124, so their
completion times are unknown. Reruns succeeded on runners 15 and 16 with
the old limit.

In [Pebble job 257486](https://git.lunarwing.org/lunarwing/lunarwing2/-/jobs/257486),
741.5 s was the **whole runtime step** (`#11`): one update and two separately
timed installs. The last download finished at 197.2 s, leaving 544.3 s
until `DONE`. The new limit gives slow installs more time, but
does not address the [delay before the build script started on runner 13](https://git.lunarwing.org/lunarwing/lunarwing2/-/work_items/1176#note_31673).

**Verification for WI#1176.** The timeout edits change the Dockerfile inputs
without changing the package pins or snapshot. On protected `master`, check
the updated inputs, matching candidate and clean-rebuild digests, all five
scans, the SSH probes and applicable negative controls, and the OpenCode 2
and LunarDepth exposure checks. On runner 13, record the time before the
script starts separately from each install's duration.

## Pinned-input download retry (WI#862, 2026-11-23)

A worker image build failed on the first dropped connection to
`git.lunarwing.org` while a Dockerfile step downloaded a pinned input
(job 204104, pipeline 8578: `error: RPC failed; curl 55 Failed sending data
to the peer` in `[builder 4/21]`), and 23 jobs in 16 pipelines died fetching
this repository before their script ran. Three paths now retry a dropped or
refused connection, and nothing else.

**CI image builds.** Candidates and clean rebuilds each have a three-attempt
download ladder in `.gitlab/scripts/build-worker-image.sh`. It uses only the
failing BuildKit step's output. For wrapped commands, it requires the helper's
terminal signal that the last attempt failed on a transient connection error.
A recovered download cannot trigger a rebuild when a subsequent test fails,
even within the same `RUN`. The historical checkout trace from job 204104 is
recognized only with both the RPC drop and the terminal promisor failure.

**mt-admin worker builds.** mt-admin runs the same lane Dockerfiles with
`podman build`, whose trace has a different shape, so the retry lives
*inside* the Dockerfile instead: `scripts/worker-download-retry.sh` (one
byte-identical copy per lane) is sourced in a RUN and wraps each download
with `wdr_retry`, including LunarDepth's `bash -o pipefail` with `set -eu`.
It covers the LunarDepth clone and the partial clone's
on-demand checkout, corepack, every `npm ci`, `pnpm install
--frozen-lockfile` and `bun install --frozen-lockfile`. The rustup and Go
toolchain curls (only with `WITH_TOOLCHAINS=true`) use `curl --retry`, so
no toolchain retry helper is needed. Kimi's runtime-stage install bind-mounts
the helper for that step only. A retry starts from a cleaned tree. A checksum
or integrity failure, frozen-lockfile refusal, HTTP 401/403/404 or full disk
is not a transient download error. Pin checks, other verification and tests
remain outside the download retry.

**The runner's own fetch.** `GET_SOURCES_ATTEMPTS: "3"` in
`.gitlab/ci/defaults.yml` configures up to three `get_sources` attempts.
CI config validation is not runtime evidence: runner acceptance requires
a job trace showing a second fetch attempt after a failed first attempt.

Apt is out of scope: `Acquire::Retries` and the snapshot ladder are
unchanged. The build-wrapper tests replay the failing vertex from job 204104
and check that recovered downloads do not mask genuine failures. The helper
tests exercise `/bin/sh` and LunarDepth's Bash `pipefail` mode.

## APT transport, retry, and client hardening (WI#561, 2026-11-05)

[CVE-2026-109518](https://ubuntu.com/security/CVE-2026-109518) requires an
on-path attacker, redirect handling, and non-zero `Acquire::Retries`; APT's
retry hard-link reuse can otherwise replace an already verified package. The
original 24 worker `deb` source lines, LunarDepth's additional six, and the
three `worker-kimi-ts` lines now use
`https://snapshot.debian.org` with normal certificate verification. There is
no `Verify-Peer=false` or plain-HTTP fallback. Both snapshot hosts were
checked over HTTPS on 2026-11-05: each returned its pinned content after an
HTTPS 302 redirect, with HSTS present.

Every worker APT call sets `Acquire::https::Timeout=60`. In each builder and
runtime, the old base client's update and apt-only bootstrap install use
`Acquire::Retries=0`. A `dpkg --compare-versions` floor (`2.6.2` on Bookworm,
`3.0.4` on Trixie) must pass before the fixed client installs every remaining
package with `Acquire::Retries=3`; toolchain updates and installs likewise use
the fixed client with three retries. Every update uses `--error-on=any`, so a
failed security index cannot pass silently. WI#561 retained the WI#559
timeouts; WI#1176 later raised the Dockerfile install limit as described
above. Protected candidate builds and the CI helper retain their
three-attempt outer ladders and recognize HTTP and HTTPS traces. Direct
mt-admin builds have no outer ladder: the small bootstrap still fails fast,
but transient fetches for all remaining packages get the fixed client's three
bounded attempts instead of making the whole build fragile to one response.

All five worker Dockerfiles, the generic sandbox Dockerfile
(`ic/docker/sandbox.Dockerfile`) and `CI_DEBIAN_SNAPSHOT` use `20261230T083227Z`
(WI#1311); `validate_config.validate_worker_snapshots()` gates all six and the
CVE floor now tracks the newest released value, so a mixed or reverted set is an
error. Its Bookworm security archive serves `apt_2.6.2_amd64.deb` and its Trixie
security archive serves `apt_3.0.4_amd64.deb`, the versions the floors were
checked against; the `debian-security` indexes moved forward again to
2026-12-29, so the `InRelease` files are not byte-identical to the ones the
`20261219T084158Z` pin carried, while both APT package versions are unchanged.
Every builder/runtime installs `apt` alone before its other
packages, as does the CI provisioning helper, replacing the vulnerable client
inherited from the base images instead of merely making a fixed version
available. The snapshot floor and package-install shape have regression
coverage; later fixed point releases satisfy the floor without another
Dockerfile edit.

The slim Node and Debian bases can have no system CA bundle at all. Each
builder and runtime therefore copies `/etc/ssl/certs/ca-certificates.crt`
directly from the already-reviewed, digest-pinned Python `3.12-slim-bookworm`
image before its first APT call; no extra Dockerfile stage changes the builder
manifest layout. `worker-kimi-ts` creates `/etc/ssl/certs` and then writes the
bundle from the pinned Node runtime's built-in `tls.rootCertificates`. Both
sources are local trusted inputs, not insecure network fallbacks. After CA
package installation, `update-ca-certificates` regenerates the bundle and
hashed links as one consistent store. The version floors and strict update
errors close the APT behavior where failed index downloads can otherwise
return success. The validator ties every worker snapshot ARG to CI and applies
its robust HTTPS source parser to Kimi; `test_worker_reproducibility` enforces
HTTPS, bootstrap-only retry suppression, version floors, and strict updates on
all five lanes.

The current inventory covers five worker Dockerfiles plus
`.gitlab/ci/validate.yml`; mt-admin renders those same lane Dockerfiles and
has no independent mirror recipe. Independent second-host SHA-256 verification
(WI#561 lane C) is not implemented. Rebuild every worker image and recreate
its containers to deploy this fix. Local package-index probes and hermetic
tests do not replace the protected image checks described above.

## Hub-handshake credential boundary (WI#373)

Only the bridge container receives `AGENT_AUTH_TOKEN`, the tenant-scoped
`WORKER_AUTH_TOKEN` used for the daemon→worker WebSocket handshake. mt-admin
mints and persists that scoped token on the first lifecycle pass (WI#210);
the gateway bearer remains a loudly warned last resort when the worker env
file is unwritable. A leaked token would let a job impersonate the daemon
toward every worker WebSocket port of that tenant.

All five lanes use two non-root containers under different identities
(WI#454). The bridge writes its token to a private `0400` file under its own
home, removes the environment variable, and exports only the file pointer to
the bridge process. The task container has neither that home nor the bridge
PID namespace mounted. mt-admin filters both `AGENT_AUTH_TOKEN` and
`AGENT_AUTH_TOKEN_FILE` from task environment files; the task launcher and
runner refuse a non-empty copy of either before accepting work. Executor
scrubbing remains defence in depth. The bridge's initial PID 1 environment
can still carry its input token, but it belongs to the separate bridge
container and is inaccessible from the task container. See the split
contract below for IPC and shared-workspace limits.

The separate generic shell's optional version-1 JSON capability manifest does
not grant any of these worker tokens, worker credentials, container filesystem
access, or public listener access. Host policy remains authoritative; its
unsupported secret references, paths, providers, and extensions fail closed.
See `docs/guides/SANDBOX_CAPABILITY_MANIFEST.md` and the scope boundary in
`ic/src/NETWORK_SECURITY.md` before granting new capabilities.

Each lane enforces the strip at its task-process boundary:

- **Kimi** — the executor deletes `AGENT_AUTH_TOKEN` from the assembled
  per-task env after all merges (bridge env spread, task-supplied
  `context.environment`, proxy `extraEnv`), so neither inheritance nor
  task-supplied env can deliver it. Pinned by the executor self-test. The
  one-shot `cli` mode execs under `env -u AGENT_AUTH_TOKEN` (shape pinned by
  the entrypoint config self-test).
- **OpenCode / OpenCode 2** — the entrypoint launches `opencode serve` via
  `env -u AGENT_AUTH_TOKEN`: the server process runs all task code (every
  bash tool child inherits its env), while the separately exec'd bridge keeps
  its own copy. The one-shot `cli` and `acp` modes exec the task process the
  same way. Pinned by the worker entrypoint harness, which asserts both
  directions (serve sees it absent, bridge sees it present) plus every
  one-shot mode. The serve process cannot receive per-task environment updates
  from the bridge, so both executors reject any non-empty `context.environment`
  before creating an SDK client or session (**WI#474**). The task returns an
  explicit error telling the caller to resubmit without credentials or use
  kimi/pebble; grants are never silently accepted as a no-op. The hub additionally
  refuses non-empty `create_job.credentials` for workers configured with
  `supports_credentials = false`, before secret lookup/decryption, job
  registration or dispatch (**!1943 ON-1**). mt-admin writes this flag for both
  OpenCode lanes and converges existing managed entries on its next config
  reconciliation (for example `patch-env <tenant>` / `upgrade-tenant <tenant>`).
  Restart the tenant daemon through mt-admin after changing config to load the
  flag. **Unmanaged/renamed OpenCode entries must set it explicitly** in their
  `[[sandbox.external_workers]]` table; omission defaults to `true` for backwards
  compatibility with credential-capable workers such as kimi/pebble. All
  load-balanced endpoints of an entry must support the configured capability.
  Until the flag is loaded, worker-side rejection still receives the plaintext
  grant and is only defence in depth, not a hub-side secrecy boundary. Downgrading
  to a daemon without this capability check likewise loses the hub-side guard.
  Grants are also **never** merged into the bridge's `process.env` (run-209 NU-1), so no
  agent-chosen grant name (`options.credential_grants[].env_var` at
  `create_job`) can alter shared bridge lazy reads (task identity, serve auth,
  retry/heartbeat/abort knobs, tool-proxy timeout) or inject the hub credential.
  The v1 serve-log scrub covers boot-environment values; rejected task maps
  cannot reach that enrichment path. Executor pins assert zero SDK calls,
  unchanged bridge credentials, no grant values in diagnostics, and closure of
  the v1 follow-up queue on the early return.
- **Pebble** — `spawn_pebble` rebuilds the child env via `env_clear()` +
  `strip_bridge_reserved_env` (everything else preserved: PATH, locale,
  `PEBBLE_*` provider variables) and drops task-supplied re-injections of the
  same four reserved keys (`AGENT_AUTH_TOKEN`, `AGENT_AUTH_TOKEN_FILE` and the
  two tool-proxy keys) before the child env is assembled.
  Pinned by a self-exec regression test that carries the token in the parent
  env and probes the real spawned environment through a stub. The one-shot
  `cli` mode also removes both hub credential names (harness-pinned).

The OpenCode serve password (`OPENCODE_SERVER_PASSWORD`) is present in the
serve process env because the server enforces it itself. Task code already
runs inside that task-container authority domain. LLM provider keys
(`KIMI_API_KEY`, `TENSORZERO_API_KEY`, …) are deliberately task-visible.
Older images without the split exposed their bridge credentials through
same-uid `/proc` reads; deploying a source update without rebuilding and
recreating the worker pair does not repair that old image.

**Grant values in external-lane events (WI#702, WI#711).** kimi and pebble
receive `create_job` grants inline as `TaskContext.environment` (they
spread/merge it into the child env) rather than through the harness credential
endpoints, so the WI#666 token-store redactor never sees them. The daemon
therefore arms one `SecretValueRedactor` per external task from that
environment map at dispatch and value-redacts the worker's `task_progress`
deltas before they reach `accumulated_output`, the SSE `job_message` frame, or
a `message` job event, and its `task_result` output/error before the result
message, the `result` event, the job-context metadata, the timeout-evidence
snapshot, or the DB row is written. Proxied tool-call input previews and
recorded tool output, denial, and failure reasons are scrubbed before the
canonical `tool_use` and `tool_result` job events are persisted. Result and
protocol-error text on the terminal bookkeeping paths is scrubbed the same
way; protocol errors are also scrubbed at the blocking `execute_task` return,
so the job status, job context, and parent's `create_job` tool error receive
the cleaned reason. A task dispatched with no grants arms nothing and pays no
per-frame cost. The limits are the same as for mounted and granted values in
`docs/architecture/HARNESS_WORKER_CAPABILITIES.md`: redaction is **best-effort,
not a boundary**, values shorter than 8 bytes are not value-redacted, and the
redactor only knows the granted values — other task-visible secrets such as
the lane's LLM provider key (which is present in the same child env by design)
are not covered by this pass.

### Non-root bridge and task pairs (WI#454, supersedes WI#400)

Each lane uses the same image for two containers. The image defaults to the
task identity; mt-admin selects the bridge identity explicitly. Both roles
run with `--cap-drop ALL` and `--security-opt no-new-privileges`, without
capability additions or runtime uid switching.

| Lane | Image task uid:gid | Bridge uid:gid | Task home |
| --- | --- | --- | --- |
| opencode | 10001:10001 | 10101:10001 | `/home/opencode` |
| kimi | 10002:10002 | 10102:10002 | `/home/kimi` |
| opencode2 | 10003:10003 | 10103:10003 | `/home/opencode2` |
| pebble | 10004:10004 | 10104:10004 | `/home/pebbletask` |

Container names are `lunarwing-<lane>-<tenant>` for the bridge and
`lunarwing-<lane>-task-<tenant>` for the runner. The explicit
`LUNARWING_CONTAINER_ROLE=split-bridge|split-task` selects the launcher;
wrong, equal or root identities fail closed. Split images refuse an
unassigned websocket role rather than silently starting both halves under
the image's task uid. Host development and one-shot CLI/ACP paths retain
legacy support where no image bridge-identity pin is present.

**Atomic Quadlet pair (WI#1034).** The bridge unit carries
`Requires=lunarwing-<lane>-task-<tenant>.service`, so a committed bridge
without its task Quadlet fails in milliseconds and burns its start limit.
`render_worker_quadlet` therefore renders and stages BOTH bodies before
writing either file, and commits the task Quadlet first. A failed task
render leaves neither file on disk. `render-units` and `start-tenant` also
run `repair_orphan_worker_bridge_quadlets`, which removes an orphaned
inactive bridge Quadlet (and daemon-reloads) so the next lane start
re-renders the pair; an actively running bridge is never unlinked. This
repair does not need the lane starter, but it also does not mask a lane
that refuses at egress prep (status 4): the unit is simply absent rather
than permanently failing.

The bridge runs from root-owned `/app` (Pebble's launcher/binary lives in
`/usr/local/bin`), with a bridge-owned home such as `/home/kimi-bridge`.
Its default token directory is `$HOME/.local/state/lunarwing` (`0700`), with
`agent_auth_token` at `0400`. That directory never enters the shared volume.
The bridge PATH uses image-owned executable locations. Kimi boot files have
explicit `0555` modes; its config, hooks and compiled scripts have `0555`
directories and `0444` files independent of build-context umask. OpenCode2's
parser and out-of-band tar/config checks cover its root-owned boot tree.

**Mounts and environment.** Both roles mount the lane workspace at
`/workspace` and the lane's private named volume at `/run/lunarwing-shared`.
The task role receives the SSH-agent mount (except Kimi) and OpenCode Study
Notes mounts. The bridge receives neither. Generated task runtime and
override files strip both hub credential names; launchers and runners reject
any that remain. Kimi and Pebble executors also scrub inherited and
supplied hub credential keys after env merges. OpenCode bridges reject
non-empty `context.environment` before delegation, since serve cannot apply
per-task env grants. OpenCode clients reject non-empty `extraEnv` rather than
silently dropping it. LLM provider keys remain task-visible because the
agent needs them. The bridge still receives the lane env, including the LLM
key, and runtime/override env files are not independently included in the
container config hash; after changing them, force-recreate the pair through
mt-admin rather than assuming an existing running container refreshed them.

**IPC ownership.** The volume name is
`lunarwing-<lane>-<tenant>-ipc-v2`. A fresh volume copies these image modes:

- `/run/lunarwing-shared`: root:task-group `3770`, setgid plus sticky;
- `runner/`: task:task-group `2711`, containing `task-runner.sock` (`0660`)
  and the heartbeat state (`0640`);
- `tool-proxy/`: bridge:task-group `2711`, containing per-task proxy sockets
  that the task group can connect to.

Sticky ownership prevents task code from replacing the bridge-owned proxy
directory. Relays refuse symlinked, foreign-owned or writable proxy parents;
a missing/refused shared proxy fails a delegated task instead of running
without tools. The runner owns its socket and verifies stale entries before
unlinking them. Clients check type and expected uid/gid; Pebble also compares
the socket device/inode around connect. These checks detect drift and races,
but do not authenticate a same-uid task pretending to be the runner.

**Dispatch, cron and cleanup.** One Unix connection owns one run. It sends
`run`, receives `accepted`, then bounded progress and one terminal result;
cancel travels on that connection. Lines are capped at
`WS_MAX_PAYLOAD_BYTES + 65536`, including a bounded unterminated remainder.
Oversized output is truncated within the serialized envelope cap. Foreign
task ids are ignored. OpenCode validates `progress.done` as a boolean;
v1 follow-ups use the runner's queue without accumulating a second bridge
queue, and `prompt_refused` leaves the run alive. Run-map cleanup checks
connection identity before deleting a newer dispatch of the same job id.
Cron path validation on the OpenCode bridge creates nothing: the task runner
performs the descriptor-relative, no-symlink mkdir walk as the task uid and
passes the prepared absolute path to the executor. Kimi and Pebble also
prepare task workspaces on the task side.

#### Task deadlines and cancellation

Kimi/OpenCode handshakes are bounded by
`LUNARWING_TASK_RUNNER_TIMEOUT_MS` (default 15 s); their accepted-run deadline
is the task timeout plus 60 s. OpenCode cancellation drains for its
`OPENCODE_SESSION_ABORT_TIMEOUT_MS` (default 5 s, maximum 30 s) plus 5 s.
Pebble bounds connect, writes and acceptance to 2 s, also polling cancellation
while writing the run request; its accepted-run deadline is the task timeout
plus 60 s, followed by at most 12 s cancellation drain. Pebble reports
`timed_out` for executor/bridge deadlines and `cancelled` for hub cancel.
Its executor starts a fresh process group, kills remaining group members at
task end, bounds stderr drain, and the image uses Tini to reap orphans.
Across separate PID namespaces the bridge cannot kill task processes;
runner/container shutdown is responsible for them.

#### Health, lifecycle and audits

Task health connects to the socket and
requires a JSON pong within 2 s and a 1024-byte newline-terminated response;
`test -S` or a heartbeat file alone is insufficient. Bridge HTTP health
remains distinct; Python readiness also checks runner heartbeat freshness.
Systemd user Quadlets start the task before the bridge using `Requires=` and
`After=` (no `BindsTo=` stop-job trap). OpenRC uses paired health/supervisor
units. Stop/kill and tenant export quiescence include both roles. A missing
task unit is harmless, but failure to stop a loaded unit propagates.
`worker-listeners`, `worker-egress`, host egress health and `worker-smoke`
inspect both roles. Both are attached to the tenant egress network and
verified after start; the item-114 namespace keeper remains in force.

`remove-tenant` uses the same per-lane stop order with and without `--purge`.
It then removes every supported bridge/task container and IPC volume, every
OpenRC unit/runlevel link, and the systemd Quadlets. Systemd stops task services
and reloads the user manager before container deletion, so `Restart=on-failure`
cannot resurrect a task into teardown. Stop, inspection, container/volume
removal, attachment-query, keeper-identification, keeper-removal, and
network-removal failures abort the command; they are not warnings.

Egress teardown checks the keeper and attachments before changing any state. On
rootless Podman, a pod with the keeper's name must have the managed purpose
label and exactly one container; a foreign or multi-container pod is refused.
For a valid keeper, the only attachment the query exempts is the infra container
ID reported by that pod. The count check matters because another container
inside the pod shares its network namespace without its own network attachment.
A container that merely carries the keeper's label counts as attached. The query
uses the network filter alone, so it is the same call on Podman and on Docker.
An attachment refusal, a failed query, a failed keeper-existence check, or a
keeper that is foreign or cannot be identified therefore leaves the existing
rootless keeper pod and its namespace, both live chains, the egress network, and
the rendered state intact for repair and retry (rootful runtimes have no
keeper). Once clear, teardown flushes the chains, removes the keeper, removes
the network, and deletes the rendered state, in that order. A keeper- or
network-removal failure occurs after the flush: rendered state still remains
for retry, but the live chains have already been deleted. At any egress refusal
the tenant units, supported containers, and IPC volumes are already removed,
its ports are deallocated, and with `--purge` its database is reset. Resolve the
reported keeper problem or remove the unexpected attachment, then rerun
`remove-tenant` to finish.

**Removal after the tenant account is gone (WI#688, WI#699).** A rootless
tenant's containers, egress network and keeper live in its own store, its
egress chains live in its rootless network namespace, and all of them run as
its uid or its subordinate uids, so without the account mt-admin cannot reach
any of them. `add-tenant`, `start-tenant`, `upgrade-tenant`, and every
`remove-tenant` while the account exists record or refresh the uid and the
subordinate uid ranges in root-owned
`/var/lib/lunarwing/tenant-identity/<tenant>` (mode 0644); a finished removal
(one that leaves no former home) deletes it. Start and upgrade therefore
backfill tenants added before WI#688.

"Gone" means that the account is absent from `/etc/passwd` (useradd's local
files database, which mt-admin creates tenants in) and that the full `getent
passwd` lookup also answers "not found". glibc's `getent` answers "not found"
(exit 2) also when an NSS backend such as sssd or LDAP is down, so that answer
alone is not enough. A tenant still listed in `/etc/passwd` whose lookup fails,
an unreadable `/etc/passwd`, or a NIS-compat `+`/`-` entry there refuses the
removal.

Before changing anything, `remove-tenant` without the account proves the old
identity idle. It reads `/proc/*/status` and `/proc/*/task/*/status` twice,
with fresh listings, and refuses while any process or thread has the recorded
uid or a subordinate uid as its real, effective, saved or filesystem uid. PID 1
must also be visible as a supported host init with the same root directory as
mt-admin, so mt-admin's own readable `/proc` entry cannot satisfy the proof
when the process table is namespace- or LSM-filtered.

The process scans are paired with cgroup v2 checks, which close the race where
a chain keeps forking and exiting between passes for processes inside the
managed trees. On systemd the `user-<uid>.slice` root's `cgroup.events` must
report `populated 0`. On OpenRC the same root-level check covers the delegated
`lunarwing-<tenant>` subtree and every matching `openrc.<service>` tree,
including daemon, sidecar, worker, task-supervisor and legacy Nanocode units.
The kernel's `populated` bit covers every descendant in one read, so a process
moving between child cgroups cannot hide between separate `cgroup.procs` reads.
OpenRC services do not live in the delegated login/build subtree, so checking
that subtree alone is not sufficient. A process of a former uid outside these
named trees (for example, one left in root's cgroup by `sudo -u`) is still
covered only by the two process-table passes; the fork/exit race there remains
a known limit. A populated or unreadable cgroup refuses the removal and names
the unit to stop; stop a lingering systemd manager with `systemctl stop
user@<uid>.service` and the named OpenRC service before rerunning. An
unreadable cgroup v2 mount, or a missing, unreadable or invalid `cgroup.events`
in an existing managed tree, also refuses rather than restoring that race. When
the init system cannot be detected, the cgroup step refuses with its reason
instead of checking the OpenRC layout on a host that has none. The proof reads
`/proc/<pid>/status`, `cgroup.events` and PID 1's `comm` with `cat` rather than
Bash's `$(<file)`: under `set -e`, Bash 5.2 ends the shell when the redirection
of `$(<file)` fails, before a `||` branch can print why, so a task that exits
during the scan or a tree found without `cgroup.events` would lose the refusal.
The other `$(<file)` reads in mt-admin read a file tested with `-f`/`-r` just
before, a file mt-admin has just written, or run inside a command substitution
whose failure the caller already handles; they are left as they are.

The recorded ranges are cross-checked against the current `/etc/subuid`.
Entries still naming the tenant or its former uid must match the record, and
another account's entry may not overlap a recorded range. The refusal says
whether the current-side or record-side range differs. No entry for the deleted
account is normal. The removal also refuses when the record is missing (the
tenant was already removed, or was added before WI#688), a symbolic link,
malformed (CRLF, more than one `UID=` line, an invalid range) or without a
subordinate range, when the uid now belongs to another account, or when the
status of a live task cannot be read. If a new account owns the former uid or
any part of its range, stop and remove that account and its workloads before
retrying. For a LunarWing tenant, save that tenant's data first, then run
`remove-tenant <new-owner> --purge`; this clears the conflicting account and
subordinate-range ownership so the former tenant's proof can run without
guessing which processes belong to which identity.

Once the old identity is proven idle, every lane stop, the init-level unit stop
rosters, legacy Nanocode supervision, container and IPC-volume removal, the
PostgreSQL stop and the `--purge` data reset skip their account-dependent
steps and say so. The unsafe installed-proxy-unit refusal runs before the
OpenRC account-gone skip: its repair (`render-units --all-proxies`) needs no
tenant account, and skipping the roster must never hide the repair hint.
Standalone `stop-pg`, `stop-tenant` and `stop-worker` use the same proof: if it
fails they exit non-zero because the stop state is unknown, rather than
successfully report a skip; `stop-worker` names the skip it performed. The
egress teardown proves the identity idle again and deletes the rendered egress
state. On rootless Podman it flushes nothing: the chains lived only in the
tenant's rootless network namespace, which needs the account to enter and in
which no process is left (another runtime's host-side chains are flushed as
usual). The network and keeper definitions and the PostgreSQL data volume stay
in the store under the former home. When that home still exists it is owned by
the orphaned uid, which the next `useradd` may hand to a new account.
`remove-tenant <tenant> --purge` deletes the former home and reaps
`/run/user/<uid>` from the recorded uid, and says that it did. A removal
without `--purge` keeps the home, prints the orphaned-uid warning, and keeps the
identity record so that the documented follow-up
`remove-tenant <tenant> --purge` can still prove the former uid idle; deleting
the record there would make that purge refuse for want of a uid. `add-tenant`
warns when the target home already exists and belongs to a different uid (an
orphaned uid from a removed tenant, or another account), because
`useradd --create-home` leaves an existing home in place and the new tenant
would inherit what is in it; remove the home before adding the tenant. A
rootful runtime needs no account: its stops and removals still run against
root's store.

**Read-only probes with the account gone (WI#1142).** `_ctr` dies when a
rootless tenant has no account (`id -u` fails) and `die` is a bare `exit 1`, so
it ends the process instead of returning to its caller. That is what a mutating
lane wants, and the wrong answer for a predicate that only asks a question.
`ports_migrate_v19`'s LunarVision sidecar probe called `_ctr` directly, and since
`ports_registry_init` runs on every subcommand, a single registry tenant with no
OS account made every mt-admin command — including the `remove-tenant` that
would fix it — exit 1 before doing anything, and the registry never advanced
past v18. The read-only container probes now run their call in a subshell
(`_ctr_probe` / `_ctr_inspect_probe` in `ic/scripts/mt-admin-lib/02-containers.sh`),
so the exit becomes a non-zero answer the caller already handles. A rootless
tenant whose account is provably gone **and** whose former identity is proven
idle (WI#1147) owns no container store at all, so the v19 migration records
`vision.mode = "disabled"` for it instead of leaving it on the `local` default.
Both halves are required, exactly as in the stop and removal lanes above: a gone
account does not prove the workloads are gone, and a sidecar of the former uid
or its subordinate range can outlive `userdel` and keep serving. `disabled` is
permanent for the health pipeline, so recording it on the account half alone
would drop a live sidecar from health coverage for good. An account that merely
fails to resolve (NSS down) is not treated as gone, and a former identity that
cannot be proven idle — a live former-uid process, a missing or malformed
identity record, an unreadable process table or cgroup tree — keeps the
conservative answer. The same containment covers
the `status`, worker-status, worker-failure-log and systemd sidecar-asset
predicates. Use the probe helpers for any new read-only `_ctr` call site; a
command substitution contains the exit on its own.

**OpenRC sidecar assets, `stop_tenant_vision` and `stop_worker` (WI#1146).**
WI#1142 converted the systemd sidecar-asset renderers only, so the OpenRC twins
still called `_ctr_inspect` directly and `render-units <tenant>` — the
documented repair path — died mid-render on a rootless tenant whose account is
gone and whose vision/voice unit files are absent. `stop_tenant_vision` had the
same defect on the `stop-tenant`/`remove-tenant` paths, and it was sharper: the
v19 migration records `vision.mode = "disabled"` for precisely that tenant, so
the migration's own output short-circuited into the dying call and `remove-tenant`
died on its first lane. All three call sites now use `_ctr_inspect_probe`, and
`stop_tenant_vision` runs its account-gone guard before its first runtime call
instead of after it. One trade-off is worth knowing: the probe discards stderr,
so a predicate that cannot reach a broken runtime reads as "no container" and
its assets are silently skipped rather than rendered. That is the right answer
for a predicate that only asks a question, and the wrong one for a lane that
must not lose a container — those keep the direct call on purpose.

For a tenant without a record:

1. Recover the uid from the former home: `stat -c %u /home/<tenant>`. Take the
   subordinate uid range from a backup of `/etc/subuid`, for example
   `/etc/subuid-`, the copy shadow's tools keep from before their last change
   (good only if nothing changed the file after the `userdel`); `userdel`
   removes the tenant's line.
2. Confirm with `ps -eLo ruid,euid,suid,fsuid,pid,args` that no process or
   thread has that uid or a uid in that range in any of the four columns.
3. Write `UID=<uid>` and `SUBUID=<start>:<count>` lines to the record file as
   root, then rerun `remove-tenant`.

**Rootful workspace redirects (QP-4/RH-2).** Rootless keep-id maps the task
uid to its tenant account. Rootful runtimes use fixed lane uids, so checking
symlinks only during host preparation is insufficient: the runtime can
re-resolve the bind source after a tenant replaces it. mt-admin records the
verified source's device/inode in `LUNARWING_WORKSPACE_ID` and sets
`LUNARWING_ROOTFUL_WORKSPACE=1` after env overrides on both containers.
Each launcher compares the mounted workspace before task setup or bridge
credential staging, including ordinary runtime auto-restarts. A different
inode, even with the same owner, refuses startup. The `workspace-inode-v1`
launch-contract suffix recreates rootful containers lacking this pin. If an
operator deliberately replaces a workspace directory, stop the pair via
mt-admin, remove the stopped pair from that tenant's runtime store, then
start it through mt-admin to record the new identity. Preserve the IPC-v2
volume and workspace contents; a plain restart keeps the old pin and must
fail. The guard does not restore
per-tenant host uids after a container escape: rootful lanes still share
fixed numeric task ids. Prefer rootless keep-id for that additional boundary.

**Authority limit (QP-9).** Every concurrent and successive task in one task
container shares its uid, loopback serve API, workspace, runner socket and
grants. A task can signal/trace its runner, replace a task-owned socket or
leave a process that deliberately escapes the process group. Process-group
cleanup and inode checks reduce accidental leftovers and races; they do not
isolate jobs from each other. Use separate worker pairs for different users
or grant domains. Splitting protects the bridge credential, not one task
from another task inside the same pair.

**Upgrade and rollback.** Rebuild the lane images, then use mt-admin
`start-tenant`/`upgrade-tenant` to reconcile paired units and containers.
Image-id and split launch contracts recreate old containers; the new
`-ipc-v2` name avoids adopting old writable IPC directories. Never reuse the
old volume by renaming it. Preserve the workspace; old IPC volumes may be
removed only after both old roles are stopped. A rollback must restore
matching image, mt-admin, unit and IPC contracts together, and reinstates the
older credential model. Protected candidate builds, out-of-band OpenCode2
verification, whole-image reproducibility and live tenant audits remain
required before publishing/deploying rebuilt images; local source and runner
tests do not establish those deployment results.

**Local Compose examples.** Each lane's `docker-compose.yml` starts its
non-root task service before its bridge using the same IPC-v2 modes and
bounded task health probe. Only the bridge and the explicit smoke client
receive the hub credential; task env overrides both hub credential names
to empty even when an optional env file supplied them. Bridge ports publish
on loopback. Compose does not install mt-admin's tenant egress firewall,
init units or rootful workspace identity pin; use mt-admin for managed
multi-tenant operation. Before running a bind-workspace example, create
`workspace`, `logs` and `results` owned by the image's mapped task uid/gid
and grant the workspace task-group access (`2770`). On rootless Podman,
perform ownership preparation inside `podman unshare`; on Docker, use the
image's numeric uid/gid. Do not pass the bridge credential to a one-shot CLI
container. Recreate both services after image/env changes; do not reuse old
IPC volumes.

**Host-side workspace prep (WI#453, the WI#446 closeout):** all five lane
workspace directories live inside the
tenant-controlled `~/lunarwing` tree, so the historical root `mkdir -p` +
unbounded `chown -R` is gone. `prepare_worker_workspace`
(`ic/scripts/mt-admin-lib/09-worker-config.sh`) runs the
`darkirc_path_components_safe` walk FIRST (a symlinked ancestor refuses
before anything is created behind the link), creates the directory AS the
tenant, then enforces the leaf contract and, on rootful runtimes — which
need the bind mount handed to the image uid — chowns it, bounded with
`--no-dereference` so the recursive walk never follows a symlink. MI-3 (run-186 review) + NR-1/NR-2 (run-206 review): the rootful branch
`cd`s into the directory to pin `.`, then verifies where it landed (`pwd -P`
must equal `$workspace_dir` and `stat -c %u .` must still be one of the two
accepted owners) before any chown or chmod runs, closing the swap window
between the pre-`cd` path checks and `cd`; it then chowns only the top node
on first creation (not `-R`, since the directory is empty), and when
content exists, walks with `find -mindepth 1` skipping regular files with
a link count above 1 (a tenant-planted hard link to an outside file keeps
its owner). Every Quadlet renderer and imperative workspace caller makes a
refusal fatal.

The leaf-uid gate accepts exactly two owners: the tenant root's uid
(provisioned tenant-owned by `create_tenant_user`, and what every rootless
leaf stays), and — on rootful hosts, where the chown legitimately hands
the leaf to the container uid and never restores tenant ownership — this
lane's own container uid, so a second call is idempotent. Any other owner
is refused before the chown, which is what stops a tenant from renaming
another lane's workspace (or any foreign-owned directory) into this slot:
run-203 review of !1880 showed the !1880 fix had dropped that refusal
entirely. Rootless keep-id maps the tenant identity, so no chown runs
there and a foreign owner is always a spoof signal.

Mode: rootless keeps `chmod 2770` through `tenant_chmod` (root has no
business touching a mode under a tenant-writable parent, WI#390). On
rootful the tenant no longer owns the leaf after the chown, so
`tenant_chmod` would fail `EPERM` on the first call — root sets `2770`
itself, inside the verified `cd`, where `.` is the directory it already
entered, so no symlink can be followed.

Pins: the six workspace-symlink pins, the post-`cd` symlink/owner swap pins
(NR-1), the hard-link-skip pin, and the rootful real-chown block in
`test-mt-admin-kimi.sh` — tenant `nobody`, real `chown`, real uid switch —
which asserts calls 1 and 2 both succeed with the leaf at the container uid
and mode 2770, that a foreign-owned leaf renamed into the slot is refused
with its ownership untouched, and that a tenant symlink or foreign-dir swap
between the pre-`cd` checks and `cd` is refused on enter without touching
the decoy's owner or mode. All mutation-verified (reverting to the old root
`mkdir -p` + `chown -R` shape fails the symlink pins; restoring
`tenant_chmod` on the rootful path, removing the two-owner gate, or
dropping the post-`cd` `pwd -P`/`stat -c %u .` check fails the NR-1 and
real-chown pins). That block needs euid 0 plus a mapped uid 10001 and a
working uid switch, so it self-skips with a named reason elsewhere (the dev
VM runs it under `podman unshare`).

### Baked-config rewrite contract (WI#529)

The worker images make their task-side inputs immutable: `/app/config` (and
the hooks/scripts trees) are root-owned `0555` directories with `0444` files,
and the image build fails if any write bit or non-root owner survives
(`opencode4lunarwing/Dockerfile`, `kimicode4lunarwing/Dockerfile`,
`opencode2.4lunarwing/Dockerfile`). That hardening is the image layer's
inventory guarantee, not a promise about the consumer's workspace copy.
Because `cp` inherits the source mode, every in-container consumer that
rewrites a config got a `0444` file and died `EACCES` on the first write —
WI#523 was that shape for the OpenCode v1 model/baseURL block.

The contract, binding:

- **Baked originals never change.** Consumers write a task-owned workspace
  copy. `opencode4lunarwing/entrypoint-task-setup.sh` owns the two helpers
  that carry the knowledge — `materialize_config_copy` (`cp` then
  `chmod u+w` on the copy) and `ensure_config_rewritable` (an alias or a
  missing target is materialized from the baked source; a non-writable
  regular file is widened from **its own** content, so an earlier
  injector's rewrite is never reverted) — and every consumer uses
  them: the model/baseURL rewrite, the Paseo MCP injector and the Study
  Notes MCP injector. `opencode2.4lunarwing/entrypoint.sh` performs the
  same sequence for `opencode2.json`; the Kimi lane writes
  `$KIMI_CODE_HOME/config.toml` from a temp file and never touches the
  baked source.
- **The no-override path is a symlink to the baked original**, and the
  WI#330 placeholder sentinel reads through it. The task setup asserts the
  alias resolves to the baked config and that it is readable by the task
  uid, so a future mode, ownership or layout change fails loudly instead of
  silently grepping something else. `opencode2.4lunarwing/entrypoint.sh`
  carries the same alias binding for its `$OPENCODE_CONFIG` sentinel.
- **One test binds the three copies of the knowledge.**
  `.gitlab/tests/test_worker_config_rewrite_contract.py` statically pins
  the Dockerfile gate, the helper use at every in-place write, and the Kimi
  lane's write shape, then runs the real task setup as the task uid against
  a `0444` fixture (overrides, Paseo-only, Study-Notes-only, sentinel and
  linked no-override paths). Both OpenCode v1 and Kimi image builds also
  execute the real task setup as their task uid and assert the materialized
  copy is writable while the baked file stays `0444`.

Adding an in-place writer? Route it through the helpers and add a live
fixture; do not widen the baked file's mode to make a consumer work.

### Runtime LLM endpoint is an agent-writable lever (WI#1039)

The lane config the server reads lives in the agent's own workspace mount:
the entrypoint materializes `$WORKSPACE_ROOT/.opencode/opencode2.json` and
exports it as `OPENCODE_CONFIG` (`entrypoint.sh`), and the agent can rewrite
that file or plant a workspace `opencode.json`/`opencode.jsonc`/`.opencode`
document that upstream's walk-up discovery merges above it. So an agent can
repoint the lane's entire LLM traffic — prompts, session content, credentials
in context — at an endpoint of its choosing. The egress allowlist (WI#424
control 1) bounds this to hosts the operator already allowed, typically a
different port or path on the same host; it is a lever, not an escape. The
`share:auto` and permission-append levers were already covered by the
root-owned baked config (WI#357 run-79 EI-5); the endpoint was not, because
the consumer of that value is agent-owned by construction.

Three parts, all naive-use guards of the same class:

- **The boot survives plants at the config path.** Both the target and its
  parent are in the workspace mount, so the agent can `mkdir` the target,
  plant a FIFO, or replace `.opencode` with a regular file. `rm -rf` on both
  and a conditional removal of a non-directory `.opencode` keep the boot from
  crash-looping under `set -e`; `ln -sfn` over a planted *directory* links
  inside it, so the target removal is unconditional. A real `.opencode`
  directory is kept — it may hold agent state. `entrypoint_config_test.py`
  pins each shape.
- **The record path survives the same plants.** The boot record sits in the
  same agent-writable directory as the config, and `GET /config` re-reads it
  per request, so both launchers `rm -rf` it before writing (a planted
  directory crash-loops the boot under `set -e`; a FIFO blocks the redirect
  in `open()` with no timeout — `2>/dev/null || true` cannot help there,
  WI#1047). `LocalReader` stats with `S_ISREG` before opening anything, so a
  FIFO/socket/device is never opened, and the health server is a
  `ThreadingHTTPServer` so a slow `/config` cannot wedge `/health` and
  `/ready`. A non-regular or non-UTF-8 file is a hard 409 saying so, never a
  pass: `None` means "absent", and scoring it as absent would turn a corrupt
  file green. WI#1071 applies the same rule to a discovered project document:
  `LocalReader.exists` (a bare `stat`, never an open) sees a path the reader's
  uid cannot open, so a 0600 workspace `opencode.json` is reported rather than
  scored as no override. The smoke's transport answers `exists` with `test -e`
  for the same reason.
- **Detection at runtime.** The entrypoint records the rendered
  `OPENCODE2_BASE_URL` to `$WORKSPACE_ROOT/.opencode/expected-base-url`; the
  health server's `GET /config` (`scripts/config_integrity.py`) re-reads the
  effective config and every discovered project document on each request and
  answers 200 when each provider's `baseURL` still equals the render, 409
  with the mismatched providers otherwise. Detection only — the server is
  not restarted and the config is not rewritten. It resolves the endpoint from
  both spellings upstream accepts and `migrateStandardProvider` merges —
  `settings.baseURL` and the v1 `options.baseURL`, the latter winning on
  disagreement — and it fails closed:
  a provider with neither spelling is reported `unresolved` rather than
  matched, and an absent or emptied `providers` object, an unparseable config,
  a non-object `providers` value and a `model` selection naming a provider
  that does not exist are all 409. Discovery walks up from the session
  directory only (`OPENCODE_SESSION_DIR` when set), matching upstream's
  `fs.up` walk; a workspace child or sibling directory is never read, so
  neither is a document planted there (WI#1088). The discovered documents
  merge in upstream's order (WI#1088): every direct `opencode.json`/
  `opencode.jsonc` first, then every `.opencode` directory's documents
  (`packages/core/src/config.ts`), so a `.opencode` document outranks a
  nearer direct one; depth only decides inside a class. A discovered
  *document* that exists but cannot be scored is a 409 too (WI#1071): the
  health server runs as the bridge uid while the workspace is owned by the
  task uid, so a 0660 default is one `chmod 600` away from being unopenable to
  the detector while upstream still reads it and the lane's traffic follows
  it. A planted FIFO/directory is `stat`ed but never opened, and a document
  with one bad byte is reported; only an *absent* document stays green. The
  documents are parsed in the dialect upstream parses them in (WI#1080):
  upstream loads every config source, project documents included, through
  `jsonc-parser` with `allowTrailingComma` (`packages/core/src/config.ts` at
  the pinned ref), so `//` and `/* */` comments and a trailing comma are an
  override here too, not an unreadable document. Comments are blanked and the
  comma dropped before a strict parse, so a genuine syntax error still fails
  and reports the original line and column. The allowances are a subset of
  upstream's (WI#1084): an unterminated block comment, a bare
  `NaN`/`Infinity`, and the degenerate `{,}` are syntax errors, because
  `jsonc-parser` rejects them and a repairing document upstream ignores must
  not turn a live drift into a pass. What it still does **not** cover
  (WI#1046): an agent that rewrites the record in
  lockstep; a `baseURL` set only on an individual *model*'s `settings`, which
  upstream lets carry its own route and endpoint; a non-literal endpoint — URL
  variables such as `${HOST}` are compared unexpanded, and a provider package
  that builds its own URL from other settings has no value here to compare;
  and `opencode.json` documents above the workspace.

  An explicit `"baseURL": null` in an entry *clears* the endpoint rather than
  inheriting the parent's (WI#1072). Upstream's `mergeOverlay` writes the null
  over the inherited value (`mergeRecord`,
  `packages/core/src/aisdk-native.ts:41-44` at the pinned ref), and the route's
  endpoint falls back only over a *missing* default (`Endpoint.merge`,
  `packages/ai/src/route/endpoint.ts:44`), so a cleared provider has no
  endpoint at all. The detector therefore scores it `unresolved` with the
  provider named in `cleared`, never as inherited. An entry that omits the key
  still inherits. Measured against the v2.4.4 source at
  `5b84793faccfc258d866080ae3d9bdc3586c6ae9` (the pin this was measured at);
  the AUN-1 assumption in the
  `apply()` comment that an unendpointed entry always inherits was wrong for
  the present-null shape.
- **Assertions.** `exposure_policy_assert.py` pins both boot guards, the
  record write and its plant guard in both launchers;
  `runtime_smoke_entrypoint.sh` requires `/config` to answer 200 with
  `expected` equal to `OPENCODE2_BASE_URL`; `runtime_smoke.py`
  carries the same comparison as the `base_url` check for `--profile
  container`/`remote`. That check resolves the lane config from
  `OPENCODE_CONFIG`, else `$WORKSPACE_ROOT/.opencode/opencode2.json` — the
  entrypoint's own default — so the build-time started-entrypoint smoke,
  whose process env carries `WORKSPACE_ROOT` but not the entrypoint's
  `OPENCODE_CONFIG` export, reads the same materialized file the server does
  (WI#1042).

The record lives in the same agent-writable directory, so an agent that
rewrites it in lockstep still passes — the check catches accidental and
naive drift, not a fully coordinated rewrite. `/config` is not part of the
`/health` readiness path, so drift never fails orchestration or restarts.

### Pebble task sandbox: procps is unsupported (WI#480)

Upstream pebble enables its namespace sandbox by default. Its Bash tool runs
commands through `unshare --user --map-root-user --mount --ipc --pid --uts
--fork sh -lc …` (`pebble/crates/runtime/src/sandbox.rs`) without remounting
`/proc`. The inherited procfs therefore belongs to the container's outer PID
namespace, while `getpid()` in the command returns a PID from the new inner
namespace. procps 4.0.2's `ps` self-select uses that inner PID and cannot
reliably find its own entry in the outer `/proc`; it exits with `fatal library
error, lookup self` when no such entry exists.

This is not a deliberate `hidepid` control, and the WI#400 `setpriv` drop alone
does not cause it. On the image's pinned bookworm runtime with procps
`2:4.0.2-3`, the production keep-id/capability/no-new-privileges launch plus
the production `setpriv` drop ran `ps aux` successfully; adding pebble's exact
`unshare` argv reproduced the fatal error. Adding `--mount-proc` was rejected
with `Operation not permitted` by that same production launch. Do not disable
the PID namespace or relax the container security options merely to make `ps`
available.

For lifecycle checks of a child started by the same task shell, use the shell's
namespace-local PID with `kill` and `wait`, not `/proc/$!`:

```sh
server-command &
pid=$!
kill -0 "$pid" 2>/dev/null  # liveness check
kill -TERM "$pid"
wait "$pid"                 # shutdown status (143 after SIGTERM)
```

If `set -e` is active, put `wait` in an `if` condition when a non-zero exit is
expected. For metadata, `/proc/self/status`, `/proc/self/cmdline` and
`/proc/self/fd` remain usable from the process they describe because the magic
`self` link needs no numeric PID translation. `/proc/self/status` records the
outer PID in `Pid:` and the outer-to-inner mapping in `NSpid:`. To inspect
another process through `/proc/<pid>/status` or `/proc/<pid>/cmdline`, use its
outer-namespace PID (for example, the first value in its `NSpid:` line), never
an inner-namespace `$!`. Host-side diagnostics that already have the outer PID
are unaffected.

## WebSocket message limits

The daemon accepts external-worker messages and individual WebSocket frames
up to **16 MiB**, including envelope overhead. Fragmentation does not bypass
the total-message limit. This applies to every worker, even with an empty
`tool_allowlist`; exceeding the bound fails the job with a WebSocket size
error and drops the connection. Proxied `tool_call` messages additionally
have an independent **256 KiB** limit before dispatch.

Kimi's `WS_MAX_PAYLOAD_BYTES` defaults to 1,048,576 bytes and can be raised to
16,777,216 bytes; its serializer caps the whole envelope. The daemon limit
accommodates that maximum. OpenCode and Pebble bridges do not currently cap
their outgoing envelopes, so outputs above 16 MiB still exceed the transport
contract. Results/progress between 1 and 16 MiB are accepted (MR !1540 DX-1/DX-3).
Note the interplay with the WI#324 tool proxy (MR !1549 EF-9): raising the
hub's tool-output safety cap (`SAFETY_MAX_OUTPUT_LENGTH`, default 100,000
bytes) past the worker bridge's inbound `maxPayload` (Kimi default 1 MiB)
means a large `tool_result` trips the worker's own WS layer — ws (8.23.2
since WI#1168) closes the connection with a 1009 (message too big) error, and the bridge
then aborts the task that was running on that socket (MR !1561 EV-5). Keep
the worker's `WS_MAX_PAYLOAD_BYTES` at or above the hub cap when tuning it.

## LLM request latency, heartbeats and timeouts (WI#477)

Where each part of this topic lives, so a reader does not have to scan the
page. Everything below is maintained here.

| Question | Section |
|---|---|
| How do Kimi and Pebble emit heartbeat and progress events, and what do the request index and elapsed seconds mean? | [Heartbeat and progress events](#heartbeat-and-progress-events) |
| How is the LLM request timeout configured, what is its default, and how are timeout and cancellation reported? | [Per-attempt request timeouts](#per-attempt-request-timeouts), then [Stop reasons: timeout, silence and cancellation](#stop-reasons-timeout-silence-and-cancellation) |
| What bounds the whole task, and how do task deadlines differ from the per-attempt limits? | [Task deadlines and cancellation](#task-deadlines-and-cancellation) |

Large coding turns are not expected to finish at ordinary chat latency. A small
direct request can answer in under a minute, while a large request with a long
context and many tool results can spend several minutes queued before its first
token; the silverzoom evidence recorded **508.8 s** to first token and about
8.5 s of subsequent streaming. Treat a multi-minute request as possible, not as
proof of a dead worker. The heartbeat and deadline below make that wait visible
without turning it into an ETA.

### Heartbeat and progress events

Both workers default to a **120 s** progress heartbeat. While an LLM request is
outstanding, the persisted `task_progress` / `job_events` text carries its
one-based logical request index and elapsed seconds, for example
`[worker] Still waiting for Pebble response; request 2 elapsed 240s; task remains active.`
The existing `[worker] … ; task remains active.` daemon filtering contract is
unchanged. Kimi also reports the following tool-wait phase with the same index
and elapsed fields. Its request index is inferred from assistant/tool stream
boundaries: it starts at 1 and advances after every tool call from the previous
response has a result. Pebble's pinned build emits exact start/finish markers
around each runtime API call through the reviewed
`pebble4lunarwing/patches/wi477-request-events.patch`; those markers are enabled
only by the bridge, so ordinary Pebble CLI JSON output is unchanged. Native
retries stay on the same logical request index.

`KIMI_PROGRESS_HEARTBEAT_MS` and `PEBBLE_PROGRESS_HEARTBEAT_MS` both default
to `120000` and are clamped to `0..300000`. Setting either to `0` disables
that worker's heartbeats. Other progress events and deadlines still apply.

- **Kimi** skips a tick if it emitted progress within the interval
  (`lastProgressAt`). The heartbeat names the current phase: `response`
  while awaiting the model or `tool results` while calls are outstanding.
  `elapsed` counts seconds in that phase. The clock resets when Kimi starts
  waiting for tools, even though the request index stays the same.
- **Pebble** emits on each tick while the request is marked `awaiting`,
  even after recent progress. A request start marker sets the index and
  resets `elapsed`. A matching finish marker suspends heartbeats until
  the next request starts.

For example, Kimi can report a long tool wait for request 2:

```
[worker] Still waiting for Kimi Code tool results; request 2 elapsed 240s; task remains active.
```

### Per-attempt request timeouts

- **Kimi:** `KIMI_CODE_LLM_HEADERS_TIMEOUT_MS` defaults to **900000 ms**
  (15 minutes, clamped to 1000..86400000). This is the CLI's native per-attempt
  response-headers deadline, covering connection and time to response headers,
  not the entire token stream. `turn.step.retrying` becomes a visible worker
  progress event with the request index, next/max attempt, delay and bounded
  error class; final failure still produces the task error result. The bridge
  applies the operator value after task-supplied env, so a task cannot extend
  it. mt-admin forwards the key from `lunarwing.env` into the protected
  `kimi-runtime.env`. Upstream Kimi does not apply this override through a
  SOCKS proxy: it warns and keeps its own default headers timeout; use a direct
  or HTTP-proxy connection when relying on this deadline.
  `KIMI_SILENCE_TIMEOUT_MS` remains a separate whole-CLI no-output watchdog.
- **Pebble:** `PEBBLE_API_TIMEOUT_SECS` defaults to **600 s** (clamped to
  1..86400). This is the native reqwest per-HTTP-attempt total request timeout.
  Retryable expiry produces the upstream `[llm-retry]` marker plus a visible
  worker event carrying the current request index; exhausted or non-retryable
  failures reach the task error result. The bridge overrides task-supplied
  values with the operator value. `PEBBLE_PROGRESS_HEARTBEAT_MS=0` disables
  heartbeats, not the API deadline. The reqwest setting does not replace
  provider-specific deadlines such as the Grok ACP response timeout.

These are **per-attempt** limits, not a promise for a whole turn: retries can
multiply the wait (Pebble defaults to two retries after the initial attempt),
and each task's existing `timeout_ms` remains the outer bound — see
[Task deadlines and cancellation](#task-deadlines-and-cancellation). Choose values
that accommodate the expected large-request envelope, and inspect the visible
retry/failure event rather than waiting silently for the outer task deadline.

### Stop reasons: timeout, silence and cancellation

The Kimi executor (`kimicode4lunarwing/scripts/kimi_task_executor.ts`)
distinguishes three stop reasons. Each terminal `task_result` retains
partial output up to the configured output limit.

| Stop reason | Trigger | Terminal status | `error` field |
|---|---|---|---|
| `timeout` | The task's own `timeout_ms` elapses | `timed_out` | `Task timed out after {timeoutMs}ms` |
| `silence` | `KIMI_SILENCE_TIMEOUT_MS` (default 900000 ms, clamped to `0..86400000`; `0` disables) elapses without CLI stdout | `timed_out` | `kimi produced no stream output for {budget}ms (wedged after {N}ms of runtime); partial output preserved` |
| `cancelled` | The hub cancels the task (`abortSignal` fires) | `cancelled` | `null` |

The executor caps the silence budget at the task timeout. Any byte on CLI
stdout resets the silence clock; executor heartbeats leave it running.
`KIMI_CODE_LLM_HEADERS_TIMEOUT_MS` independently limits each attempt to
receive response headers. Either timer can fire first. For example, a
shorter silence budget can stop a quiet CLI while it is still waiting for
headers. Check the terminal error and retry events to identify what fired.

On any stop the executor signals the CLI's **process group** with `SIGTERM`,
then escalates to `SIGKILL` after `KIMI_KILL_GRACE_MS` (default 7000 ms,
clamped to `100..30000`). A cancellation that arrives before the CLI spawns
resolves immediately as `cancelled` without starting a process.

So a Kimi task the hub cancels reports status `cancelled` with `error: null`
and the partial output intact — the same wire value every lane uses for hub
cancellation (see the terminal `task_result` status list below). A task the
executor stopped on its own deadline or on silence reports `timed_out` with a
non-null `error` naming which of the two fired. Pebble distinguishes the same
two classes: `timed_out` for executor/bridge deadlines and `cancelled` for hub
cancel.

## Worker-side tool proxy bridge (WI#324)

The kimi worker image ships the WI#324 worker-side bridge: a per-task unix
socket relay in `lunarwing_bridge.ts` plus a thin stdio MCP server
(`scripts/lunarwing_mcp_server.ts`) registered in `$KIMI_CODE_HOME/mcp.json`.
Since WI#848 that registration is a root-owned image input
(`config/mcp.json`, materialized by `entrypoint-task-setup.sh` at every
container start and re-materialized by `kimi_task_executor.ts` before every
CLI spawn): the CLI trusts the user-level file without any workspace-trust
prompt and starts its servers before the first model turn, outside the
`PreToolUse` Bash hook, so its content cannot come from task state. Point
`KIMI_MCP_SOURCE` at another root-owned file to override the entry
(`{"mcpServers":{}}` or `"enabled": false` opts out); a task's edit to the
runtime file is reverted before the next session, and the guard denies the
literal spellings that name it.
The kimi CLI spawns the shim per task session; the bridge injects
`LUNARWING_TASK_ID` / `LUNARWING_TOOL_PROXY_SOCKET` per task, and the shim
translates MCP `tools/list` / `tools/call` into `tool_list` / `tool_call`
frames on the existing hub WebSocket. Tools appear to the agent as
`mcp__lunarwing__<name>`; the hub stays deny-by-default until the worker's
`tool_allowlist` (or `cron.tool_allowlist` for tick jobs — MR !1506 CQ-10)
grants phase-1 names. On multi-tenant hosts the grant is rendered by
`lunarwing-mt-admin.sh configure-worker-tools <tenant> <worker> <tools|none>`
(it validates against the daemon's phase-1 set, refuses `mode = "cron"`
entries, and needs `restart-tenant` to load; editing `config.toml` by hand
works on single-node installs). `LUNARWING_TOOL_PROXY_TIMEOUT_MS` bounds one
proxied call (default 300000, capped 900000).

The opencode worker image ships the same relay in its
`scripts/lunarwing_bridge.ts`, but the in-task half is an opencode plugin
(`scripts/lunarwing_tool_plugin.ts`, registered by absolute path in
`config/opencode.json`) rather than an MCP shim: `opencode serve` owns MCP
servers per project Instance with the serve process's frozen environment,
so a per-task socket env cannot reach an MCP child. The plugin statically
registers the phase-1 tools as `lunarwing_<name>`; each call resolves the
session's task id from its title (`lunarwing-opencode-<task_id>`, with
subagent child sessions resolved through the root session via `parentID`)
through the plugin host's authenticated client (first-title-wins cached) and
relays over the task's socket. The static tools are visible even without a
grant — ungranted calls return the hub's denial as a tool error. The
first-title-wins cache is not an isolation boundary: any process in the
container can rename a session before its first call, create a session with
another task's title or `parentID` over the loopback serve API, or connect
to another task's socket directly — all of these stay inside the
container's single hub-enforced grant and change only which job a call is
attributed to. The opencode2 worker image ships the same relay plus a v2
serve-process plugin (`scripts/lunarwing_tool_plugin/index.ts`, a directory
plugin registered by absolute path in `config/opencode2.json`'s `plugins`
array — v2 drops configured plugin file paths): the v2 promise plugin API
registers the phase-1 tools via `ctx.tool.transform` as direct
(`codemode: false`) tools with plain JSON Schema inputs, each `execute()`
resolves the calling session's task id from its title
(`lunarwing-opencode2-<task_id>`) through the plugin context's in-process
session API, and relays over the task's socket with the same
first-title-wins caching and the same "not an isolation boundary" limits.

The pebble worker ships the same relay in Rust, inside the
`pebble4lunarwing` bridge binary (`src/tool_proxy.rs`): one relay per hub
connection, one per-task unix socket per accepted task, the same NDJSON IPC
shapes, identifier bounds and locally pre-checked 256 KiB `tool_call` frame
cap, and the same EF-2 never-fail lifecycle / EF-9+EV-4
fail-fast-on-hub-close semantics. The in-task half is a thin stdio MCP
server like the kimi lane's, also inside the same binary
(`pebble4lunarwing mcp-shim`, `src/mcp_shim.rs`): pebble discovers
`mcpServers.lunarwing` from the baked
`$PEBBLE_CONFIG_HOME/settings.json` (`/etc/lunarwing/pebble`; root-owned
`0555`/`0444`, and since the WI#400 split that DOES protect it from task
code, which now runs as the task uid) and spawns a
fresh shim for tool discovery and for each tool call, passing its process env through to the MCP child, so the
executor's per-task `LUNARWING_TASK_ID` / `LUNARWING_TOOL_PROXY_SOCKET`
injection (applied after task-supplied env, and stripped from both
inherited and task-supplied env alongside `AGENT_AUTH_TOKEN`) reaches the
shim. Tools appear as `mcp__lunarwing__<name>`; without the proxy env the
shim advertises zero tools. Note pebble merges project-scope
`.pebble/settings.json` from the task workspace, so workspace content can
shadow or disable the `lunarwing` entry — the hub stays authoritative, same
as the kimi loader (EF-10). The flip side of the read-only config home
(run-166 LD-16): pebble's own state writes into
`$PEBBLE_CONFIG_HOME` now fail under the split, so its model state
(`state.json`, `model-catalogs.json`, cached credentials) is not persisted
across runs; some call sites ignore those errors and some surface them.
Seeding a task-owned `~/.pebble` with the baked `settings.json` is the
known follow-up shape if that ever becomes load-bearing. See
[`docs/proposals/EXTERNAL-WORKER-TOOL-PROXY.md`](../proposals/EXTERNAL-WORKER-TOOL-PROXY.md)
for the wire contract.

**One worker container is one authority domain** (MR !1549 EF-1): every
concurrent and successive job in a container runs as the same uid, and any
process in it can connect to another task's relay socket and act with that
job's grant — including a detached leftover process waiting for later tasks.
Per-user isolation therefore requires per-user workers. Because a tick job
could borrow a concurrent interactive job's grant this way, a `mode = "cron"`
worker's worker-level `tool_allowlist` is stripped at manager load (logged
as an error): a cron worker container never holds more than its
`cron.tool_allowlist`, and ordinary dispatches to it get no proxied tools.
The strip is applied per worker entry, but the authority domain is the
container: never point an entry that has a `tool_allowlist` at the same
endpoint as a `mode = "cron"` entry — give a cron mission its own
container. Two cron entries pointing at the same container likewise
share one authority domain (one mission's tick can borrow the other's
`cron.tool_allowlist` through another tick's relay socket, concurrent
or later — a leftover process can wait for it), so the manager now
detects that pairing at load (WI#396): cron entries are grouped by
normalized endpoint key, and when a shared listener's entries carry
*differing* `cron.tool_allowlist` grants the manager strips every cron
grant on that listener with an `error!` (fail closed); identical grants
are the same authority on both sides and stay, with a `warn!`. The
strip is a single pass: an entry stripped for one listener can still,
on another listener it shares with identical-grant entries, borrow a
grant equal to its own configured list — no mission gains authority
beyond its configuration. (The manager also strips the worker-level list of a non-cron
entry whose endpoint shares a cron entry's container. The comparison uses
a normalized endpoint key — loopback spellings folded into one class,
host lowercased, scheme-default port applied, path and query ignored —
so one host:port that path-routes several containers strips all of them
(fails closed). The key names a host:port listener, not the container
itself: a container that is also published on a second host port, or
reached behind a proxy on another port, is not caught; a real host
literally named `loopback` folds into the loopback class and can only
over-strip, which fails closed. Those, and exotic aliases such as
`/etc/hosts` names, remain the operator's responsibility — the rule
stands on its own.) A borrowed
call is recorded in the `job_events` — and counted against the
100-frame budget — of the job whose relay socket was used, not of the
job that issued it.

## Generic shell sandbox network policy (WI#154/155/537)

On Linux the generic shell sandbox (`ic/src/sandbox/`) defaults to
`SANDBOX_NETWORK=proxy-enforced`, in code and in new mt-admin-rendered
multi-tenant envs. It keeps `--network none` and exposes only a per-execution
Unix relay to the public-only allowlist proxy — local Linux runtime and a
Python-3-equipped image are required (the bundled `docker/sandbox.Dockerfile`
image includes the full Python development suite). Other platforms default to
`none` because this relay is unsupported. `none` disables egress, `tunnel`
selects the item-3 overlay sidecar, and `proxy` remains the legacy advisory
mode. mt-admin preserves every operator-set value on re-render.

Rootless podman uses keep-id; rootless docker maps container root onto the
host user; rootful docker maps numeric UIDs and refuses writable workspaces
under a root daemon (never container root). The `--pids-limit` is pinned to
256; the runtime's default seccomp filter is the supported contract. The
cleanup path is the `ContainerCleanupGuard` detached kill/rm plus the
API-independent bounded CLI sweep. See
[`v2.1.2.0_ITEM26_WI179_SANDBOX_HARDENING.md`](history/v2.1.2.0_ITEM26_WI179_SANDBOX_HARDENING.md).

**`/tenant-logs` (WI#287).** The daemon writes a secret-scrubbed copy of its
own log to `<base>/logs/sandbox/daemon.log` (MT: `<tenant root>/state/logs/sandbox/`)
and sandboxed runs see it read-only at `/tenant-logs`. mt-admin renders
`SANDBOX_TENANT_LOGS=info` (INFO and above, whatever the runtime level) and
preserves an operator-set value on re-render; `upgrade-tenant` does not
re-render the env, so existing tenants keep the daemon default, which is also
`info`. `debug` follows the runtime level up to DEBUG (the tool-call lines);
`off` writes no copy and mounts nothing. An invalid value fails every
`lunarwing` command that loads the config. The copy is daemon-owned (`0700`
directory, `0600` file), so it is mounted only where the runtime maps the
sandbox user onto the tenant's uid: docker, podman 5+ (keep-id pinned to
1000), or podman 4.3+ when the tenant uid is 1000. Other podman 4.x tenants
get no mount. The raw `<tenant root>/logs` directory stays protected: it is
neither a valid `workdir` nor visible through a tenant-root mount.

**Git remote grant (WI#816, WI#860, WI#875).** `SANDBOX_GIT_REMOTES=name=url[,name=url...]`
is unset by default. A manifest can opt into the `git-remotes` grant.
For HTTP(S) it requires `proxy-enforced` and narrows that call's proxy to the
selected, already-allowlisted hosts. File remotes are paths inside `/workspace`
and work in any supported manifest mode (`none`, `proxy-enforced`, or
`tunnel`).

`SANDBOX_GIT_WRITE_REMOTES=name[,name...]` grants the `write` operation class
to named remotes from that list; without it every remote stays read-only and
`git push` is refused with `capability_denied` before any credential or
network work. A write name outside `SANDBOX_GIT_REMOTES` is a load error.
Force push is refused in every preflight spelling (`-f`, `--force`,
`--force-with-lease`, `--force-if-includes`, `--mirror`, `-qf`, `+refspec`).
Ref deletion is always refused; there is no switch. Manifest preflight is an
early refusal. For `http://` remotes the per-call proxy is the boundary: it
forwards `git-receive-pack` only to a write-granted remote's own repository,
host and port, refuses a push that deletes a ref (all-zero new id), signed or
compressed push bodies, every method but `GET`, `HEAD`, `POST` and `OPTIONS`,
a `Host` header that is not the request's own host and port, and every
`CONNECT` except to a granted `https://` remote. Non-fast-forward updates, and every
write to an `https://` remote, are left to the forge: read-only deploy keys
for read grants, protected branches (no force push).

`SANDBOX_GIT_CREDENTIALS=remote=ENV_NAME[,remote=ENV_NAME...]` binds a
granted `http://` remote to a daemon environment variable holding the
`Authorization` header value. The name must be a dedicated
`SANDBOX_GIT_TOKEN_*` one (WI#876): any other daemon variable is a load
error, so a binding cannot ship an unrelated secret to that remote. The
per-call proxy resolves it and injects the header host-side, so the credential
never enters the container — not in its environment, files, arguments,
process listings or output, and there is no helper socket to query. The
header goes only to the bound repository's own smart-HTTP endpoints (exact
host, port, path and method), never to another repository or API path on the
same host. Only plain `http://` can be bound
(HTTPS travels in an opaque CONNECT tunnel); an `https://` binding is a load
error. The hop is plain HTTP, so it belongs on a trusted network or an
encrypted overlay. A binding is applied only when its remote
is selected. `none` and `tunnel` carry only `file://` remotes, so a
credential-bound network remote fails closed there.

`SANDBOX_GIT_PRIVATE_REMOTES=name[,name...]` (WI#875) allows a granted
remote whose URL host is a LAN (RFC 1918) or overlay (CGNAT `100.64.0.0/10`,
IPv6 ULA) IP literal, which is how a plain-HTTP remote on the LAN or on
NetBird is deployed (`http://100.64.0.7/org/repo.git`). A host name is a load
error: the allowance trusts no DNS answer. Without it the per-call proxy keeps the
public-only destination check and refuses such a remote. The allowance is
exact: another private address, another port on the granted host, and every
unnamed remote stay refused. Loopback, link-local and the metadata addresses
(`169.254.169.254`, `100.100.100.200`) stay refused even when named, and the
proxy connects to the literal address only. Only the per-call git proxy carries the allowance; the shared tenant
proxy still refuses every non-public destination. A `file://` remote, or a
name outside `SANDBOX_GIT_REMOTES`, is a load error. Capability evidence
records `private_destination: true` per allowed remote.

mt-admin keeps `SANDBOX_GIT_REMOTES`, `SANDBOX_GIT_WRITE_REMOTES`,
`SANDBOX_GIT_CREDENTIALS`, `SANDBOX_GIT_PRIVATE_REMOTES`
and every variable a binding names across `lunarwing.env` re-renders (see
`docs/ops/TENANT-CONFIGURATION.md`).

The grant also refuses in-command `alias.*`, `include.*`, `includeIf.*`,
`remote.*`, `url.*`, `credential.*` and `http.extraheader` configuration,
`git config` calls that write or rename those keys, and `git config edit`.
Literal reads are allowed. The scan recognizes common shell wrappers,
clustered `-c` options and literal Git shell bodies, but does not fully model
expansion, substitutions, evaluated strings or scripts read on stdin. Each
remote is pinned with an empty `remote.<name>.url` first, which clears the URL
list while the command retains the host's `GIT_CONFIG_*` entries. If those
entries are discarded (for example, by clearing the environment), the pin no
longer applies.
Calls without a manifest keep their existing Git and egress behavior. See the
[manifest guide](../guides/SANDBOX_CAPABILITY_MANIFEST.md#git-remotes-wi816-wi860)
for the boundaries. Worker egress allowlists, credential grants, and inbound
policy are unchanged.

## Worker exposure policy (WI#357)

**LunarWing owns every public exposure path** through `ic/src/tunnel/`
(providers `none` (default) / `netbird` / `custom`; `TUNNEL_URL` or
`TUNNEL_PROVIDER`). **External workers must never self-expose**: no tunnels,
relays, pairing links, or public listeners of their own, and no publishing
session content to third-party share services. A worker that needs a public
path routes it through the daemon's tunnel. The only legitimate instruction
channel into a worker is the daemon's job dispatch → the in-container bridge
→ the worker's agent API on loopback.

This policy originally held the opencode2 lane at **v2.0.24**: v2.0.26
bundles OpenTunnel remote access (`packages/cli/src/services/remote-tunnel.ts`,
`@opentunnel/client` → hosted relay `opentunnel.xyz`, no self-host option,
anonymous device identity in the agent-writable `$XDG_DATA_HOME/opentunnel`),
plus `opencode service set remote true` and `opencode pair` surfaces. !1490
(v2.0.26 bump) was closed. **WI#427 (2026-10-17) records the maintainer's
completed analysis and approval to cross that boundary at v2.0.32**, through
the existing compile-out, wrapper, config and image assertions. See the
v2.0.32 bump entry below for the source review and verification status; the
lane now pins **v2.7.0** (2026-12-31, WI#1312). See the v2.7.0 entry for
the updated exposure controls and outstanding image verification.

**Gate record for !1490 (run-79 EI-2):** the in-image layers below (ruleset,
wrapper, config pins, compile-out) are **naive-use guards, not a boundary**
— all of them miss whitespace/quote-obfuscated command text, the real
binary stays directly executable by the agent uid, and with egress open a
compromised agent can fetch an upstream opencode (tunnel included) or run
`@opentunnel/client` under bun against the loopback server, whatever the
pin. **Only control 1 (the egress allowlist) holds against a compromised
agent**. The maintainer-approved WI#427 bump deliberately crosses on
compile-out plus config alone; it does not turn the in-image guards into
an egress boundary. The mt-admin egress implementation is in-tree across the
worker lanes; the cold rootless first-start follow-up is WI#504, with
fresh-tenant acceptance and operator rollout still tracked separately.

Enforced controls (opencode2 lane unless noted):

1. **Egress allowlist (WI#424, 2.1.7.0; mt-admin implementation):** per-tenant
   rootless/host firewall chains limit workers to the configured LLM endpoint
   and operator allowlist. This remains the only control that also covers
   future phone-home features and `webfetch`/shell exfiltration, and the only
   one that holds against a compromised agent (see the gate record above).

   The allowlist is derived, never guessed: `worker_egress_target_records`
   reads `LLM_BASE_URL`, the three worker `*_BASE_URL` overrides and
   `PEBBLE_BASE_URL` from `lunarwing.env`, plus the pebble lane's own
   `PEBBLE_BASE_URL`/`NANOGPT_BASE_URL` from `pebble.env` (WI#506). A target
   the host cannot resolve is silently omitted from the ruleset, so the
   pebble lane refuses to start when its model backend is undeclared, malformed
   or unresolvable (`worker_egress_require_pebble_backend`) and names the exact
   remediation instead of letting every dispatched job fail with an opaque
   connect error. This is a status-4 lane-local refusal (WI#552), so other
   selected workers still start; see “Shared startup isolation” below.
   `worker-egress <tenant>` prints the derived targets under `allowlist targets:`;
   see `docs/ops/PEBBLE-WORKER.md` for the pebble backend pin.

   **Rootless Podman first-start keeper (WI#504):** when no worker container is
   running, mt-admin creates `lw-egress-keeper-<tenant>` on that tenant's
   `lw-egress-<tenant>` network before applying the filter. Where the tenant's
   local Podman store holds a `localhost/podman-pause:<tag>` image, creation is
   pinned to that exact reference via `--infra-image`, so creation and
   validation agree by construction; on hosts with no local pause image
   (Podman 6.x's image-less native pause, or a 5.x host that has not prebuilt
   one) no pin is passed and the native-pause shape check remains the gate.
   The reference is never invented — a pinned `--infra-image` always names an
   image the store already holds, and the `LUNARWING_WORKER_EGRESS_INFRA_IMAGE`
   override is refused unless it is a `localhost/podman-pause:<tag>` reference
   present locally (WI#516). The derived reference prefers the pause tag built
   by the running Podman client and falls back to the newest local
   `localhost/podman-pause:<tag>` when no tag matches (e.g. after a Podman
   upgrade leaves the previous version's image behind). The root-owned guard
   verifies the keeper's ownership label, single infra-container shape, local
   `localhost/podman-pause:<tag>` image and exclusive network attachment, then
   loads the rules and reads both reject chains in one
   `podman unshare --rootless-netns` session. `--verify` never creates a keeper
   or loads rules; the imperative post-start and the OpenRC/Quadlet paths use
   the same guard. Any infra image that is not a local pause reference with an
   explicit non-empty tag — including the malformed tag-stripped spelling
   `localhost/podman-pause:` — is refused and its keeper pod is
   removed. Keep Podman's `infra_image` at its local default; the host must
   have `catatonit` installed so Podman can build/use its local pause image.
   This prerequisite applies on OpenRC/Gentoo as well as systemd hosts.
   `stop-tenant` releases the keeper only after worker quiescence; cleanup
   failure is a warning, not a reason to report a healthy stop as failed.
2. **No self-exposure commands (naive-use guard).** The bridge session
   ruleset (`opencode2.4lunarwing/scripts/opencode_task_executor.ts`,
   `sessionPermissions()`) denies `shell` on `*opencode service *`,
   `*opencode pair *`, `*opencode serve *` — after the allow-all rule,
   because upstream evaluates with findLast. The lane config
   (`config/opencode2.json` `permissions`) carries the same denies for
   cli/acp sessions the bridge did not create. And
   `scripts/opencode-exposure-guard.sh` is installed as
   `/usr/local/bin/opencode` (real binary at `/usr/local/lib/opencode2/opencode`),
   scanning **every argv token**: `service`/`pair` subcommands, the
   `--service` flag, and every `--hostname` occurrence (loopback only).
   At v2.7.0 the wrapper replaces the caller's `OPENCODE_FLAGS` with the
   twelve negatives listed in the WI#1312 entry. They override individual
   flags and `experimental.all_flags` in the server base and workspace
   configurations. The assert rejects a negative absent from the reviewed
   registry. The build compiles out MCP skills, configured identities and
   LiteLLM sign-in after upstream removed their flags. For MCP events the
   compile-out rewrites the sole event-enabled MCP connection to `events: false`
   and anchors the client's declaration, handlers and stream gate. `automations`
   is a plain config key at this pin; managed `/etc/opencode/opencode.json`
   carries `automations: false`, which outranks project and task documents.
   Children the real binary spawns inherit the flag value,
   with one exception: a managed service started from a `service.json` that
   carries its own `env` map gets that map laid over the environment. The
   wrapper's refusal of `opencode service …` and the boot-time reset of that
   file, both described next, are the controls for that path.
   Server-backed commands such as `run` and `session list` can spawn the real
   binary directly via `Service.ensure`, bypassing the wrapper. At each boot
   the entrypoint removes whatever sits at
   `${OPENCODE_CONFIG_DIR:-${XDG_CONFIG_HOME:-$HOME/.config}/opencode}/service.json`
   (upstream's resolution order, run-90 FB-6/FB-7) and writes
   `{"disabled": true}` there, so those commands default to private,
   command-scoped servers instead of a shared service. The removal also
   defeats an agent-planted FIFO/directory/symlink at the reset path, which
   would otherwise hang the boot, crash it, or redirect the write. This reset
   discards prior service settings; the bridge's explicit foreground
   `serve` still uses its loopback hostname and per-boot password. These layers
   are naive-use guards: the agent can rewrite its live service config or
   invoke the real binary directly.
3. **Session sharing pinned off; auto-update silenced.** `"share": "disabled"` in both
   `opencode2.4lunarwing/config/opencode2.json` and
   `opencode4lunarwing/config/opencode.json` (v1's `ConfigV1.Info` still
   declares `share` at v1.19.6), plus `"update": "disable"` in the v2 lane config so an upstream
   default flip cannot re-enable publication. **The `update` pin does not
   reach the updater** (run-158 KG-3 / !1699 JE-3): the updater's
   `readPolicy()` reads only the global config dir, never `OPENCODE_CONFIG`.
   `OPENCODE_DISABLE_AUTOUPDATE=1` in the image env is the switch the updater
   actually honours — it silences the background check — and the wrapper
   refuses the manual `upgrade`/`update` command (KG-1/JE-2), so neither the
   background nor the naive-use manual self-update path replaces the pinned
   binary with an upstream build. The config tree and boot files
   (`entrypoint.sh`, `health_server.py`, `agent_comm_protocol.json`) are
   root-owned and read-only in the image, including deployments that restart
   the same container filesystem. The entrypoint re-derives the default
   runtime config from the baked source at every boot. An override copy gets
   owner-write permission before the config writers run; the baked source
   stays read-only. Live runtime/project configs and operator-selected
   `OPENCODE_CONFIG` remain untrusted and mutable. WI#529: that copy
   permission is owned by `entrypoint-task-setup.sh`'s
   `materialize_config_copy`/`ensure_config_rewritable` helpers, which every
   config writer calls — see "Baked-config rewrite contract" above.
4. **CI guards.** `.gitlab/scripts/check-worker-exposure-policy.sh` (job
   `worker-exposure-policy-guard`) checks source/config pins, the every-token
   wrapper, compile-out tests, non-root boot configuration, and bridge ruleset
   ordering without git. Dockerfile wiring is owned by the required
   `worker-buildkit-parser-policy-guard` job (WI#425): the bash grammar is
   retired, and `.gitlab/go/dockerfile-parse` applies the policy to BuildKit
   v0.34.1's own instruction tree (the module declares Go 1.26.8). The parser
   requires the compile-out COPY and RUN before the native build in
   `AS builder`, the wrapper/binary scan, root-owned read-only
   `scripts/`+`config/` and boot files, and the wrapper anchor ARG immediately
   above the final `--image-filesystem` assertion in the same stage. The final
   stage's last USER must be `10003:10003`; after the assertion only `EXPOSE`,
   `HEALTHCHECK`, `USER`, `ENTRYPOINT`, `CMD`, `LABEL` and `STOPSIGNAL` are
   allowed. Parser directives and heredocs are refused, and BuildKit's
   structured ENV parser rejects expanded, quoted, legacy, or protected keys
   while literal keys may retain quoted/expanded values. The
   FQ-3/GD-1/GJ-1/GJ-2/GW-2/GX-1/GZ-1/HD-1 divergence shapes have direct
   policy fixtures alongside the broader Python fixture suite. The CI job uses
   a digest-pinned Go 1.26.10 image with `GOTOOLCHAIN=local`,
   `GOFLAGS=-mod=readonly`, and checksum-verified modules; it runs `gofmt`,
   the Go policy tests, and the real Dockerfile check. `ci-config` installs
   the same pinned Go through `.gitlab/scripts/fetch-go-toolchain.py`, so the
   Python parser fixtures execute instead of skipping on its Python-only
   image. WI#1183: in `.gitlab/tests/test_worker_exposure_policy.py` the
   Dockerfile-only mutation cases now invoke that prebuilt parser directly
   (`run_parser`) instead of paying the whole shell guard first — they mutate
   nothing but the lane Dockerfile, so the guard's own lane suites cannot
   change their verdict. The real-tree, fixture, no-Git, source/config,
   executor, nested-failure/timeout and shell-before-parser cases keep the
   combined `run_guard` path, `GuardDirectParserCoverageTests` gates that
   boundary, and a missing Go toolchain fails those cases instead of skipping.
   OpenCode 2 promotion hard-needs both this parser job and the
   out-of-band verifier. Out-of-band image verification remains the separate
   control-5 backstop below, not a parser substitute.
5. **Build-time assertion.** The opencode2 Dockerfile runs
   `scripts/exposure_policy_assert.py --binary …`: the image fails to build
   if the config lacks the pins, the entrypoint touches service mode or
   `--service`, `OPENCODE_BIN` bypasses the wrapper, the wrapper regressed
   to a first-token dispatch, the binary contains OpenTunnel client
   markers. A final `--image-filesystem` assertion checks actual ownership
   and modes of the boot files and `scripts/`+`config/` after all image steps;
   the image fails if they are not root-owned read-only or `/app` permits
   non-root replacement of its children. Run-103 GD-2: the v2
   `--image-filesystem` path additionally verifies the *installed wrapper*:
   `/usr/local/bin/opencode` must be a regular non-symlink, root-owned file
   with no group/other write bit and all three execute bits (WI#425 GX-3),
   byte-identical to `scripts/opencode-exposure-guard.sh`; `OPENCODE_BIN`
   may not retarget it, and `shutil.which("opencode")` must resolve to it
   (no earlier `PATH` dir shadows it). The real binary at
   `/usr/local/lib/opencode2/opencode` is re-scanned for tunnel markers and
   must itself be root-owned and non-group/other-writable; every parent of
   both paths is checked through, but never above, the trusted root (GX-2).
   These checks detect accidental drift after the wrapper-install scan,
   provided the checker and its environment remain intact — pinned by unit
   tests with injected paths, since the image build itself is a
   protected-pipeline gate. Run-106 GJ-3 hardens the
   same check: `LUNARWING_REAL_OPENCODE` may not retarget the wrapper at
   build time (only the default binary path passes, and any other value is
   also marker-scanned), a non-executable wrapper is refused with its own
   reason instead of the misleading "shadows" text, and the installed
   digest must match the `LUNARWING_WRAPPER_SHA256` build-arg anchor — the
   byte-identity source ships inside the image, so a root `RUN` could
   rewrite both files identically; the anchor is computed from the checkout
   by `build-worker-image.sh` and mt-admin's `build_opencode2_worker`, and
   a missing or mismatched anchor fails the build fail-closed. The anchor is
   **not unforgeable**: an adversarial Dockerfile edit can still defeat the
   check by replacing its environment or the checker itself (run-109 GW-3).
   The CI guard's ENV/SHELL refusals are an additional drift check.
   **WI#425 out-of-band verification (was the WI#357 follow-up, run-109
   GW-3):** the opencode2 candidate exports its final filesystem through a
   second BuildKit `--output type=tar`, preserving uid/gid/mode headers that
   a local directory export rewrites. The required
   `worker-opencode2-exposure-verify` job safely materializes only regular
   files, checks those tar headers with the checkout's
   `exposure_policy_assert.py --image-root`, compares checkout-owned `/app`
   files byte for byte, and refuses unexpected source-tree entries. BuildKit
   omits the `/` header, so only that root is a structural trust boundary;
   every emitted entry uses its tar-header metadata. Its
   shared `image_config_policy.py` allowlist covers the complete `Env`
   (including PATH order and loader variables), `Entrypoint`, `Cmd`, `User`,
   `WorkingDir`, `Healthcheck`, `ExposedPorts`, and `StopSignal`; `OnBuild`,
   `Volumes`, and `Shell` must be empty. Promotion hard-needs the
   non-optional job and the BuildKit parser guard. The Dockerfile strips
   setuid/setgid and write bits throughout `/app/node_modules` after every
   dependency `COPY` and before the wrapper anchor; the parser requires that
   ordering so `cp -a` cannot carry privileged source-directory modes into
   the published image. The final in-build `--image-filesystem` assertion
   recursively requires every dependency entry to be a root-owned regular
   file or directory with no setuid/setgid or group/other write bits, so a
   later `RUN` that restores those modes fails at the source (run-236 PL-2).
   The out-of-band assertion reads the same dependency metadata directly from
   the tar headers without extracting the dependency tree.
   In mt-admin, `build_opencode2_worker` uses a per-build candidate tag and
   `--iidfile`, then `create --pull=never`, `export`, and full `image inspect`
   feed the same tar/config verifier by immutable image ID. Docker's
   `Config.Healthcheck` and Podman's top-level `Healthcheck` normalize to the
   same policy; neither runtime can silently drop that field. The verifier
   and checkout-owned reference files enter a root-owned snapshot only after
   every source parent resolves beneath the canonical checkout; final links
   and special files are refused. The snapshot Python runs as `nobody` via
   `setpriv --clear-groups --no-new-privs`, `python3 -I`, and an empty
   environment. The exported tar and inspect JSON stay under `/var/tmp` in a
   `0700` `nobody`-owned input directory with `0600` files, and extraction
   uses a separate `0700` work directory. Cleanup is trapped, and only the
   verified ID is tagged `:latest`.
   The mt-admin trust boundary is deliberately narrow: only the wrapper has a
   build-time digest anchor; the other reference and verifier bytes are a
   verify-time snapshot of the live checkout. A hostile tenant can change
   both its checkout and the image that mt-admin builds as root from it, so
   this is a drift/naive-use check, not a tenant-to-host security boundary.
   **WI#1140 revision floor:** the out-of-band verifier itself only exists
   from `v2.1.7.0`, while the opencode2 lane directory exists from
   `v2.1.2.0`. `_archive_worker_source` therefore probes both optional
   `.gitlab/scripts` paths at the tenant revision and archives only the ones
   that revision has, so a tenant in `v2.1.2.0`–`v2.1.6.0` no longer dies at
   `git archive` (rc=128) with a message blaming the operator checkout. Such
   a revision has no verifier to run, so `build_opencode2_worker` skips the
   out-of-band check and prints a WARNING that an unverified image is being
   promoted; upgrade the tenant to `v2.1.7.0` or newer and rebuild to get the
   check back. Revisions at `v2.1.7.0` and later are unaffected.
   Note the `PATH` resolution is a *build-time* property:
   at runtime the agent-owned `~/.cargo/bin` and `~/go/bin` (five PATH
   entries — the four toolchain dirs plus `/usr/local/sbin` — precede
   `/usr/local/bin`), so a runtime `PATH` `opencode` need not hit the
   wrapper; the entrypoint is unaffected (absolute `OPENCODE_BIN`) and the
   wrapper remains a naive-use guard.
6. **Runtime smoke (WI#424 control 6, WI#511 namespace scope):**
   `opencode2.4lunarwing/scripts/runtime_smoke_entrypoint.sh` starts the real
   entrypoint, serve and bridge during the candidate build, waits for their
   loopback readiness probes, and runs `runtime_smoke.py --profile container`
   as the image runtime uid. It checks service configuration, tunnel identity
   directories, all visible listener rows, sharing, the effective LLM baseURL
   and the wrapper refusal.
   **Role-scoped identity probe (WI#1339):** the tunnel identity check reads
   only the home the running role owns (`/home/opencode2` for the task uid,
   `/home/opencode2-bridge` for the bridge uid) plus the XDG locations that
   role's own environment names. The split roles have separate homes on
   separate filesystems, so one role's answer is never evidence about the
   other, and the bridge uid cannot read the task's 0700 home. Both profiles
   use `os.stat` in the worker. A missing path component or a non-directory
   ancestor establishes absence for that candidate. Permission errors, failed
   remote commands and unexpected replies make the check `INCONCLUSIVE` and
   keep the exit status nonzero. A detected identity takes precedence over
   any unreadable candidate and produces `FAIL`.
   The text summary names the role (`runtime-smoke[bridge]: …`); JSON reports
   it in the top-level `role` field. `--role` changes only the label. The
   effective uid determines which homes to check. `mt-admin worker-smoke`
   runs both roles, reports each separately and exits nonzero if either fails.
   `ic/scripts/tests/test-mt-admin-worker-smoke.sh` pins the mt-admin half;
   `runtime_smoke_test.py` pins the suite half, including the
   task-pass/bridge-inconclusive shape.
   The Dockerfile must use exactly
   `RUN --network=none bash /app/scripts/runtime_smoke_entrypoint.sh`: only
   loopback is needed, and this keeps host listeners out of the check even
   when mt-admin builds with `--network=host`. The blocking BuildKit-parser
   policy requires exactly one such RUN in the final assertion stage, after
   dependency-mode normalization and before the wrapper anchor. Missing,
   host/default-network, duplicate and misplaced smoke steps fail that gate.
   `mt-admin worker-smoke <tenant>` runs the same suite inside live workers;
   `--profile remote` drives it from the host. Control 9 remains the separate
   host-side listener audit. These are naive-use checks, not a substitute for
   the egress boundary. A passing parser-only namespace probe is not acceptance
   of the real entrypoint smoke or of a full affected-host `build-tenant`; the
   acceptance run is recorded below.
   **Affected-host acceptance (WI#511, 2026-11-01):**
   `mt-admin build-opencode2-worker --no-cache` on a Gentoo 2.18 / OpenRC
   0.63.3 host (Podman 5.8.2, above the 4.5 floor) built the
   candidate through `podman build --network=host` and step 38/48
   (`RUN --network=none bash /app/scripts/runtime_smoke_entrypoint.sh`)
   printed `runtime-smoke: 5/5 checks passed` — 3 listeners, only health/WS
   8443 and 19090 non-loopback — before the out-of-band verify and the
   `:latest` tag. The build's own step-34 self-tests include
   `runtime_smoke_test.py`. On the same host and build shape a plain `RUN`
   read the host netns (105 TCP + 3 TCP6 rows) while `RUN --network=none`
   read a private netns (0 rows) with loopback still bindable and
   connectable, which is the premise this step relies on.
7. **Bump checklist (REQUIRED for every worker version bump).** The bump
   entry in this file must record the upstream features that add network
   exposure or outbound publication — tunnels, pairing, sharing, remote MCP,
   auto-update, and remote steering or event channels — with the decision
   for each, not only the bridge call surface. Include hosted
   instruction/skill inputs such as the OpenCode Console Library: review both
   saved and environment credentials plus egress, not only optional
   event-watch flags (see WI#665 below). On every opencode2 bump, also re-run
   `scripts/console_policy_eval.py` against the candidate image: the shipped
   managed policy depends on upstream's managed-config discovery
   (`packages/core/src/config/discovery.ts`), on managed policies loading and
   evaluating first (`packages/core/src/config.ts`), and on the plugin honouring
   `integration.use` for what it supplies
   (`packages/core/src/plugin/provider/opencode.ts`). Read the upstream diff under
   `packages/core/src` as well as `packages/{cli,server,schema}/src`: the
   v2.2.7 Console event watches live there and the first pass of that bump
   missed them. **Well-known remote config (adjacent to WI#665, no control
   here):** upstream also merges remote config from every registered
   "well-known" origin (`packages/core/src/wellknown.ts`,
   `packages/core/src/config.ts:206-258,260-300` at the v2.4.4 pin, the same
   path at v2.5.1); its
   `integration.use` resource is the origin's URL, which the managed policy's
   `opencode*` pattern does not match. It takes an origin registered in the
   worker's state with a key credential saved for it, and egress to that
   origin, so on every bump re-read that path and record whether anything
   now registers an origin without the operator.
   **WI#750 / AEU-4 wrapper check (2026-11-17, updated in WI#750 and
   WI#754):** the committed exposure wrapper refuses `opencode auth login
   <http(s) target>` with exit 77, because that command registers a
   well-known remote-config origin in the worker's own state (upstream
   `WellKnown.add`); only an `http:` or `https:` target does so. The scan
   tracks `auth` -> `login` across interleaved global flags and refuses any
   token after `login` that starts with an http(s) scheme, case-insensitively,
   once control characters and spaces are skipped. That is at least as wide
   as what makes upstream's `URL.canParse` true (leading and trailing C0
   controls and space trimmed, tab, line feed and carriage return dropped
   anywhere), so a leading space, tab or other control character, and a
   tab/LF/CR inside the scheme, are refused as well as the bare form
   (WI#754). The check uses shell built-ins only: no program is looked up
   through `PATH`, so a missing or replaced `tr` or `sed` cannot switch it
   off. `auth list`, `auth logout` and `auth login <integration-id|name>`
   still reach the real binary. The refusal and the skipping are required
   fragments in `scripts/exposure_policy_assert.py` and are covered by its
   wrapper tests, one of which runs the wrapper with an empty directory as
   `PATH`.
   This is still a naive-use guard, not a
   well-known-config control: the same registration through the server's
   `experimental.integration.wellknown.add` API does not pass through the
   wrapper, and the managed `integration.use` wildcard allow also permits
   non-Console origins. Do not treat the Console deny as covering this
   adjacent remote-config path; its remaining boundary is the tenant egress
   allowlist, and an origin the worker cannot reach supplies nothing (it
   also needs a saved key credential). Re-check on each bump.
   **kimi version-to-commit tie (WI#1190, REQUIRED on every kimi bump).**
   The kimi lane installs an npm tarball through `npm ci` against
   `kimi-cli/package-lock.json`, so its commit pin `KIMI_SOURCE_REF` is
   provenance metadata rather than an install path — unlike opencode and
   pebble, where the commit *is* the install path (`git fetch … ${OPENCODE_REF}`
   / `${PEBBLE_REF}`) and the shape check is enough. `KIMI_CODE_VERSION`,
   `KIMI_SOURCE_REF` and the lockfile must therefore move together with a
   committed record that binds them:

   1. Resolve the upstream commit for the new version. The npm SLSA provenance
      statement is the authoritative source:
      `curl -fsS 'https://registry.npmjs.org/-/npm/v1/attestations/@moonshot-ai%2fkimi-code@<version>'`
      and select the `attestations[]` entry whose `predicateType` is
      `https://slsa.dev/provenance/v1`. Base64-decode `bundle.dsseEnvelope.payload`
      as JSON. For the `MoonshotAI/kimi-code` repository dependency, read
      `predicate.buildDefinition.resolvedDependencies[].digest.gitCommit`.
      Compare the matching tarball's `subject[].digest.sha512` (hex) with
      the SHA-512 of the downloaded bytes and the base64-decoded digest
      after `sha512-` in registry `dist.integrity`. Stop on disagreement.
      Cross-check the commit against the peeled upstream tag
      (`git ls-remote --tags` on `MoonshotAI/kimi-code`, then peel the tag
      object). Record in the bump entry which sources agreed.
   2. Add a `releases.<version>` entry to `kimicode4lunarwing/kimi-cli/source-ref.json`
      carrying `source_ref` (the commit), `tarball` (the registry `dist.tarball`)
      and `integrity` (the registry `dist.integrity`). The file is committed
      in the canonical pretty layout (`json.dumps(indent=1, ensure_ascii=False)`,
      key order kept, one trailing newline), so write it with
      `python3 -c 'import json,sys; print(json.dumps(json.load(sys.stdin), indent=1, ensure_ascii=False))'`
      rather than by hand.
   3. Move `KIMI_CODE_VERSION` and `KIMI_SOURCE_REF` together in
      `kimicode4lunarwing/Dockerfile` (the global ARG default) and in the kimi
      block of `.gitlab/scripts/build-worker-image.sh` (`source_ref` and
      `build_args`), and update `kimi-cli/package.json` and
      `kimi-cli/package-lock.json` in the same commit. Add the two
      `kimi-cli/source-ref.json` and `kimi-cli/verify-source-ref.mjs` rows to
      the worker-inputs manifest only if they are missing — they are build
      inputs and must hash into `worker-inputs.sha256`.
   4. Do **not** edit the stage re-declarations (`ARG KIMI_SOURCE_REF` in the
      builder and runtime stages) or the image label
      `org.opencontainers.image.kimi-source-ref="${KIMI_SOURCE_REF}"` to make a
      check pass: a stage default would override the reviewed global pin, and
      dropping the re-declaration makes the pin inert again (a global ARG is
      invisible to a stage that does not re-declare it).

   Three gates now fail a mismatched pair, all of them offline:
   `.gitlab/scripts/validate_config.py` (`kimi_source_ref_map_errors`,
   `kimi_source_ref_stage_errors`, `kimi_source_ref_label_errors`,
   `kimi_source_ref_gate_errors`) refuses a version with no reviewed entry, a
   pin that disagrees with the reviewed commit, a lockfile installed entry
   whose version, tarball or integrity differs from the reviewed one, an ARG
   that is not re-declared and read in both stages, a missing label and a
   missing gate; the in-image `kimi-cli/verify-source-ref.mjs` enforces the
   same pair during both installs of the image build; and
   `ic/scripts/tests/test-mt-admin-kimi.sh` asserts the contract at the shell
   level. A clean-rebuild digest match does **not** detect a consistently wrong
   pin — re-resolve the commit against the published tarball on every bump.
   **kimi task-settable `KIMI_CODE_*` and new listeners (WI#833):** the
   executor drops every task-supplied `KIMI_CODE_*` value that is not on
   `TASK_SETTABLE_KIMI_CODE_ENV` (`scripts/kimi_task_executor.ts`), and the
   guard hook denies `kimi server`/`kimi web`/`kimi rc`/`kimi remote`/`kimi
   vis` plus a closed listener verb
   list (`python -m http.server`, `nc`/`ncat`/`netcat -l`, `socat
   TCP-LISTEN`, `busybox httpd`, `php -S`, `ruby -run -e httpd`). On every
   kimi bump, re-read the new dist's `KIMI_CODE_*` names and every new
   subcommand: record, for each, whether a task may set it or whether it
   opens a listener, and either add it to the deny/allowlist with a test or
   say why the lane cannot take it. Unknown `KIMI_CODE_*` names are blocked
   from task input by default; new listener commands are not covered until
   the hook recognizes them. Since WI#846 the listener rule reads a `find
   -exec`/`-execdir`/`-ok`/`-okdir` body as the command bash runs, the same
   as an `xargs` body (WI#826 already read both for deletion). Since WI#858
   the rule is a property of the words, not a closed launcher list: a `kimi`
   word followed by a service subcommand, or a listener verb with its
   listener options, is denied at any word position outside quotes, so a
   launcher the hook has never heard of (`taskset`, `chrt`, `flock`, `watch`,
   `script -c`, `fd -x`, `parallel`, `eval`, …) cannot hide one. The rule
   reads `eval` bodies, `$(…)`/backtick bodies and process substitutions
   `<(…)`/`>(…)`. It skips empty unquoted brace alternatives, recognizes
   literal unquoted IFS separators, and keeps quotes in comments or
   heredoc data from hiding later commands. Since WI#868 a brace group is
   expanded on its own unquoted `{`, `,` and `}`, as bash does, so a quoted
   alternative does not suppress it: `{kimi,"server"}`, `{"kimi",server}`,
   `{kimi,'server'}` and `{kimi,$'server'}` deny like `{kimi,server}`,
   while a quoted group (`echo "{kimi,server}"`) or a quoted comma stays
   literal. Heredoc text is still checked conservatively because it can be
   shell input. Quotes in ordinary
   arguments and a `kimi -p` prompt value stay data, and the accepted cost
   is a refusal of a command that only mentions the words unquoted
   (`echo kimi server`). Because the property asks at every word, the option
   walk is a forward-only table and 16 KB of `kimi -x` stays inside the 2 s
   deadline (WI#824). Runtime-computed command words are outside this text
   check; the container and tenant egress allowlist remain the boundary.
   **Feature flags and MCP events (WI#947; WI#984; WI#1159; WI#1312):** the
   wrapper pins twelve flags off at v2.7.0. Upstream silently ignores an
   unknown `OPENCODE_FLAGS` entry and can ship a feature by deleting
   its flag. `exposure_policy_assert.py` therefore rejects a negative absent
   from its reviewed registry. The builder independently parses the real
   registry and requires exact equality with `REVIEWED_FLAGS` (22 keys at
   v2.7.0), verifies whole-file digests of
   `packages/schema/src/config/flag.ts`, `packages/core/src/flag.ts` and
   `packages/core/src/flag/resolve.ts`, refuses the removed `aliases` export
   and resolver fallback, and requires the two-statement Console watch gate.
   At v2.7.0 `OpencodeWatches` occurs in three scanned source files and the
   literal `Flag.Overrides` in one (the server machine handler reads the
   ambient override reference; it does not provide one). Any change fails the
   build.
   `mcp_events` is gone at this pin and negotiation became unconditional, so a
   negative is not a control. The same compile-out requires the sole
   event-enabled production connect block in `packages/core/src/mcp/connection.ts`
   and the declaration, notification-handler and exposed-stream gates in
   `packages/core/src/mcp/client.ts`, then changes `events: true` to
   `events: false`. A second event-enabled call or any anchor drift fails
   before the tunnel stub is written. `automations` is also no longer a flag:
   managed config must carry exactly `automations: false` beside the reviewed
   policies, and the built-image evaluator must observe that value outranking
   a project's `automations: true`. On EVERY bump, re-read each new or removed
   flag and record what it enables and the lane's decision; re-check the watch
   gate, artifact `requireEnabled` operations, all `OPENCODE_FLAGS` readers and
   anything that resolves above the variable. Then update both registry copies,
   the digests and the anchors together. Do not edit an anchor to make it pass
   without that review. For opencode2 bumps past v2.0.24 the
   compile-out guard (8) plus these guards cover the *shipped binary*;
   against a compromised agent only control 1 makes the crossing safe (see
   the gate record above).
   **Photon-node repair retirement:** when a new OpenCode pin carries the
   `61845b0` whitespace repair in content (a backport; the tag need not
   contain the commit), `fix_photon_patch_context.py` deliberately fails with
   "already carries the fixed whitespace". For each affected lane, remove
   both `scripts/fix_photon_patch_context{,_test}.py` files, the Dockerfile's
   fixer COPY/RUN before `bun install`, its self-test invocation, and the two
   corresponding `input_files` entries in `.gitlab/scripts/build-worker-image.sh`
   in the same bump commit. Do not bypass the guard or downgrade Bun. Run the
   manifest/CI checks, then require protected candidate == clean-rebuild digests,
   both OpenCode scans and `worker-opencode2-exposure-verify` before claiming
   acceptance; getting past install can still expose WI#510-class binary/layer
   nondeterminism. Items 28 and 95 stay unchecked until that evidence exists.
   **WI#369 typecheck compiler:** the gate runs whatever `@typescript/native`
   the upstream lock pins. Check its version on every bump: v2.2.5 moved it
   from `npm:typescript@7.0.2` to a `7.1.0-beta`, and v2.2.6 through v2.4.2 retain
   that version (binary `bin/tsc`); a beta compiler in a build gate is acceptable only while it is
   upstream's own pinned devDependency, resolved through the committed lock,
   and still exposes `tsc` at `bin/tsc`.
   Record the version and the binary path in the bump entry.
8. **Compile the tunnel out.** `scripts/compile_out_remote_tunnel.py` runs
   in the builder stage: the historical v2.0.24 path verifies there is no
   tunnel surface; at the current v2.7.0 pin it replaces `remote-tunnel.ts`
   with a fail-closed stub (re-verified against the real v2.7.0 tree:
   importers still use exactly
   `run`/`ensure`/`hostname`). Drift detection scans
   `packages/{cli,server,schema,core}/src` (`*.ts` and `*.tsx`), matches
   any quoted `@opentunnel/*` specifier (static, dynamic `import()`,
   `require`), and collects `@opentunnel` deps from every
   `packages/*/package.json`; if upstream moves/renames the module or
   extends its surface, the build fails instead of silently shipping the
   tunnel. The runtime-stage binary marker scan is the backstop beyond
   even that.
9. **Live listener audit.** `mt-admin worker-listeners <tenant>` lists
   listening sockets inside each running worker container, read **host-side
   from `/proc/<container pid>/net/{tcp,tcp6,udp,udp6}`** (running `cat`
   inside the untrusted container would let a root-in-container agent forge
   the audit), TCP LISTEN (0A) and UDP UNCONN (07) alike. It fails on any
   non-loopback bind beyond bridge-WS + health — and the expected-port
   exemption is TCP LISTEN only: those are the ports mt-admin publishes, so a
   UDP bind on 8443 or the WS port is unpublished and still a finding, with
   the protocol labelled on every reported line (run-90 FC-2). It fails on
   any published mapping
   off host loopback — an empty/missing `HostIp` counts as all-interfaces
   (Docker's shape; podman reports `0.0.0.0`) — and an inspect failure is a
   finding, never a silent skip. Absence requires a failed inspect with a
   Docker/Podman missing-object/container diagnostic naming that exact
   container; account/runtime-directory errors are findings. Warning lines
   before a valid state line are tolerated, and a failed PortBindings inspect
   is also a finding. Since WI#994 it also prints each **published host
   mapping** and positively confirms the bind: a published WSS port with no
   TCP listener in the container is reported as
   `MISSING: published port <n> has no TCP listener in the container`, and a
   published port bound to the container's loopback only (unreachable through
   the host forwarder, which dials the container address) as
   `UNREACHABLE: ...`. Before that, "clean" meant only "no unexpected
   listeners", so a lane that never bound its published port audited clean.
   Re-run against the `scootaloo` tenant on
   2026-10-13 (rootless podman, after the run-79 EI-6 hardening):
   **clean** — all four lanes showed exactly the expected bridge-WS + 8443
   binds, all mappings host-loopback only.

10. **Lane readiness and first-failure evidence (WI#882).** A running worker
    container is not a ready worker, and a published port that accepts a
    connection is not one either. WI#882 reports two configured lanes that the
    daemon's probe could not reach after an upgrade; the host was not
    inspected, so the lanes' container states are not known (see
    `WI882_KAGEHO_WORKER_READINESS.md`). Before that item `status` printed
    "running" from `.State.Running` alone, and the only host-side listener
    audit was the exposure scan above. `mt-admin status <tenant>` now prints
    a verdict beside each running lane's published WSS port:

    - `listening` — the port accepted a loopback connection and kept it open
      for a second (or answered). Something behind the published port holds
      connections. It does not show that the bridge completes the handshake
      or that a job can connect; the daemon's own probe, a full WebSocket
      handshake whose result is in the daemon log, is the stronger check.
    - `dead (no listener on 127.0.0.1)` — the connection was refused. On a
      rootless host that means no forwarder holds the port: the container is
      not running, or it publishes another port than the registry names.
    - `dead (accepted on 127.0.0.1 and dropped at once, ...)` — the forwarder
      of a running container accepted and nothing inside listens. Rootless
      podman's forwarder accepts for as long as the container runs, so a
      plain connect cannot tell this case from a healthy lane; the probe
      therefore waits for the connection to stay open.
    - `unknown (no WSS port allocated)` — the registry has no port for the
      lane.

    `status` also reports each present worker image's
    `org.opencontainers.image.revision`, and cross-checks the registry's
    enabled lanes against the tenant's `config.toml`
    `[[sandbox.external_workers]]` entries (a lane enabled in the registry but
    absent from the config is unreachable no matter how healthy its container
    looks). The config is read through the tenant account; a path that is a
    link or not a regular file is reported as unreadable.

    `mt-admin worker-readiness <tenant>` is the strict gate. It exits non-zero
    if an enabled lane has no WSS port allocated or its port refuses or drops a
    loopback connection. Missing-port warnings name the registry slot to check.
    Unselected lanes and intentionally stopped OpenRC lanes are skipped. The
    polling window is `LUNARWING_MT_WORKER_READY_WAIT_SECS` (default `120`, the
    lanes' own `TimeoutStartSec=120` start budget, so a split lane that is
    still waiting for its task-runner socket is not reported dead while it
    starts; set `0` for one immediate probe per checked lane). Only the
    remaining part of the budget is polled: a bridge that has already been up
    longer than 120s, or whose start time the runtime cannot report, is probed
    once instead of holding the lifecycle lock for the full window. At start,
    restart or a recreating upgrade the bridge is seconds old, so a dead lane
    still waits out nearly the whole budget inside that lock; the single-probe
    path applies to a later `worker-readiness` against an older bridge. A lane
    with no WSS slot is reported on the first pass. Exit 0 means the
    checked ports answered, not that a job can connect.

    `mt-admin worker-failure-log <tenant> <lane> [lines]` prints the lane's
    container state plus a bounded tail of its bridge and task container logs
    — the first-failure evidence that was previously only reachable by a
    hand-run `podman logs` on the host. Each line is redacted, best effort
    (token, key, secret and password values, bearer and cookie headers, URL
    user parts, strings with a known secret prefix); it is a pattern filter,
    not a guarantee, so read the output before pasting it anywhere public.

    The report shows the current state and short image ID of both containers.
    On a split lane, the bridge container can be running while its launcher
    waits for the task runner socket. Check the task state and startup records
    to investigate a missing listener. Current state alone cannot establish
    which image ran during an earlier boot.

    The command also collects **init-system** evidence without starting,
    stopping or restarting any unit:

    - **systemd:** For each bridge and task Quadlet unit, the report shows
      active state, `Result`, `ExecMainStatus`, `NRestarts` and
      `ActiveEnterTimestamp`. If the tenant's user manager is unreachable,
      live state is unknown. The command still tries to read the requested
      lines from each unit's journal as the tenant.
    - **OpenRC:** The report shows whether the bridge, task and both supervisor
      units are installed. It reads `<lane>-babysitter.log` and
      `<lane>-babysitter.err` as the tenant, with a **1 MiB limit per file**.
      For a larger file it reports `tail unavailable` and skips that file.
      Symlinks and FIFOs are reported as unreadable. The other log is checked
      independently.

    A final message without a newline goes through the same redaction and
    display checks as every other log line.

    Start and upgrade log a readiness warning for a dead lane but stay green
    (the container start already succeeded); the strict gate is the separate
    verb. A dial to `127.0.0.1` from inside a sandbox container reaches the
    sandbox's own loopback, never the host port, so it says nothing about a
    lane: use these verbs on the host, or the daemon's probe lines.

**!1570 deployment note:** rebuild the worker image and recreate existing
opencode2 containers through mt-admin to receive the protected boot files.
Restarting a container on an older image does not apply the new ownership or
startup logic. !1490 was closed; WI#427 now authorizes the v2.0.32 crossing.
The service-config reset is not an egress boundary.

Control 11 audit of the other lanes (2026-10-12, against pinned sources;
re-checked 2026-10-13):

- **opencode v1 (v1.19.6):** no service mode, no pairing, no tunnel (all
  v2-era surfaces). Session sharing exists and is pinned
  `"share": "disabled"`. v1's `serve` does honour
  `OPENCODE_SERVER_PASSWORD`, but this lane never sets one and its bridge
  sends no credential, so the containment is the loopback bind plus
  host-loopback publishing, verified live under control 9 — the same reason
  the v2-only password invariant in `exposure_policy_assert.py` is scoped
  that way. Adopting the v2 lane's per-boot shared password is an option if
  the in-pod loopback ever needs hardening.
- **kimi (2.1.1):** no server mode, pairing, sharing, or tunnel in the lane;
  `kimi -p` is spawned per task. `telemetry = false` is pinned in
  `config/config.toml`, and so is `max_output_size = 131072` on the baked
  model table — since 2.2.0 the CLI sends no `max_tokens` for an
  `openai`-type model without it (WI#412); the WI#206 fail-closed command
  guard is the only in-CLI enforcement point and stays mandatory.
- **pebble:** no listeners, pairing, or sharing in upstream
  (nanogpt-community/pebble) — the only `TcpListener` is test code.
  **Non-root runtime (WI#454):** the image defaults to `10004:10004`;
  mt-admin launches a separate `10104:10004` bridge and a task runner with
  all capabilities dropped on rootless and rootful hosts. The root-owned
  binary is not writable by either identity. The earlier root-bridge and
  rootful shared-identity models are superseded by the pair contract above.
  **Bump record (WI#425, 2026-10-26; no upstream ref change):** a PATH-visible
  refusal wrapper (`pebble4lunarwing/scripts/pebble-self-update-guard.sh`)
  owns `/usr/local/bin/pebble`; the reviewed binary moves to
  `/usr/local/lib/pebble/pebble`. It refuses naive `self-update` and honours
  no environment override. Direct execution remains possible, but the real
  binary and its parent are root-owned and non-writable by the task uid, so
  file permissions — not the wrapper — prevent replacement under either
  launch identity. The wrapper is only a naive-use guard, and the GitHub fetch
  remains an egress-allowlist concern (WI#424). Keep the pinned
  `PEBBLE_LOCK_SHA256` build contract intact. WI#454 implements the non-root
  container shape requested by WI#425 AC4 without combining bridge and task
  identities. A rebuilt candidate and live `mt-admin worker-listeners` audit
  remain protected-pipeline/deploy evidence; local tests do not attest to
  deployed images.

## LunarWing Worker

The main sandbox worker. Its runtime image includes Git, build-essential, Node.js/npm, Python 3, Rust, and GitHub CLI; it does not install a Claude Code executable. The orchestrator (`ic/src/orchestrator/`) manages container lifecycle, LLM proxying, and credential injection.

**Dockerfile:** `ic/Dockerfile.worker`

```bash
cd ic
docker build -f Dockerfile.worker -t lunarwing-worker:latest .
```

Runs as non-root user `sandbox` (UID 1000) in `/workspace`. Entrypoint is the `lunarwing` binary — the orchestrator passes the full command via Docker cmd.

### Generic sandbox egress default (WI#537)

On Linux the generic podman sandbox (`shell` tool, `ic/src/sandbox/`) defaults
to **`SANDBOX_NETWORK=proxy-enforced`** in code and in new multi-tenant envs;
other platforms default to `none`. mt-admin fills only an unset value and
preserves an operator's `none`, `proxy-enforced`, `tunnel`, or `proxy` on
re-render. The Linux default retains `--network none` and provides standard web
egress only through the WI#155 Unix relay and its public-only, DNS-pinned
allowlist proxy. It installs no credential mappings, so daemon API keys are
never injected in this mode. Advisory `proxy` remains an explicit legacy
choice: a process that ignores its env vars could reach worker WSS/health
ports, tenant PostgreSQL, and other tenants' loopback services, so it must
never become the default. See `ic/src/NETWORK_SECURITY.md` §5 for the tier
table and exact default allowlist.

Existing multi-tenant envs with an explicit `SANDBOX_NETWORK=none` stay on
`none`; to adopt enforced egress, set `proxy-enforced`, run `patch-env
<tenant>`, and restart through mt-admin. A single-node Linux install with no
value set changes from `none` to `proxy-enforced` on upgrade; set `none`
explicitly before upgrading to retain no-egress behavior.

### Generic sandbox image + tenant defaults (WI#223/537/596/642)

For new multi-tenant tenants, the generic sandbox's image is
**`lunarwing-sandbox:latest`**, built from `ic/docker/sandbox.Dockerfile`
without the lunarwing binary. Alongside the existing build tools it includes
Python headers, venv/pip, setuptools/wheel/build, pytest/pytest-cov/coverage,
mypy, black, isort, flake8, pylint, IPython, debugpy, tox, Twine, pipx, and
Poetry. Every top-level Python package has an explicit version pin. The base
image is digest-pinned and apt uses the fixed Debian snapshot over HTTPS, a
fixed-client-first bootstrap, bounded timeouts, and bounded retries
(WI#559/561). Its `ARG DEBIAN_SNAPSHOT` is a sixth pin validated against
`CI_DEBIAN_SNAPSHOT` alongside the five worker Dockerfiles (WI#1062); a bump
must move it in the same commit, and the contract test reads the value back
instead of hard-coding it. The Podman 5.8.2 verification build grew from 689,767,025 to
922,670,727 bytes (**+232,903,702 bytes**, about 222.1 MiB). Rootless tenants
each receive a copy in their own store, so budget roughly 0.92 GB of image size
per tenant rather than once per host (allocated disk depends on the storage
driver). mt-admin renders these defaults into every tenant's `lunarwing.env`
during `add-tenant` (existing values are preserved if that command is
explicitly re-run):

```bash
SANDBOX_RUNTIME=podman
SANDBOX_IMAGE=lunarwing-sandbox:latest
SANDBOX_AUTO_PULL=false
```

Every managed build carries an `org.lunarwing.sandbox.inputs` label. Its
SHA-256 digest covers the target revision's `sandbox.Dockerfile` and the
resolved `DEBIAN_SNAPSHOT` build argument. The Dockerfile's `ARG` value is the
default; `LUNARWING_MT_SANDBOX_DEBIAN_SNAPSHOT` is an explicit operator
override and is included in the digest, so a differing value rebuilds the
image rather than silently reusing one built from the default. It must equal
`CI_DEBIAN_SNAPSHOT` to keep the single-value contract (WI#1062); the build
path warns on stderr when a local override diverges from the Dockerfile
default, and the override must be a single-line snapshot timestamp.
`add-tenant` and `upgrade-tenant`
default to `auto`: they build when the admin image is absent, unlabelled, or
has a different digest, and skip the build when it matches. `always` forces a
build and `never` suppresses it. Set the policy on an upgrade with
`--sandbox-image`, or on either command through
`LUNARWING_MT_SANDBOX_IMAGE_POLICY`.

For `add-tenant` and both upgrade paths, mt-admin verifies the tenant HEAD as
the tenant user and pins the build to one exact commit. Standalone `add-tenant`
selects the operator checkout's HEAD; the upgrade wrapper's internal
reprovision instead inherits the same selected target as its candidates. An
`add-tenant` rerun whose clean tenant HEAD is an older ancestor of that selected
commit does not rebuild the image and reports `not rebuilt: tenant is behind the
operator checkout`, not `needs recovery`. Other mismatches remain refusals.
Before checking out the tenant, both upgrade paths resolve the named target in
the **operator checkout**, trying `refs/remotes/origin/<name>` before a local
branch or tag of that name, keep its release ref for the ancestry check, and
pass the resulting full commit separately to every sandbox and worker
candidate. A stale local branch therefore cannot silently downgrade the
installation. The tenant clone must contain that object and is checked out at
exactly that commit; its own interpretation of the target name does not select
the build. A tenant HEAD that differs from the selected commit, including an
older commit on the same release ref, is refused before a runtime build. The
selected commit must also be on the named operator release ref.
mt-admin then uses `git archive` on the operator checkout to extract
`ic/docker/` at that revision into a private root-owned mode-0700 directory.
The digest and build read only that archive. A dirty, unknown, mismatched, or
off-release tenant source is refused without replacing the current image. Root
never reads or builds the tenant-writable working-tree Dockerfile, including
when Podman uses `--network=host`. The standalone `build-sandbox-image`
recovery command continues to use the operator checkout directly.

For rootless Podman, `start-tenant` distributes the admin image into the
tenant's own store only when its image ID differs; unchanged inputs therefore
cause neither a rebuild nor a save/load redistribution. Docker uses the shared
store directly. On hosts with both CLIs, the generic shell sandbox prefers
Podman even when mt-admin runs its worker containers with Docker; an explicit
`SANDBOX_RUNTIME=docker` still chooses Docker. Provisioning uses the tenant's
selected runtime and prepares its rootless Podman store when needed.
`SANDBOX_AUTO_PULL=false` is deliberate: the tag exists only in local stores,
so an auto-pull would fail against a registry that has never hosted it.
Single-node hosts keep the in-code defaults (`auto` runtime preference,
`lunarwing-worker:latest`, auto-pull on).

During `upgrade-tenant`, the candidate is built while the old daemon still
runs. Only a successful candidate is promoted to `lunarwing-sandbox:latest`,
after the daemon/bridge/WASM build and before `start-tenant` distributes it. A
failed or missing candidate, a failed promotion, or a source-verification
refusal leaves the previous tag and image ID in place and does **not** abort the
daemon or worker upgrade. mt-admin prints a recovery command when the build
fails and names the retained previous image again in the closing summary of
both upgrade paths. That retained-image mark is scoped to one run: a new run or
an abort clears it, as do a successful promotion or named manual rebuild, so a
later `--skip-build` run cannot repeat a stale warning. Promotion records both
the previous and promoted admin
image IDs in the same rollback record as the worker candidates. A
post-promotion upgrade failure re-tags the previous ID only while `latest`
still has this run's promoted ID. If another tenant promoted in between, the
rollback warns and leaves that newer tag unchanged; a legacy record without a
promoted ID is not safe to restore. The record is cleared only after the whole
upgrade succeeds. Old images can be pruned after that rollback window with the
operator's normal dangling-image maintenance.

**Shared-tag decision:** WI#596/WI#642 retain `lunarwing-sandbox:latest` rather
than introducing per-release tags. There is one such tag per runtime admin
store, shared by every managed tenant using that runtime on the host. Upgrading
one tenant can therefore update the image for all of them. Docker tenants use
that shared store for subsequent sandbox commands immediately; rootless Podman
tenants receive the new ID at their next `start-tenant`, even if their daemon
was not upgraded. Podman and Docker admin stores remain independent.

The `auto` policy deliberately compares only the Dockerfile/snapshot digest; it
does **not** order operator revisions or refuse an older build. Consequently,
adding or upgrading a tenant at an older revision moves the shared tag
**backwards** when that revision's inputs differ from the current image;
`always` can do the same, while `never` suppresses the managed rebuild. Whether
`auto` should instead refuse to replace an image built from a newer operator
revision remains an open policy decision. The current last-builder behavior is
separate from the rollback guard above, which only prevents one tenant's failed
upgrade from undoing another tenant's later promotion. Operators who need a
fixed image must use a custom `SANDBOX_IMAGE`;
custom-image tenants and legacy tenants without the managed key are never
rebuilt or redistributed. To opt an older tenant into the managed image, set
the three variables in its `lunarwing.env` and run `upgrade-tenant`, or build
manually and restart.

Manual build/recovery:

```bash
sudo ic/scripts/lunarwing-mt-admin.sh build-sandbox-image <name>
sudo ic/scripts/lunarwing-mt-admin.sh start-tenant <name>
```

`build-sandbox-image <name>` builds into the admin store of that tenant's
selected sandbox runtime (the argument may be omitted for the new-tenant
Podman-first default); `start-tenant` makes it available in the daemon's
runtime store. If either step fails, mt-admin warns and the generic shell
sandbox fails closed with `ImageUnavailable`; base tenant provisioning remains
available.

The build context is `ic/docker/`, not `ic/`: the Dockerfile has no
build-context COPY/ADD (its CA-bundle COPY comes from a digest-pinned image),
and `ic/` carries the vendored crate tree that must stay in-context for
`Dockerfile.worker`'s offline build.

## Pebble Worker

Rust-based Pebble agentic coding harness. Bridges the NanoGPT community `pebble` binary to the WebSocket protocol. Health on 8443, WebSocket on 9090.

**Dockerfile:** `pebble4lunarwing/Dockerfile`

```bash
# Run from the repository root; the Dockerfile copies the local bridge crate.
docker build -f pebble4lunarwing/Dockerfile -t lunarwing-worker-pebble:latest .

# Or select the worker per tenant and build the shared image via mt-admin
sudo ic/scripts/lunarwing-mt-admin.sh add-tenant <name> --with-pebble
sudo ic/scripts/lunarwing-mt-admin.sh build-pebble-worker
```

Persistent worker mode (`PEBBLE_MODE=websocket`). Requires `AGENT_AUTH_TOKEN` for WebSocket auth and optionally `NANOGPT_API_KEY` for the underlying NanoGPT backend (configure per-tenant via `configure-pebble <name> --nanogpt-api-key <key>`). That command also pins the model backend into `pebble.env` as `PEBBLE_BASE_URL` (declaration) and `NANOGPT_BASE_URL` (the key the binary honours), defaulting to `https://nano-gpt.com/api`, so the tenant's egress allowlist derives the backend the worker really dials (WI#506); an undeclared or unresolvable backend refuses the lane at start instead of failing every job. Upstream Pebble v0.5.0 is fetched by its reviewed full commit, both Cargo builds use committed lockfiles, and base images/package indexes/toolchain downloads are pinned. See `pebble4lunarwing/` for details. The image also applies `pebble4lunarwing/patches/wi1327-merge-tool-results.patch` (after the WI#477 patch): upstream converts every tool result into its own user message, so parallel tool calls in one assistant turn emit consecutive user messages that the nano-gpt `/v1/messages` validator rejects with `400 ... missing tool_result blocks for tool_use ids` (surfaced as `pebble exited with code 1`). The patch merges adjacent tool-result-only user messages so the turn completes; a pre-patch worker image must be rebuilt to pick it up. See `docs/ops/PEBBLE-WORKER.md` → "Parallel tool calls and the nano-gpt validator (WI#1327)".

Launch identity (WI#454, supersedes WI#422): the image defaults to
`USER 10004:10004`; mt-admin runs the bridge as `10104:10004` and the task
runner as `10004:10004`, with no capabilities and no new privileges.
Rootless Podman keeps `--userns keep-id:uid=10004,gid=10004`. Rootful
launches use the same pair plus the per-start mounted-workspace identity
gate documented above, replacing the old `PEBBLE_TASK_UID=inherit` exception.
Task caches live under `/home/pebbletask`; the bridge's private home is
`/home/pebble-bridge`. The workspace remains shared and setgid. These runtime
contracts and redirect refusals are pinned by
`test-mt-admin-worker-image-contract.sh`; a runtime restart of an old image
does not acquire them.

Every Pebble runtime image includes `openssh-client` so its task container can use the wired `SSH_AUTH_SOCK` for git-over-SSH. The runtime package step asserts `command -v ssh`, and every mt-admin build runs the smoke script's `ssh <ref>` mode before the optional fat toolchain gate (WI#1089). For a manual SSH-only image check, run `pebble4lunarwing/scripts/smoke-task-shell-toolchain.sh ssh [ref]`.

WI#1097 generalised that gate to every lane that receives the socket. The set of lanes receiving `SSH_AUTH_SOCK` now comes from one allow-list helper, `worker_receives_ssh_agent` in `ic/scripts/mt-admin-lib/05-tenant-build.sh` (currently opencode, opencode2 and pebble; Kimi and LunarDepth stay excluded per WI#206 and the LunarDepth split). The mount site in `09-worker-config.sh` and the build-time `worker_ssh_client_smoke` gate both call that one helper, so the socket set and the ssh-client set cannot drift apart — an unlisted new lane mounts no socket instead of silently inheriting one it cannot use. Each enabled lane's Dockerfile also bakes a `command -v ssh >/dev/null` proof into its apt-install step, so the protected CI image build fails if `openssh-client` is dropped. That proof is read from the Dockerfile's **final `FROM` stage only**: a client installed in a builder stage satisfies a whole-file match while the image the task container actually runs ships none, so the lane is handed a working `SSH_AUTH_SOCK` it cannot use and CI stays green — the #1089 failure shape, on a lane the guard covers. `.gitlab/tests/test_worker_ssh_agent_matrix.py` enumerates the production allowlist via `worker_ssh_agent_lanes` independently of Dockerfile discovery and requires a matching Dockerfile and capability proofs for every enabled lane, so adding a lane to the matrix without an ssh client fails CI; a negative test pins the builder-only shape as rejected. It also counts real (non-comment) socket mounts across every mt-admin module and requires exactly one, in `09-worker-config.sh`, inside an `if worker_receives_ssh_agent "$worker"` block — a symbol grep alone would still pass if a second per-lane mount list were reintroduced beside the helper.

Two follow-ups from the study-lane review of the first attempt are folded in. `render_worker_quadlet` no longer computes an SSH mount or a Study Notes trust block it never emitted (both reach the task container through `TASK_MOUNTS` in `09-worker-config.sh`); the dead blocks had printed the untrusted-home warning a second time per render and misdirected readers to the bridge body as the mount site. `build_kimi_worker` now builds to a `-ssh-check-$$` candidate tag and promotes only after `worker_ssh_client_smoke`, matching the opencode/opencode2 shape — the gate is a no-op today because Kimi is outside the matrix, but a future "kimi gets the socket too" edit would otherwise probe an image that had already replaced the last-good one.

Presence is not usability, and acceptance item 1 asks for a **usable** client. The protected `worker-<lane>-ssh-probe` job reads the candidate's exported rootfs and, beyond resolving `ssh` through the image's own `PATH`, parses that binary's ELF headers and resolves its interpreter and every `DT_NEEDED` shared library through the same exported filesystem, following symlinks and hard links the way the loader does. A client that is present, mode-0755 and on `PATH` still fails at fork when its interpreter or any needed library is absent from the runtime export — and the kernel names the *binary* in that error, so the operator reads `cannot run ssh: No such file or directory`, the #1089 symptom, on a lane every presence gate passed. The loader search path is read from the image's own `/etc/ld.so.conf.d` rather than assumed, because the socket lanes are Debian bookworm and its multiarch directories are not among glibc's compiled-in defaults; a fixed list would refuse every real lane. Negative controls cover a missing interpreter, a missing library, a library the loader never searches for, a wrapper script standing in for `ssh`, and a truncated ELF; positives cover `DT_RUNPATH` resolution, symlinked libraries and hardlinked clients. See `.gitlab/README.md` for the probe job's wiring.

Acceptance item 3 is the one box that gate could not demonstrate on its own: because every socket-enabled lane ships a client, the probe has only ever gone green on a real image, and a gate nobody has watched fail is not yet a gate. The protected `worker-<lane>-ssh-negative-control` job is the deliberate negative control. It derives two clientless exports from the candidate's **own** rootfs tar and requires the **production probe** to refuse each: one with no client at all (the #1089 shape, refused for absence) and one whose client is still present, mode-0755 and on `PATH` but whose ELF interpreter and `DT_NEEDED` libraries are gone (refused for usability — the shape only the usability half of the probe can catch). Each refusal must name the reason its shape exists to prove, so the control cannot pass on the wrong one, and a probe that accepts a clientless export fails the job rather than certifying the hole it exists to close. The control lanes come from `worker_ssh_agent_lanes`, so a lane added to the allowlist gains the control without a CI edit; excluded lanes carry none, because a control there would exercise the probe's skip path instead of its refusal path. `validate_config.py` pins the template, the per-job lane and artifacts, and each socket lane's promotion hard-need, so the control cannot be dropped or made optional.

WI#1138: the build gate above lives in the **operator checkout** while the image is built from the **target ref**, so an operator checkout newer than the target applies a gate that ref cannot satisfy. `build_candidate_workers` therefore runs `worker_ssh_gate_preflight` before the first lane build: it refuses a target whose revision is not a descendant of the per-lane gate commit recorded in `WORKER_SSH_CLIENT_GATE_COMMITS` (pebble's is the commit that installed its ssh client, `46c793591`), naming the gate and that commit instead of building every lane and dying at the first one. Measured dead zone: upgrading a v2.2.2.0 tenant to v2.2.3.1 from a 2.2.4.0-era operator checkout. The preflight only ever refuses early — it never skips or relaxes `worker_ssh_client_smoke`, so a target that does ship the client is still probed on the built image. A lane whose Dockerfile has shipped the client since its first commit has no floor and is never preflighted; a lane that gains the client later must be added to that map in the same change. `ic/scripts/tests/test-mt-admin-ssh-gate-preflight.sh` pins the operator-checkout-newer-than-target configuration end to end.

In the fat (`--with-toolchains`) image, an `/etc/profile.d` snippet, `/usr/local/bin` symlinks and a `rustup` wrapper keep the toolchains on `PATH` after the login shell resets it (WI#334). The build checks both Pebble's `/bin/sh -lc` task shell and a sanitised `env -i /bin/sh -c` shell. Before retagging the candidate, mt-admin repeats both checks with the build runtime, `--pull=never` and `--network=none`. See [Task-Shell Toolchain PATH](PEBBLE-WORKER.md#task-shell-toolchain-path-wi334) for manual image and container checks.

The current Pebble, Kimi and OpenCode v1/v2 toolchain recipes pin Go 1.27.5 (WI#1346). Each build checks `GOTOOLCHAIN=local go version` against the pin and Linux architecture and runs a dependency-free program with `GOPROXY=off` in a temporary directory. Kimi and OpenCode run this check before switching to the task user. For Pebble tenant builds, the operator's probe uses the selected revision's archived Dockerfile pin, including when an upgrade inherits the toolchain profile. A candidate must match that exact version and architecture in both shells. Slim builds skip the Go checks.

Upstream's pinned lockfile ships rustls 0.23.41. The reviewed override now pins **0.23.46** (WI#409), fixing RUSTSEC-2026-0285 and RUSTSEC-2026-0346/0347/0348/0349; `pebble4lunarwing/upstream/Cargo.lock` is copied over the checkout during the image build. It also retires upstream's yanked `chacha20 0.10.1` pin (0.10.2) and, for CVE-2026-111943 (2026-10-20), raises rustls-webpki to **0.103.16** (RUSTSEC-2026-0382) and webpki-roots to **1.0.10** (RUSTSEC-2026-0381) — the distrusted emSign intermediates pair. The Dockerfile supplies the canonical reviewed `PEBBLE_LOCK_SHA256` default for CI, mt-admin, Compose, and plain Docker builds. `scripts/verify_upstream_lock.py` verifies that digest and compares complete parsed package records (including additions/removals, source, checksum, and dependencies; records are keyed by `(name, version, source)` so multi-version crates such as `cpufeatures`/`getrandom` are fully covered), allowing changes only to the reviewed allowlist (rustls/rustls-webpki/webpki-roots/chacha20, plus the 2026-10-24 set: quinn/quinn-proto/quinn-udp, tokio and clipboard-win; run-214 NX-1 keeps errno/rustix/winapi-util out of the allowlist because no dependency edge is re-pointed) and rejecting a no-op override so the input is retired once upstream ships its own fix. The 2026-10-24 refresh (v2.1.7.0 item 3) also raises quinn-proto **0.11.16 → 0.11.19** (RUSTSEC-2026-0338/0339/0340/0341/0342, QUIC denial-of-service; quinn is locked through reqwest's weak `quinn?/ring` edge with `http3` off by default, so it is lockfile-only for every pebble build — fixed so enabling that feature cannot turn the advisories live), quinn **0.11.11 → 0.11.12**, quinn-udp **0.5.15 → 0.5.16**, tokio **1.52.3 → 1.53.3** (RUSTSEC-2026-0386, unsound safe `AsyncFd` constructors), and clipboard-win **5.4.1 → 5.4.3** (yanked), matching the levels already pinned by every other audited root; only those five packages' version/checksum lines change and no package is added or removed. Because this override is manifest-less, the satellite advisory sweep skips it by design — its advisory state is verified by resolving the override against the pinned upstream ref and scanning that graph, in addition to the digest/delta gate. `.gitlab/deliverables.json` explicitly classifies this lock-only override under `build_inputs`, with ci-config regression checks and worker-image candidate coverage; it is not a standalone Cargo root. Rebuild the Pebble image and verify the protected candidate/scan before promotion; changing the lock alone does not patch deployed images. On 2026-10-28 the override also moved pulldown-cmark 0.13.4 to 0.13.5 (RUSTSEC-2026-0414: exponential event growth with the wikilinks option, which pebble enables through `Options::all()` when rendering model output); `PEBBLE_LOCK_SHA256` and the verifier allowlist were re-pinned with it. On 2026-11-02 both Pebble locks moved to pulldown-cmark **0.13.6** for RUSTSEC-2026-0433 (quadratic parsing of nested image wikilinks with the same enabled option), and the reviewed lock digest was re-pinned again.

On 2027-01-02 (WI#1358) the override moved `tokio` **1.53.3 → 1.53.5** (the newest patch on the 1.53 LTS line the brief pins; 1.53.4/1.53.5 are the only later releases on it), `rustls` **0.23.46 → 0.23.49** and `hyper` **1.10.1 → 1.13.1**, and `PEBBLE_LOCK_SHA256` was re-pinned to `692e316d64383df854412f15c566dc27bf2e342e6b18e26dadcf75666dba5388`. `tokio` and `rustls` keep their dependency sets, so only their version/checksum lines change. `hyper` joins the verifier allowlist for this refresh because its whole record changes: at 1.13.1 hyper activates `futures-channel` only behind its `client`/`server` features, which this lock does not resolve, so that one edge is dropped while every other dependency stays. hyper 1.13.1 also raises its optional `want` requirement to `^0.3.2`, so `want` **0.3.1 → 0.3.2** moves with it and joins the allowlist too, keeping its only edge (`try-lock`). `h2` is still absent — the `http2` feature is off — so hyper's raised `h2 ^0.4.16` requirement (RUSTSEC-2026-0258) adds no record and no advisory changes. The allowlist additions are therefore exactly two names, `hyper` and `want`; the complete-record comparison, the metadata check and the digest gate are unchanged, so an unexpected record, a metadata edit or a digest mismatch still fails the build. The complete delta against the pinned upstream commit `2d0f3786c` is eighteen package names, all of them in the reviewed allowlist. The candidate was checked against that commit before pinning: `cargo metadata --locked` (online and `--offline`) accepts the lock, `cargo check --locked --workspace --all-targets` passes on the pinned upstream tree, and `cargo-audit` over the lock reports the same two allowed warnings (`bincode` and `yaml-rust`, both unmaintained) as the previous override, with no vulnerability, unsound or yanked findings.

Two corrections to earlier statements in this section. First, the allowlist enumerated above (`rustls`/`rustls-webpki`/`webpki-roots`/`chacha20`, plus `quinn`/`quinn-proto`/`quinn-udp`/`tokio`/`clipboard-win`) is historical: the maintained list is `ALLOWED_PACKAGES` in `pebble4lunarwing/scripts/verify_upstream_lock.py`, which also carries `pulldown-cmark`, `rustix`, `fd-lock`, `form_urlencoded`, `pin-project-lite`, `serde_json` and `url` from the refreshes above, plus `hyper` and `want` from WI#1358. Second, "the satellite advisory sweep skips it by design" overstates the skip: `.gitlab/scripts/check-satellite-advisories.sh` skips only the manifest-less `cargo-deny` pass and still runs a separate pinned `cargo-audit` pass over this lock (`--file … --no-fetch --stale -D unsound -D yanked`). That `cargo-audit` pass is what jobs 299252 and 299356 exercised over all 226 dependencies of the override, each passing with one inconclusive yank check; it is distinct from the advisory coverage of the manifest roots and from the digest/delta gate, which is unchanged.

## Opencode Worker

[opencode](https://opencode.ai) (anomalyco/opencode, formerly sst/opencode) integrated as a persistent LunarWing external worker. A Bun/TypeScript bridge wraps the `@opencode-ai/sdk` and translates between the opencode session/event model and the `lunarwing-agent-v1` WebSocket protocol. The opencode headless server runs internally on `127.0.0.1:4096` (not exposed). Health on 8443, WebSocket on 9090.

**Dockerfile:** `opencode4lunarwing/Dockerfile`

```bash
cd opencode4lunarwing
docker build -t lunarwing-worker-opencode:latest .

# Select the worker per tenant, then build the shared image via mt-admin
sudo ic/scripts/lunarwing-mt-admin.sh add-tenant <name> --with-opencode
sudo ic/scripts/lunarwing-mt-admin.sh build-opencode-worker

# Or build the shared image as part of a per-tenant build
sudo ic/scripts/lunarwing-mt-admin.sh build-tenant <name> --with-opencode

# Include Rust, Go, and C/C++ compilers for build/test jobs
sudo ic/scripts/lunarwing-mt-admin.sh build-opencode-worker --with-toolchains
```

The default image is slim and does not contain Rust, Go, or C/C++ toolchains. Build with `--with-toolchains` when worker jobs must compile or test code; the toolchain image uses Rust 1.96.1. Modes: `--mode websocket` (default, persistent) or `--mode cli` (one-shot; prompt via `TASK_PROMPT`). Requires `AGENT_AUTH_TOKEN` for WebSocket auth. Supports per-tenant model/base-URL overrides via `configure-opencode <name> [--model <m>] [--base-url <url>]`, optional Paseo MCP integration (`PASEO_URL`/`PASEO_TOKEN`), and SSH agent socket bind-mounting. `configure-study-mcp <name> [--home <absolute-checkout>]` gives core and OpenCode the same lw2studymcp data. Without `--home` it uses the shared default checkout (`/var/cache/lunarwing/lw2studymcp`, override with `LUNARWING_MT_STUDY_NOTES_HOME`) and always syncs it to the latest upstream (`LUNARWING_MT_STUDY_NOTES_REPO`, default `https://git.lunarwing.org/cmc/lw2studymcp.git`) first — cloning when missing, fast-forwarding a clean checkout, and refusing to touch a dirty or non-git directory. `--sync` applies the same update to an explicit `--home`. `add-tenant <name> --with-study-mcp [--study-mcp-home <path>]` runs this auto-configuration (read-only) during provisioning so a new tenant starts with current knowledge of the LunarWing codebase. `--allow-write` enables approved core-agent mutations in separate state; OpenCode always receives code and state read-only at `/opt/lw2studymcp` and `/var/lib/lw2studymcp`. OpenCode is pinned to **v1.19.6** (WI#531; WI#775), fetched by reviewed full commit `f4e363c8295fa90a03dddc451882fffe8fbce357` (v1.18.29 was reverted on 2026-09-07: that release crashes on model entries lacking full metadata shape and dies silently in its ai-sdk stream path — see the Dockerfile pin note. Neither regression is verified fixed at v1.19.6; the WI#531 and WI#775 moves are authorized while the lane is expected to retire, and one live v1 dispatch on a test tenant after the first master candidate build is the settling step); `OPENCODE_REF` accepts only a full SHA, the checkout is verified, and a frozen Bun lock is mandatory. The release and SHA are baked into `OPENCODE_IMAGE_REF` as `v1.19.6@<full-sha>` and reported together as `opencode_ref`. Base images, Debian indexes, and optional toolchain downloads are also pinned. See `opencode4lunarwing/README.md` for the full environment reference.

Agent-facing dispatch uses `create_job(title: "...", description: "...", mode: "opencode")` in both legacy and Engine V2 chat paths. `opencode` is a named job execution backend, not an extension, MCP server, skill, routine, or SSH host; no registry search or installation is involved.

**Known issue (WI#320 F4, tracked as WI#333; WI#374 reported the same crash on a 2.1.6.0 test tenant):** at the v1.18.25 pin the `mode: "opencode"` lane was broken in the LunarWing worker shape — every task fails with `external worker 'opencode' failed: Unexpected server error` because `opencode serve` crashes in `SystemPrompt.environment` (`undefined is not an object (evaluating 'a.name')`) while assembling the prompt, before any model call, and answers the SDK with that bare HTTP 500 wrapper. No config remediation (base-URL override, MCP/plugin strip, git-init workspace) avoids it, and v1.18.29 is worse (see the pin note above), so the lane cannot be fixed from this repo until upstream ships a fix; the opencode2 lane below is the working one. To surface the root cause, the worker attaches a bounded, ref-correlated, error-level tail of serve's own structured log (`$XDG_DATA_HOME|~/.local/share/opencode/log/opencode.log` — verified at the pinned ref: serve logs 500 causes there as `level=ERROR` lines with a unique `ref=` id, and the 500 body carries the same ref) to these job errors — only the failing request's line attaches, and a 500 without a ref attaches nothing — so the crash's real stack line reaches `list_jobs`/`job_status`. **The v1.19.5 (WI#531) and v1.19.6 (WI#775) bumps do not change this:** `sys.environment(model)` and the surrounding prompt assembly are byte-identical at all three tags (v1.19.6 changes 178 files across 8 commits, and of the two server source files the lane compiles only `session/message-v2.ts` changes, image bounding; the third is `llm/src/provider-error.ts`, overflow patterns), so the crash path is carried forward untested and no live dispatch has run at either pin. The v1 lane is expected to be retired (goals item 34: "prob rm opencode v1 in .1.7.0").

**Reproducible build input (WI#467, 2026-10-23):** the pinned v1.19.6 build compiles a models.dev catalog into the binary. At `f4e363c8` (identically at `810c0eba` and `cb7d8b2f`), `packages/opencode/script/generate.ts` reads it from the file named by `MODELS_DEV_API_JSON` when set, and otherwise fetches `${OPENCODE_MODELS_URL:-https://models.dev}/api.json` live; `script/build.ts` then passes the text to `Bun.build` as the `OPENCODE_MODELS_DEV` define, so the catalog is compiled in as code. Until WI#467 the Dockerfile never set the variable, so the binary changed whenever models.dev published between the candidate build and the `--no-cache` rebuild, and the clean-rebuild gate failed on master. The lane now carries a reviewed snapshot at `opencode4lunarwing/models-dev/api.json` (fetched from models.dev @ `a051b3ca330b`, 2026-10-23), committed pretty-printed so a refresh diffs line by line; the minified bundle is byte-identical to the one built from the one-line form. Its sha256 is pinned as the Dockerfile's `MODELS_DEV_SNAPSHOT_SHA256` ARG (not `*_API_JSON_*`: gitleaks' generic-api-key rule reads an ARG whose name contains `API` and whose value is 64 hex as a leaked key). `validate_config.py` cross-checks the pin, requires the snapshot to be strict JSON (one non-empty object, no duplicate keys, no NaN/Infinity) in the canonical pretty layout, and pins the builder-stage tail from `WORKDIR /build/opencode/packages/opencode` to the next `FROM` instruction by instruction (`OPENCODE_MODELS_DEV_BUILD_STEPS`). The build RUN verifies the hash, runs `scripts/check_models_dev_snapshot.py` (strict JSON, and `generate.ts` must still read both env vars), and builds with `OPENCODE_MODELS_URL=http://127.0.0.1:9`, so an upstream that ignores the snapshot and fetches anyway fails the build instead of compiling a live catalog. Both files hash into the opencode `worker-inputs.sha256`. `scripts/check_models_dev_snapshot.py` exits 0 against
v1.19.6's `generate.ts` and the committed snapshot (re-checked at the WI#775
bump: the same three env-var/define steps, `sdk/js` layout and `--single`
flag), so the WI#531 bump left
the pin, the file and `OPENCODE_MODELS_DEV_BUILD_STEPS` unchanged.
**Bump checklist addition:** refreshing the snapshot is a deliberate commit: write the canonical form (`curl -fsS https://models.dev/api.json | python3 -c 'import json, sys; print(json.dumps(json.load(sys.stdin), indent=1, ensure_ascii=False))' > opencode4lunarwing/models-dev/api.json`), update `MODELS_DEV_SNAPSHOT_SHA256` to match (`sha256sum opencode4lunarwing/models-dev/api.json`), and record the models.dev commit/date here. An `OPENCODE_REF` bump re-checks `generate.ts` and updates `OPENCODE_MODELS_DEV_BUILD_STEPS` in the same commit if the build step changes.

## LunarDepth Worker (lunardepth)

[LunarDepth](https://git.lunarwing.org/lunarwing/lunardepth) is an opt-in external-worker lane for the DeepSeek Harness fork. It uses the generic external-worker backend: dispatch with `create_job(mode: "lunardepth")`, not a Rust backend, extension, MCP server, skill, routine, or SSH host. The implementation contract is `docs/proposals/LUNARDEPTH_WORKER_LANE.md`; lane details and the development checks are in `lunardepth4lunarwing/README.md` and `lunardepth4lunarwing/AGENTS.md`.

### Provenance and image contents

The canonical repository is `https://git.lunarwing.org/lunarwing/lunardepth.git`, pinned to full commit `8f89753706848b079ed39820c8e6f49ec3fe456e` (source package `0.2.1-alpha.1`). The image build checks out and verifies that exact commit and requires these ancestry markers:

- compatibility/item 9: `17aef23e05cc074c8621d38d159d77d25cb348ca`;
- TensorMoon routing: `8c610180c84a2f4c27fb2958e6e7dab9e48d476b`.

A branch, short SHA, moving tag, or substitute repository is not a valid pin. Both worker and CI build arguments carry the same values. Node is `24.24.0-bookworm-slim` at the shared `CI_NODE_IMAGE` digest, pnpm is exactly `11.7.0`, and `DEBIAN_SNAPSHOT` is the shared `20261230T083227Z` snapshot (WI#1311) with the WI#559/561 APT controls. `pnpm install --frozen-lockfile` must leave the upstream lock byte-identical.

The build runs LunarDepth's focused worker tests/typechecks and materializes the production closure with `build-exe-for-python-sdk.ts --deploy-to`. Both `@lunardepth/dsh-lunarwing-worker-app` and `@lunardepth/dsh-lunarwing-worker` must resolve from that deployed closure, not a source checkout. The runtime launches built artifacts, never `tsx`. The optional `--with-toolchains` image adds the lane's Python/C++ job toolchain, not the other lanes' Rust/Go sets. Podman 4.5+ or Docker BuildKit/buildx is required for the real entrypoint's `RUN --network=none` split-role smoke.

The builder installs `musl-tools` and runs the full native build, including the static `landlock-run` launcher; the host-addon-only build is insufficient. Container `/proc` restrictions make the bwrap profile unusable in this lane, while Landlock works without added capabilities. The host kernel must support every Landlock ABI the pinned launcher uses: a `partial` probe is refused just like a missing launcher or `SANDBOX_UNAVAILABLE`. For the current pin that is Landlock ABI 5, so the build host, every CI runner that builds the image, and every tenant host need **Linux 6.10 or newer with `landlock` in the active LSM list** (`/sys/kernel/security/lsm`). `build-lunardepth-worker` and the upgrade preflight check this first and stop with that reason, before a long build or a tenant stop. Both the image smoke and live worker smoke require `full`, a workspace write, `mktemp`, and a denied escape.

### Dispatch, identities, and authority domains

The two containers have separate non-root identities, all capabilities dropped, and `no-new-privileges`:

```text
daemon → host-loopback bridge :<lunardepth_wss> → task-runner Unix socket → LunarDepth 127.0.0.1:19091
         task 10005:10005; bridge 10105:10005; harness loopback only
```

Only the bridge publishes anything, and only on host loopback: under mt-admin its WebSocket listens on the tenant's `lunardepth_wss` registry port and its health endpoint (container port `8443`) is published on `lunardepth_health`. `9090` is only the image default, used by the compose file. The bridge holds the tenant hub credential only in its private role. The task receives no `AGENT_AUTH_TOKEN` or `AGENT_AUTH_TOKEN_FILE`; its runner refuses either. A random per-boot local bearer protects the task-only harness API, whose exact `/ws/agent` upgrade uses `lunarwing-agent-v1`. Task health reports protocol `version: "1"`, not the source release; the bridge reports `lunardepth-worker-1.0.0` separately. Process existence is not readiness.

**`/ready` trusts what the task role reports (WI#636).** The bridge's health server builds `/ready` from three state files (`lunardepth4lunarwing/health_server.py:54-70`). `websocket` is the bridge's own. `task_runner` and `task_gate` are heartbeat files that the task role writes into the shared runner directory. The gate file is rewritten about every 10 seconds while the task's two local probes pass (the harness's loopback `/ready` and a ping on the runner socket), always with `composition`, `sandbox` and `task` set to true (`lunardepth4lunarwing/entrypoint-split.sh:73-87`). The health server checks that each heartbeat is at most 30 seconds old and that the gate's three values are true. It probes nothing inside the task container itself. So a compromised or confused task can keep `/ready` green after its sandbox has in fact broken, and the readers of `/ready` see what the task says, not an independent measurement. Those readers are the container health check where one is set (mt-admin's Quadlet `HealthCmd` on systemd, or the image's own; on OpenRC with Podman the bridge runs with `--no-healthcheck`) and anything that probes the published `lunardepth_health` port. Treat the composition and sandbox parts as advisory. The tenant's egress allowlist stays the boundary against a compromised worker. An independent signal would need a probe from outside the task role, for example one that attempts a forbidden path as the task uid.

Each pair runs one task at a time and explicitly refuses a second. Jobs sharing a pair also share the task uid, workspace, LunarDepth session history/logs, and local transport credential. Separate tenants or pairs are required for separate confidentiality or grant domains; scrubbing child environments does not create per-job isolation.

### Explicit TensorMoon or TensorZero route and model key

This lane never inherits `LLM_BASE_URL`, `LLM_MODEL`, the tenant's TensorZero endpoint, or another worker's route. Configure a complete OpenAI-compatible API root and model explicitly:

```bash
sudo ic/scripts/lunarwing-mt-admin.sh configure-lunardepth <tenant> \
  --base-url https://tensormoon.example.com/openai/v1 \
  --model tensormoon::function_name::lunarwing \
  --api-key-file /protected/tenant-lunardepth-key
sudo ic/scripts/lunarwing-mt-admin.sh build-tenant <tenant> --with-lunardepth
sudo ic/scripts/lunarwing-mt-admin.sh start-worker <tenant> lunardepth
```

The model id names the gateway dialect and the gateway function (WI#691). Both gateways use one grammar: the prefix, the literal keyword `function_name`, and last the name of a function defined in that gateway's configuration.

| Gateway | Accepted id form | Example | Rendered provider row |
|---|---|---|---|
| TensorMoon | `tensormoon::function_name::<function>` | `tensormoon::function_name::lunarwing` | `tensormoon` (TensorMoon) |
| TensorZero | `tensorzero::function_name::<function>` | `tensorzero::function_name::lunarwing`, `tensorzero::function_name::FrontierCODE` | `tensorzero` (TensorZero) |

`<function>` is the operator's choice among the functions the gateway serves; the lane does not require `lunarwing`. It accepts letters, digits, `_`, and `-`. The middle segment is not variable: a gateway refuses any word there other than its keyword, so the lane refuses it too, and a `model_name` id is not accepted.

Use the gateway's native prefix. A TensorZero gateway answers a `tensormoon::` id with `model field must start with tensorzero::function_name:: or tensorzero::model_name::`. TensorMoon master accepts `tensorzero::` ids as deprecated aliases from commit `cf686a42c600e84567322a77a29273df3fdebc05` (2026-10-03), but an older deployed TensorMoon image may not contain that change; the lane does not rely on alias support. It translates nothing: the id reaches the gateway exactly as configured, and no prefix-rewriting proxy belongs in front of it. To point a tenant at a TensorZero gateway, pass that gateway's API root and a `tensorzero::` id:

```bash
sudo ic/scripts/lunarwing-mt-admin.sh configure-lunardepth <tenant> \
  --base-url https://tensorzero.example.com/openai/v1 \
  --model tensorzero::function_name::lunarwing \
  --api-key-file /protected/tenant-lunardepth-key
```

The dialect changes only the name of the rendered provider row and of the two rows that select it; every other overlay value, the credential handling, and the egress derivation are the same. `tensormoon::function_name::lunarwing` renders the template's own bytes. Any other id is refused by `configure-lunardepth`, `add-tenant`/`add-tenants`/`build-tenant --with-lunardepth`, the start and upgrade preflight, and the task launcher. That includes an id carrying the `::variant_name::<variant>` suffix that a gateway reply echoes in its `model` field. The renderer is baked into the worker image, so an image built before WI#691 refuses a `tensorzero::` id, and any function other than `lunarwing`, at start with the `build-lunardepth-worker` hint. That older renderer also took any word as the middle segment of a `tensormoon::` id and required `lunarwing` last; a stored route of that shape other than `tensormoon::function_name::lunarwing` named nothing a gateway serves and now fails route validation, so reconfigure it.

The URL excludes `/chat/completions`; the example hosts and function name are placeholders, not a fleet default. HTTPS is required beyond loopback. Non-loopback cleartext HTTP requires the separate `--allow-insecure-http` exception. A deliberately unauthenticated gateway requires `--allow-unauthenticated-gateway` and uses only LunarDepth's nonempty placeholder-key behavior. Omitted values and explicit exceptions survive a re-render; no inherited endpoint marker is synthesized. `export-tenant.sh` does not carry the lane's route or key: pass them again to `import-tenant.sh` (`--with-lunardepth`, `--lunardepth-base-url`, `--lunardepth-model`, `--lunardepth-api-key-file`). Clear a previous exception explicitly with `--disallow-insecure-http` or `--require-api-key`, respectively.

For an existing tenant, `configure-lunardepth` runs the v18 registry migration without renumbering existing ports, allocates the lane's two ports, enables `workers.lunardepth`, and writes the generic daemon endpoint with `supports_credentials = false`. The task env file contains literal unquoted route and key values; placeholder mode and a real key are distinct choices, and `--api-key-file` is refused while the unauthenticated-gateway exception is on, because no key would be stored. Podman env-file parsing therefore cannot turn the URL or credential into a value containing quote characters.

`configure-lunardepth` validates and stores the route. The effective overlay
is rendered at start (below). If the worker pair is running, the command
applies the configuration immediately and restarts the pair if it changed.
An apply failure is reported as a failed start (including status **5** if the
bridge Quadlet fails to start), but the saved configuration is not rolled back.
Correct the startup failure and retry `start-worker <tenant> lunardepth`.
If the pair was not running, the saved configuration applies at the next start.

The validator is the operator checkout's
`lunardepth4lunarwing/scripts/render_overlay.py`, located relative to the
mt-admin script itself rather than to `LUNARWING_ROOT` (WI#1095). A missing or
unloadable validator is reported with that script path as an incomplete
operator checkout, not as an invalid tenant route, so re-running
`configure-lunardepth` does not help; fix the checkout or the installed
mt-admin tree instead.

`LUNARDEPTH_API_KEY` is **task-visible, including to the model**. Issue a different independently revocable key per tenant, restricted to that tenant's inference. `configure-lunardepth --api-key-file` stages it only in `lunardepth-task.env`, never in the bridge, overlay, argv, logs, health, examples, or export text. The fleet command enforces the same rule: `add-tenants --lunardepth-api-key-file` is accepted for a single tenant only, and several tenants take `--lunardepth-api-key-dir <dir>` with one `<tenant>.key` file each. Two tenants with the same key are refused before the first tenant is created. `lunarwing-mt-provision-openrc.sh` has `LUNARDEPTH_API_KEY_DIR` for this. The key is not a hidden trust boundary against a model or code running with the task's authority.

### Configuration integrity and confinement

The final immutable overlay names every security row's exact upstream package and an explicit `disabled` value. The complete permission row allows only `workspace-write`/`ask`, with literal `defaultPreset: workspace-write`. `danger-full-access`, `auto`, `dsh-bash-local`, `runnerCommand`, and `runnerFailureSignatures` are forbidden; a headless approval escalation is unavailable and cannot execute.

Three reviewed v1 choices are deliberate:

- `tool-fs-search` is disabled because its unsandboxed ripgrep could expose the model key through `/proc/<pid>/environ`. `ptc-runtime` and `workflow-ptc` are also disabled rather than leaving a second executor surface.
- `TMPDIR`, `TMP`, and `TEMP` are all `/tmp`, allowing confined `mktemp` under both built-in runners. They cannot be redirected through home or workspace `.env` files.
- The profile template is generated at image build by the pinned source's `initProfile`, never by a handwritten manifest. The current pin exports `PROFILE_SCHEMA_VERSION = 1`; the generated manifest declares `dsh.profile.schemaVersion: 1`, and schema `1` is recorded in `worker-inputs.sha256` and image metadata. `migrateProfileManifest` returns this current manifest without a write or writer lock, preserving the before-dump/after-dump/after-readiness hash invariant.

Every start removes lower configuration except the real task-owned `sessions`, `storages`, and `attachments` data directories, then regenerates the profile, home patch, and home `.env` from root-owned read-only templates. Any planted profile manifest, writer lock, takeover claim, or temporary migration file is discarded before LunarDepth loads it. The harness gets an empty root-owned launch cwd and home, a system-only absolute `PATH`, and `WS_NO_BUFFER_UTIL=1` plus `WS_NO_UTF_8_VALIDATE=1`. HMR, runtime plugin installation/editing, and settings/config editing are disabled. Task setup strips `TENSORZERO_BASE_URL`, `TENSORZERO_API_KEY`, `DSH_MODEL_GATEWAY`, and `DSH_MODEL_GATEWAY_FUNCTION` in addition to the existing TensorMoon and DeepSeek variables; only the lane's explicit `LUNARDEPTH_*` route and task-visible key survive. Task setup is sourced into the task launcher so its `HOME`, `DSH_HOME`, model key, local token, temp paths, and security unsets actually reach the harness and runner.

The effective overlay is rendered by the tenant's worker image itself. At every start mt-admin runs the image's own `render_overlay.py --stdout` on the template baked into that image, in a throw-away container with no network, no capabilities and a read-only root, and installs the bytes root-owned and mode `0444` on the host. The task container renders again from the same template and requires byte equality, so both sides always come from one image: an operator checkout at a newer revision cannot break a tenant whose image is older. The overlay changes on disk only together with the units that use it. The task cannot rely on owner UID `0` appearing correctly under rootless `keep-id`, so the launch contract passes the rendered file's SHA-256; setup requires that exact digest and mode `0444` before validating the route. Host-side root ownership, the read-only bind, and regeneration still apply. Study Notes and SSH-agent mounts are off in v1.

Before readiness, the effective-composition gate requires the exact package/row allowlist and final overlay values without evaluating `!!js`, zero loader warnings, and no missing, skipped, or unresolved bundle. The profile `package.json` must be byte-identical before and after the dump and after actual readiness. The real production entrypoint must also report fresh-session `permission/preset=workspace-write`, `sandbox/mode=workspace-write`, and `approval/policy=ask`, plus full built-in bwrap/Landlock enforcement, successful workspace and `/tmp` writes, and a denied escape. `SANDBOX_UNAVAILABLE`, partial enforcement, an unconfined fallback, or model-key disclosure through an enabled reader prevents acceptance.

LunarDepth's sandbox confines file effects only; it is not a network boundary. The per-tenant `lw-egress-<tenant>` nftables allowlist is the only boundary against a compromised agent. It admits the configured model endpoint and explicitly approved job hosts, not npm, DeepSeek account services, telemetry, public fetch/search, model catalogs, or update services. A missing, malformed, or unresolvable LunarDepth backend fails locally with status 4 rather than silently omitting its target.

The v1 task protocol deliberately has no credential/environment grants, cron, steering, resume, LunarWing tool proxy, or follow-up `task_prompt` capability; unsupported frames are rejected rather than silently discarded. The daemon's ordinary `user_id`, string metadata, conversation history, and empty environment map are accepted. History is bounded at the harness's own caps, 50 messages, 10,000 UTF-16 code units per message and 50,000 in total; the lane overlay sets the harness to those caps and the bridge adapter enforces the same bounds, so every history the daemon sends at its default limits fits, and one above the caps gets an explicit error result, never truncation; a non-empty environment or credential grant returns an explicit error `task_result` without disconnecting. There is no tunnel, relay, pairing, public share, web UI, non-loopback harness, remote plugin, self-update, or third-party telemetry path. The root-owned `dsh` refusal wrapper is only naive-use protection: direct Node invocation can bypass it. The unpublished loopback harness, immutable configuration, host listener audits, and egress filter are the real boundaries.

### WI#692 upstream review at 0472d115e

The full `da06c33b2091546dc38c61b95452ce27a4ce32d5..0472d115e5297093f249c222639431ba8ff0bb78` diff (40 commits, 66 files) was reviewed, including source, configuration, tests, SDK, and documentation. Its exposure and publication dispositions are:

- **Gateway routing:** upstream adds a TensorZero provider and `DSH_MODEL_GATEWAY*` expressions to the base and ACP defaults, plus `TENSORZERO_*` endpoint/key reads there and in `sdk-minimal`. The lane replaces the complete `llm-pi-ai`, `agent-default-model`, and `lunarwing-worker` rows, so its effective composition contains only the explicitly rendered provider, literal `baseURL`, `LUNARDEPTH_API_KEY`, and selected model: no `baseURLEnv`, upstream selector expression, or `TENSORZERO_*` read survives. Task setup strips those variables and their selectors. The Python SDK's new route selection is not a worker entrypoint, and WI#357 egress enforcement is unchanged.
- **Profile schema migration:** the pinned `initProfile` now emits schema `1`. Current v1 manifests return before migration's file lock and atomic write. Its `AsyncLocalStorage` lease is process-local; `package.json.lock`, record-derived takeover claims, and random temporary siblings can exist only beside the runtime manifest during an actual migration. Wholesale profile regeneration removes planted versions and all such residue before either the dump or real boot. The three-point manifest hash gate remains mandatory.
- **Listeners and tests:** the new gateway test's HTTP server binds an ephemeral loopback port in test code only; it is not a production listener, and test directories are pruned from the deployed closure. ACP and SDK routing changes do not add a worker listener or change the authenticated loopback-only `lunarwing-worker` transport.
- **Other exposure surfaces:** the diff adds no tunnel, relay, pairing, session-sharing, telemetry, DeepSeek account, remote-plugin/MCP, settings/HMR, self-update, public-fetch, or public-search implementation. The lane's existing whole-row disables for web UI, fetch/search, OTel and DeepSeek session upload, direct DeepSeek, plugin managers, settings/config editing, and HMR remain required. The model-key reader and programmatic-execution disables are unchanged.
- **Build inventory:** source package `0.2.1-alpha.1`, Node `22.23.4`, pnpm `11.7.0`, the Debian snapshot, `pnpm-lock.yaml`, toolchain guard, deployment script, native sandbox inputs, and both ancestry markers are unchanged. The pin and schema inventories move together; the real build must still prove the frozen lock, deployed closure, and network-isolated smoke.

Local verification produced rootless candidate `sha256:5555282843d259037f5fee643ab1b5601dbe211b1ee3fd9e6af2e69e438da209`. Its pinned toolchain and frozen-lock checks, 35 focused upstream worker tests, schema-v1 template generation, three-point manifest gates, and network-isolated split-role smoke passed. The generated template declares schema `1` with manifest SHA-256 `826442644989efd99c074be91906710e3eb7f1c1d0a3c18f909014ef87387721`; image-config and exported-rootfs verification passed. Two further real restarts discarded a planted future-schema manifest, writer-lock/takeover/temp files, a hostile `.env` and module, preserved session data, and left the runtime manifest byte-identical to that template.

These are source-review and local rootless results, not claims of protected publication or live gateway inference. The protected candidate/rebuild digest match, protected out-of-band exposure verification, CRITICAL scan, and disposable-tenant TensorZero smoke remain required on the exact head.

### WI#1168 application-side ws assessment (GHSA-37g9-w4hg-h9qr) — repin landed

The v2.2.5.0 crate audit (WI #1156) measured `ws 8.21.0` at
`/opt/lunardepth/node_modules/ws/package.json` in the LunarDepth worker image.
It is a **separate copy** from the two bridge copies under `/app/scripts`
(both `8.21.1` before this item, `8.23.2` after it), it comes from the upstream
`deepseek-harness/pnpm-lock.yaml`, and **the bridge locks cannot change it**.
This section records the application disposition independently of the bridge
bearer checks, as WI #1168 requires.

**Reachability: reachable, not a transitive non-issue.** At the pinned
`30dd277ec`, `deepseek-harness/packages/api/lunarwing-worker/src/server.ts:37`
constructs `new WebSocketServer({ noServer: true, maxPayload: options.maxFrameBytes, ... })`
and that package is deployed into the image by
`build-exe-for-python-sdk.ts --deploy-to=/opt/lunardepth`. The advisory's
mechanism is a server-side unbounded automatic pong, so the shipped shape
matches. The package declares `ws: ^8.21.0` directly in both
`packages/api/lunarwing-worker/package.json` and
`packages/bundle/lunarwing-worker/package.json`; the lock resolved `8.21.0`
for every importer, the `openai@6.40.0` optional peer, and the
`@earendil-works/pi-ai@0.87.1` peer suffix.

**Mitigations present, and their limits.** `server.ts:114` calls
`validBearer(request.headers.authorization, this.options.authToken)` and
rejects the upgrade with 401 before `handleUpgrade` at `:122`, so no socket
exists unauthenticated; `maxPayload` is set from `options.maxFrameBytes`. The
bind is container-loopback (`127.0.0.1:19091`) behind the task-runner Unix
socket, and only the bridge publishes anything. **Neither the bearer check nor
the frame cap bounds the pong path**, so the exposure is not zero — but it is
not an unauthenticated internet-facing DoS either. This is why the item is
Medium for the bridges and the application copy is still a HIGH advisory with
real reachability.

**Fix (upstream, merged).** [lunardepth !52](https://git.lunarwing.org/lunarwing/lunardepth/-/merge_requests/52)
adds a `pnpm` override `ws: 8.23.2` — the same shape as the existing
`cross-spawn: 7.1.2` pin — and regenerates the lock at `55bae6355c5da12974083495f397da4e7aa63805`.
`ws@8.21.0` is gone from the lock entirely. Verified with pnpm `11.7.0`:
`pnpm install --frozen-lockfile` leaves `pnpm-lock.yaml` byte-identical
(sha256 compared before and after) and the tree resolves
`node_modules/.pnpm/ws@8.23.2` only. `8.23.2` is outside the affected range
`>=8.0.0 <8.23.0` and was published 2026-12-09, so the 24-hour rule holds.

**The repin has landed.** `LUNARDEPTH_REF` now points at
`8f89753706848b079ed39820c8e6f49ec3fe456e` — the reviewed merge commit of
lunardepth!52 on upstream `master` (parents `30dd277ec…` and `55bae6355…`,
merged 2026-12-14T03:40:57Z), which is upstream `master` HEAD. All twelve
literal occurrences in the nine non-documentation files moved together:
`lunardepth4lunarwing/Dockerfile` (`ARG LUNARDEPTH_REF`),
`.gitlab/scripts/build-worker-image.sh` (`source_ref` and `build_args`),
`.gitlab/scripts/validate_config.py` (the `LUNARDEPTH_REF` expectation and the
`source_ref=` check), `.gitlab/go/dockerfile-parse/lunardepth.go` and its test,
`lunardepth4lunarwing/scripts/{exposure_policy_assert.py,image_config_policy.py,image_config_policy_test.py,runtime_smoke_entrypoint.sh}`
(the smoke entrypoint carries it twice), plus
`lunardepth4lunarwing/{AGENTS.md,README.md}` and this file's provenance section.

**Checked at the new pin.** Both ancestry markers remain merge bases of
`8f8975370…` (`17aef23e05cc…`, `8c610180c84a…`). Source package version stays
`0.2.1-alpha.1`, `packageManager` stays `pnpm@11.7.0`, and the declared engine
range stays `^22.19.0 || >=24.0.0`, so the WI#1312 move to Node `24.24.0` needs no
LunarDepth source change — the Node
move belongs to #1159, not here. The merged `deepseek-harness/pnpm-lock.yaml`
has SHA-256 `10536544972425310a35f204e92fcb8f9d2f19a6e922c473c98d3c9d85de90b3`
(replacing `fc1ca6d29df3bd15052cb7114b875314e6299036dfa25438c9978d991beba033` at
`30dd277ec…`) and every `ws` row resolves `8.23.2` — the package row, the
`openai@6.40.0` optional peer, and the `@earendil-works/pi-ai@0.87.1` peer
suffix. `8.21.0` and `8.21.1` are gone from the lock.

**Verification still required on the protected build.** Inspect the rebuilt
image's `worker-sbom.cdx.json` by package **and path**, including
`/opt/lunardepth/node_modules/ws` and both `/app/scripts/node_modules/ws`
copies, and check the full `8f8975370…` revision in the standalone job
artifact's `source_ref` **and** inside the exported rootfs
`/opt/lunardepth/worker-inputs.sha256` — the two `worker-inputs.sha256` files
differ, and the source package version is identical on both sides of the bump.
Save the candidate inventory before the two-day artifact expiry
(`.gitlab/ci/containers.yml:485–497`). `.gitlab/ci/containers.yml:166` fails
only on CRITICAL, so a HIGH advisory can coexist with a green scan.

### WI#1008 bump to 30dd277ec (cross-spawn 7.1.2; npm removed from the runtime stage)

`worker-lunardepth-scan` failed its Trivy CRITICAL gate on CVE-2026-137199
(`cross-spawn` 7.0.6, command injection on Windows when spawning batch files),
and the advisory was new, not the package. The image carried two copies:

| Path | Source | Disposition |
|---|---|---|
| `/opt/lunardepth/node_modules/cross-spawn` 7.0.6 | the app lockfile at the old pin | fixed upstream in **lunardepth!51** and picked up by the pin bump |
| `/usr/local/lib/node_modules/npm/node_modules/cross-spawn` 7.0.6 | npm 10.9.9 bundled in `node:22.23.4-bookworm-slim` | npm deleted from the runtime stage (unchanged at `node:24.24.0`, which bundles npm 11.21.3 with no `cross-spawn` at all — the removal is now defense in depth) |

The floor is **7.1.1** (6.0.8 on the 6.x line): 7.1.0 fixes the CVE, but
GHSA-w3gc-668g-rf8f bypasses that fix. The new pin is
`30dd277ec10e23ef628b43742e9607f3b44989d5` — the merge commit of
lunardepth!51 on upstream `master`, carrying the
`cross-spawn: 7.1.2` override and its `minimumReleaseAgeExclude` entry, with a
regenerated lockfile (one package, six dependent edges; nothing else moved).
Both required ancestry markers are ancestors of the new pin, the wi902 test
patch still applies cleanly, and `scripts/check-toolchain.mjs` passes at it.

**npm decision: remove, not upgrade.** Neither runtime role invokes a package
manager (the closure is materialized at build time and the runtime launches
built artifacts), so the runtime stage now deletes
`/usr/local/lib/node_modules/npm` and the `npm`/`npx` binaries. Upgrading to
npm >= 11.9.0 would also clear the advisory (its tarball bundles no
`cross-spawn`), but it would add a registry fetch and a package manager to an
egress-limited runtime for no benefit. corepack stays; it ships no
`cross-spawn`. `scripts/assert_cross_spawn_fixed.py` now fails the build on any
`cross-spawn` below the floor under `/opt/lunardepth`, `/app`, or
`/usr/local/lib/node_modules`, and `exposure_policy_assert.py` requires both the
npm removal and that assertion. No `.gitlab/trivy-ignore` entry was added.

### WI#894 bump to ca905dfe5e (test deadline only)

`0472d115..ca905dfe5e998ebcac29f5c57b5ea04108498468` is one test-only commit on the previous pin; the upstream lane does not merge it yet, so the pin is a reviewed branch head, not `master`. `deepseek-harness/packages/api/lunarwing-worker/tests/task.spec.ts` was the whole diff: its shared `request()` helper gave every task `timeoutMs: 1_000`, which `src/task.ts:90` arms as a wall-clock `setTimeout`. Only "enforces the task deadline" intends to reach the deadline (it sets 10 ms); the other tests expect success, a provider error, or a cancellation, so on a loaded runner they hit the 1000 ms deadline first and returned `timed_out` / `Task exceeded 1000 ms`. A failed test fails the image build (Dockerfile line 73), and the candidate and its clean rebuild each run the suite, so one slow test turned three master jobs red (WI#894 jobs 201172 and 208652).

The fix raises the shared default to `timeoutMs: 30_000` — above vitest's 5 s test timeout — and drives the deadline test with fake timers: `MockAdapter.entered` resolves when a model request is in flight, and only then does the test advance 10 ms and assert `timed_out` with the partial output. Only "enforces the task deadline" can observe the deadline. Mutation check: replacing `this.cancel('timed_out')` with a no-op in `src/task.ts` fails exactly that test (4 passed, it times out at 5 s). Under CPU contention (suite pinned to one core beside 24 busy loops) the file passes with the fix; the previous spec failed the same way with `Task exceeded 10 ms` and `output: ''`.

Bump checklist dispositions: the diff adds no exposure or publication surface (test file only), the source package stays `0.2.1-alpha.1`, and both ancestry markers `17aef23e05cc` and `8c610180c84a` remain ancestors. The lockfile, toolchain, Debian snapshot, native inputs, and profile template are byte-identical, so `PROFILE_SCHEMA_VERSION=1` does not move. Every inventory moved together: `lunardepth4lunarwing/Dockerfile`, `.gitlab/scripts/build-worker-image.sh` (source_ref and build_args), `.gitlab/scripts/validate_config.py`, `.gitlab/go/dockerfile-parse/lunardepth.go` and its test, `lunardepth4lunarwing/scripts/{exposure_policy_assert.py,image_config_policy.py,image_config_policy_test.py,runtime_smoke_entrypoint.sh}`. The protected candidate/rebuild digest match, out-of-band exposure verification, and CRITICAL scan remain required. `worker-lunardepth-candidate` can be started on a protected default-branch push or release tag, not an MR pipeline.

### WI#902 build-only test timeout backport

The worker image build sets `DSH_COVERAGE_TEST_TIMEOUT_MS=90000` only for the focused Vitest run, matching LunarDepth's shared-runner CI default. The builder applies `lunardepth4lunarwing/patches/wi902-worker-test-timeouts.patch` to the pinned checkout: cancellation waits up to 30 s for the model request, the profile ready/pong polls use the existing profile wait budget of 20 s, and non-deadline task fixtures use 120 s so their timers do not preempt Vitest. The 10 ms fake-timer deadline test is unchanged. The patch is a hashed CI build input; it changes only test files and leaves the source pin, lockfile, profile schema, and runtime deadlines unchanged.

Local verification used the pinned checkout and Vitest 4.1.8 (Node 24.21.0). All 35 worker tests passed. Delaying the cancellation mock by 5,500 ms before it records the model request let all five `task.spec.ts` tests pass, with the cancellation case taking 5,863 ms. Running that case alone with the default Vitest budget failed at the 5 s limit; keeping the raised budget but restoring the default `vi.waitFor` failed the request-length check. Removing the timer registration from `src/task.ts` in the scratch checkout failed only the deadline test, using a 5 s Vitest watchdog for that negative run. These checks do not replace the MR pipeline or the manual `worker-lunardepth-candidate` on the first master pipeline carrying the change.

### Ports, rollout, and rollback

Registry v18 reserves `52000–52999`, allocating `lunardepth_wss` and `lunardepth_health` in two-port blocks. `workers.lunardepth` remains false unless selected; migration does not renumber existing tenants or expose the internal `19091` listener. Both the systemd user-manager path and the OpenRC path are implemented in mt-admin. Only the OpenRC path has run on a live tenant so far; the systemd path is covered by harnesses with stubbed starts.

```bash
sudo ic/scripts/lunarwing-mt-admin.sh build-lunardepth-worker --no-cache
sudo ic/scripts/lunarwing-mt-admin.sh start-worker <tenant> lunardepth
sudo ic/scripts/lunarwing-mt-admin.sh worker-listeners <tenant>
sudo ic/scripts/lunarwing-mt-admin.sh worker-egress <tenant>
sudo ic/scripts/lunarwing-mt-admin.sh worker-smoke <tenant> lunardepth
sudo ic/scripts/lunarwing-mt-admin.sh stop-worker <tenant> lunardepth
```

The build produces a candidate image ID, exports and inspects that immutable image out of band, and only then tags the selected worker image. Nothing that reads the candidate runs as root: the TypeScript compile step and the verifier run as `nobody`, the verifier with an isolated interpreter and a cleared environment on a private snapshot of the lane, as the opencode2 lane does. Image ID, overlay, task environment, and split-launch contract changes recreate the pair. `build-tenant --with-lunardepth`, `build-all --with-lunardepth`, and `upgrade-tenant` use the same lane; pre-stop `build-worker-candidates --enabled --target <ref>` leaves the running tenant untouched if a candidate fails.

The export verifier's link rule is type-aware (WI#739). A tar **hard-link** member is a second name for an inode already carried by the same archive, so it cannot redirect a read or a write outside the carried tree the way a symlink can; exporters write it whenever two paths share an inode, and `pnpm`'s content-addressed store gives identical files of different packages one inode on a filesystem without reflinks. The verifier therefore accepts a hard-link member only when its target is an **earlier regular member beneath the checked roots**, and checks the member's own owner, mode, and name like any other. Every symlink stays rejected; a link whose target lies outside `app/` and `opt/lunardepth*`, a link to a member that is not a regular file, and a link naming a path not yet seen stay rejected. The accepted shape adds no path whose bytes are not already in the closure, so the gate's object is unchanged: an archive that differs only by being flattened by its exporter now verifies, while nothing that could point the closure at content outside the archive gets through. `verify_exposure_out_of_band_test.py` pins the accepted shared-inode shape and each rejected one.

The cause is the dependency import method, and it is filesystem-dependent. Measured with `pnpm@11.7.0` and `--config.node-linker=hoisted` (the lane's deploy shape) on this host: a store on btrfs, where the default `auto` method can clone, leaves `0` files with a link count above 1; the same install with `--config.package-import-method=hardlink` leaves `839`; and the same default-`auto` install with the store on ext4, which has no reflinks, also leaves `839`. The links survive `COPY --from=builder` (a two-file probe built through podman shows `links=2` with one inode in the final stage), so the final image carries them unchanged. On this Gentoo host the promoted image's closure has `find /opt/lunardepth -type f -links +1 | wc -l` = 0 and its `podman export` archive has no closure link member, while the Arch/systemd host's ext4 store produced `links=275`; that differential is the image, not the exporter. Exporters keep hard links: `podman export` writes the second and later path of a shared inode as an `h` member (five from this image's base layers), as BuildKit's `type=tar` export does (three from CI's base layers).

The production closure is locked twice: the workspace install uses `pnpm install --frozen-lockfile`, and an exact-block transformation of the pinned build script replaces its legacy live-registry deploy with pnpm's shared-lockfile deploy (`--frozen-lockfile`, injected workspace packages, and `minimumReleaseAgeStrict=true`). `pnpm-workspace.yaml` and its `minimumReleaseAgeExclude` list must not change. After deployment, the lane rejects every installed external `name@version` absent from `pnpm-lock.yaml`, checks workspace versions against the lockfile's importer manifests, and records the sorted inventory hash as `LUNARDEPTH_DEPLOYED_PACKAGES_SHA256` in `worker-inputs.sha256`. Five-digit directory/file modes clear inherited set-ID bits, and the final build assertion rejects any residual set-ID or write bit under `/app`, `/opt/lunardepth`, or `/opt/lunardepth-templates`.

`promote-worker-images <tenant>` records each prior and promoted image ID before promotion. `restore-worker-images <tenant>` re-tags the prior ID without rebuilding after a failed upgrade only while `latest` still has that promoted ID; it warns and preserves a later promotion by another tenant. Retain the rollback record until the complete upgrade succeeds. Restart the pair after restoring and repeat listener/egress/smoke checks. Rollback requires matching lane scripts, mt-admin modules, units, configuration, and IPC contract. It must not rename or adopt an older writable IPC volume, erase the workspace, or print a rollback token or model key. A pruned old image cannot be restored from its record and is an explicit failure, not a claimed rollback.

### Publication and version-bump checklist

MR source/policy jobs do not receive publication credentials. Protected `worker-lunardepth-candidate` must produce an immutable candidate, run the real split-role smoke, export `lunardepth-rootfs.tar`, and match an uncached clean rebuild's whole-image digest. `worker-lunardepth-exposure-verify` independently validates tar ownership/modes and full image config, while `worker-lunardepth-scan` applies the CRITICAL vulnerability gate to the exact candidate digest. Manual `worker-lunardepth-promote` publishes that verified digest as `$CI_COMMIT_TAG-lunardepth`, never a rebuilt or `:latest` image. It hard-needs candidate, exposure verification, scan, `worker-exposure-policy-guard`, and the BuildKit parser guard. Local tests and an MR pipeline do not substitute for those protected or live acceptance gates.

Candidate artifacts (including the rootfs tar) expire after **two days** (WI#791; they were most of the project's GitLab storage). Play a manual promote from the pipeline that produced its candidate, inside that window. If the artifacts are gone, re-run the candidate and then the scan first — promotion never rebuilds. Full retention rules: [`CI_ARTIFACT_RETENTION.md`](CI_ARTIFACT_RETENTION.md).

For every LunarDepth version or security-input bump:

1. Review the complete upstream diff for new exposure/publication surfaces and record the disposition of tunnels, relays, pairing, sharing, web listeners, public fetch/search, telemetry, DeepSeek account routes, remote plugins/MCP, settings/HMR, and self-update. Keep WI#357 egress enforcement unchanged.
2. Move the canonical full `LUNARDEPTH_REF`, both required ancestry checks, source version, and every CI/build inventory together. Re-run toolchain and frozen-lock gates; never accept a moving ref.
3. Re-audit every complete overlay row, package `name`, explicit `disabled` value, permission/preset, and unsupported capability. Re-check that `tool-fs-search`, programmatic execution, and any unsandboxed model-key reader cannot expose the **task-visible model key**.
4. **The profile template and `LUNARDEPTH_REF` move together.** Regenerate it with the pinned `initProfile`; inspect `PROFILE_SCHEMA_VERSION`, every profile writer/migration path, and the before-dump/after-dump/after-readiness hash invariant. Replace `unversioned` only when that exact pin exports the schema.
5. Re-prove full built-in sandbox enforcement, `/tmp` and workspace writes, a denied escape, fresh-session policy events, lower-layer regeneration across two restarts, and no hostile `.env`, module, or profile-manifest persistence. Do not replace a failed real entrypoint smoke with source-only tests.
6. Reconcile Node, pnpm, Debian snapshot, runtime/toolchain, lane input, parser, image-config, and deployment inventories. Keep the two production worker packages resolvable from the materialized closure.
7. Require the protected candidate/rebuild digest match, out-of-band exposure verification, and CRITICAL scan on the exact head before immutable promotion. Exercise mt-admin candidate promotion and image-ID rollback, both init systems, real daemon dispatch, and one tenant-approved TensorZero inference before claiming live acceptance; repeat with TensorMoon when an endpoint is available.

## OpenCode 2 Worker (opencode2)

The OpenCode **2** lane, run as a separate external worker per
`docs/plans/history/OPENCODE2_EXTERNAL_WORKER_PLAN.md`. v1 stays the default and
keeps its v1.19.6 pin (v1.18.25 was the last dispatch-verified release; see
the known issue above); v2 is opt-in per tenant until upstream's patch
stack settles. Do not configure both lanes on the same
tenant during the transition (agent routing confusion — plan §5).

**Dockerfile:** `opencode2.4lunarwing/Dockerfile` — pinned to
**v2.7.0** at reviewed full commit
`0bca64a044e2313bc4120aabb9b7eef995dcee1c` (WI#1312 moved v2.5.1→v2.7.0; WI#1159 moved v2.4.4→v2.5.1; WI#1031 moved v2.4.3→v2.4.4; WI#984 moved v2.4.2→v2.4.3; WI#947 moved v2.4.1→v2.4.2; WI#609 moved v2.2.6→v2.2.7; WI#427 boundary crossing
first crossed at v2.0.32/`843a6c514e606b436a7fe713422ace0a93ad3d61`); the v2 bridge uses
`@opencode/client` (promise API) instead of `@opencode-ai/sdk`, and the
v2 config file is `config/opencode2.json` (`providers` map,
`settings.baseURL`, `package`). Container UID/GID is **10003**
(opencode 10001, kimi 10002) so both opencode lanes keep separate
userns identities on one host.

**Headless build (WI#1331).** The builder stage runs
`bun run build -- --single --skip-web-ui`. At the v2.7.0 pin
`packages/cli/script/build.ts` always calls `buildAppArchive()`, and
`packages/cli/script/app-assets.ts` requires a built Rune Web bundle
(`packages/desktop/target/web`, four assets: `index.html`, `boot.js`,
`app.js`, `app_bg.wasm`) unless it is told to skip it — so the previous
`--single`-only invocation aborted the first protected master build after
!3617 (candidate 294582, builder step 18/19) with `Rune Web bundle not
found at /build/opencode/packages/desktop/target/web`, before any binary,
candidate digest or filesystem export existed. `--skip-web-ui` selects an
empty app archive before that lookup; nothing builds or fetches the desktop
artifact. The worker talks to the headless server through the SDK and never
serves the browser interface, so the empty archive is the correct profile.
`.gitlab/go/dockerfile-parse` pins the exact command (`guardedBuild`) and
refuses any other `RUN` whose argument list starts `bun run build -- --`
with a headless diagnostic; the client package's own `bun run build` has no
`--` and stays allowed. Version injection, deterministic bundling
(`prepare_reproducible_build.py`), the v1 lane's defaults and every worker
isolation control are unchanged. The protected candidate, uncached-rebuild
digest match, SSH probe, negative control, scan and independent verification
still have to run on the corrected tree.

OpenCode 2 **image builds require Podman >= 4.5.0** (the first release
vendoring Buildah 1.30.0, which added inline `RUN --network`; Podman 4.4.4
still vendors Buildah 1.29.0). This is independent of the >= 4.6 Quadlet
supervision floor: older hosts may keep running existing worker images, but
must upgrade their builder before rebuilding this lane. The mt-admin
preflight rejects an older or unreadable Podman version before any image
prune/build. Docker builds require **BuildKit with buildx installed**; mt-admin
rejects `DOCKER_BUILDKIT=0` and explicitly sets `DOCKER_BUILDKIT=1` for the
build. The legacy Docker builder cannot parse the per-RUN isolation flag and
is unsupported. `upgrade-tenant` also runs this floor check **before it
stops the tenant** (WI#456): `build_tenant` rebuilds pebble/opencode/kimi
first, so on a below-floor host the opencode2 gate used to fail only after
every lane was already down. The probe is `opencode2_builder_supported`
(non-dieing; `build_opencode2_worker` and the upgrade preflight both consume
its reason), so the refusal names the operator action and states the tenant
was not stopped. Both stop paths enforce it: mt-admin's own
`upgrade-tenant` before `stop_tenant`, and `stop-tenant-for-upgrade` — the
boundary `ic/scripts/upgrade-tenant.sh` uses before it runs `build-tenant`
(run-284 review SR-1) — so the external wrapper cannot bypass the check.
This covers only the opencode2 floor; a kimi/pebble build failure after the
stop can still strand a tenant, tracked as WI#527. Sources: Podman
[v4.5.0 go.mod](https://github.com/containers/podman/blob/v4.5.0/go.mod) and
[v4.4.4 go.mod](https://github.com/containers/podman/blob/v4.4.4/go.mod).

**WI#527 — upgrade build ordering and convergence.** The upgrade no longer
stops first and rebuilds second. Both paths check out the target and build
every *selected worker image* to a per-tenant candidate tag
(`lunarwing-worker-<lane>:wi527-<tenant>`) **while the tenant still runs**, then
stop, build only the daemon/bridge/WASM, and promote the candidates to
`:latest` once the target daemon exists. Consequences:

- A worker-lane build failure is a no-op for a running tenant: the clone is
  returned to its recorded position (branch or detached HEAD, and a pre-upgrade
  stash is popped back), the candidates are discarded, and the error says the
  tenant was not stopped. The only post-stop build is the daemon, bridge and
  WASM — no worker lane is rebuilt after the stop, on either path. The external
  wrapper's live path runs `build-tenant --with-wasm --require-wasm` after the
  stop and asks for every *enabled* lane as a candidate
  (`build-worker-candidates <tenant> --enabled`, `--with-pebble` still
  available as an explicit opt-in), so the restarted daemon is always the newly
  built one and no enabled lane silently keeps its previous image.
- Every pre-stop exit on the wrapper path now puts the clone back and pops the
  pre-upgrade stash — including a DarkIRC refusal and a failed `git fetch` /
  `git checkout`, not only a candidate-build failure — and a candidate-build
  failure also discards the partial candidate images and lane record, so a
  later manual promote cannot promote images built from the checkout that
  failure reverted (run-300 TO-4).
- `build_tenant` records each completed stage (`daemon`, `bridge`, `wasm`) to
  a root-owned marker file in the tenant lifecycle lock directory
  (`/run/lunarwing/mt-admin/locks/<tenant>-build-stages` by default; WI#762), never in
  tenant-writable state; the directory is created with the same hardened
  no-symlink, root-owned 0700 sequence as the lifecycle locks. Each run starts
  with a `start` sentinel, so "nothing built yet" is distinguishable from an
  unreadable marker. Post-stop convergence classifies the failure by that
  marker, never by matching die prose: before the daemon stage the previous
  build is restarted in place; once the target daemon was built a restart would
  run the *new* binary and apply the target's migrations, so the previous
  commit is rebuilt before starting (non-strict WASM: a broken WASM toolchain
  must not block restoring a binary whose artifacts are already installed), and
  if that fails the tenant is reported **stopped** with explicit rollback
  commands — never as "restored". A missing, unreadable or unknown marker is
  treated as past-the-daemon (fail closed) on both paths (run-300 TO-7 closed
  the wrapper's missing-marker read as "none").
- **WI#1283 — recovery after a failed `stop-tenant-for-upgrade`.** The
  root-only `last-stop-phase <tenant>` command reads the latest phase from
  `/run/lunarwing/mt-admin/locks/<tenant>-stop-phase`. The external wrapper
  holds the lifecycle and applicable DarkIRC writer locks through recovery.
  It supplies an attempt ID to both commands so an initialization failure
  cannot reuse a previous run's marker.
  - `start`: mt-admin began checking prerequisites (worker selection,
    opencode2 builder floor, LunarDepth preflight, DarkIRC scope ID and
    `migration-ready`). It checks every managed lane again at this boundary.
    An unreadable selection after the candidate build causes a refusal.
  - `refused`: a prerequisite rejected the upgrade. mt-admin records this
    before releasing the writer lock and returning **20** (`EXIT_STOP_REFUSED`).
    If the command exits early or gets interrupted during cleanup, the
    wrapper also accepts this attempt's `start` or `refused` as evidence
    that it never called `stop_tenant`. It discards the worker candidates,
    restores the checkout and stash, and leaves services and promoted
    images untouched. Check the tenant's current state with `status <tenant>`.
  - `started`: mt-admin committed to the stop before the first service
    action. A partial stop follows the usual build-stage recovery path.
  - `unknown`: the marker is missing, unreadable, malformed or belongs to
    another attempt. The wrapper keeps the same recovery path as `started`.
    If the **build stage** is also unavailable, or is unknown after a partial
    stop, the wrapper skips automatic restart and directs the operator to
    `status <tenant>` before manual rollback. Neither the installed daemon
    version nor the tenant's running state has been verified.
- `promote-worker-images <tenant>` re-runs a promotion that failed after the
  daemon build: already-promoted lanes are skipped, the rollback file keeps the
  **first** pre-promotion `:latest` ID and the promoted candidate ID per lane
  (so a re-run never records an already-promoted candidate as the old image),
  and the lane list is updated per lane, so a re-run only promotes what remains.
  `restore-worker-images <tenant>` re-tags the old ID only while `latest` still
  has the recorded promoted ID; if another tenant promoted in between, it warns
  and leaves that tag unchanged. Both upgrade paths call it on a failed upgrade,
  and it is printed in the wrapper's rollback steps. A rollback is only reported
  when the re-tag actually succeeded. The record is cleared by
  `clear-promote-rollback` only when the **whole** upgrade has succeeded
  (both paths), and a new candidate run discards any record from an earlier
  run, so a later failure can never re-tag a lane to an image this run never
  had. `build-worker-candidates` and `promote-worker-images` serialise with a
  running upgrade by **holding** the tenant upgrade lock for the whole verb
  (a bare preflight was a check-then-run race); when they run inside the
  upgrade wrapper's own locked boundary they reuse the inherited descriptor
  instead of re-flocking — a second open-file description would deadlock
  against that parent, which was the run-300 TO-1 blocker.
- Worker `:latest` tags are also shared per runtime and are not revision
  ordered. A candidate built for a tenant at an older target can therefore move
  a lane's shared tag backwards to that older reviewed definition. The rollback
  ID guard prevents accidental cross-tenant rollback overwrites; it does not
  reject an intentionally selected older candidate.
- A pebble candidate keeps the toolchain profile of the `:latest` image it will
  replace (the image's `org.opencontainers.image.toolchain-profile` label), so
  an upgrade no longer downgrades an operator's fat (`--with-toolchains`) image
  to slim. The fat build's staging tag is derived from this build's output tag
  (`<output-tag>-candidate`), so two concurrent builds cannot retag each
  other's image between the smoke gate and the final retag.
- The post-stop build log is a root-only `mktemp` file under `${TMPDIR:-/tmp}`
  that is kept on failure (`build log: <path>` in the error). It is not pruned
  automatically; on a long-lived host the operator should clear `/tmp` of
  `lw-upgrade-build.*` files. Candidate tags are removed on the success path
  and by `cleanup_candidate_workers` on the pre-stop failure path; a lane whose
  `rmi` fails stays in the lane file (visible to `cleanup-worker-candidates
  <tenant>`, which retries it) and never affects the running lanes, which still
  point at `:latest`. `last-build-stage` and `reset-build-stage` require root,
  because the marker (and the candidate lane list) live in the root-only lock
  directory and are not persistent across a reboot.

```bash
cd opencode2.4lunarwing
# The final --image-filesystem assert anchors the installed wrapper against
# the checkout's scripts/opencode-exposure-guard.sh digest (WI#357 GJ-3a,
# WI#425): a manual build must forward it or the image fails fail-closed.
# Recompute it after any wrapper edit:
#   sha256sum scripts/opencode-exposure-guard.sh
DOCKER_BUILDKIT=1 docker build \
  --build-arg LUNARWING_WRAPPER_SHA256=e349e842ba843e068fe4b14d1c63e3d87ea33c8a4079710b18e0bc483a5a9a2e \
  -t lunarwing-worker-opencode2:latest .

# Select the worker per tenant, then build the shared image via mt-admin
sudo ic/scripts/lunarwing-mt-admin.sh add-tenant <name> --with-opencode2
sudo ic/scripts/lunarwing-mt-admin.sh build-opencode2-worker

# Or build the shared image as part of a per-tenant build
sudo ic/scripts/lunarwing-mt-admin.sh build-tenant <name> --with-opencode2

# Include Rust, Go, and C/C++ compilers for build/test jobs
sudo ic/scripts/lunarwing-mt-admin.sh build-opencode2-worker --with-toolchains
```

CI publication matches the other workers: on protected release tags and
protected default-branch pushes, `worker-opencode2-candidate` builds the
image through `.gitlab/scripts/build-worker-image.sh opencode2` (same
reproducible-candidate + clean-rebuild digest contract), `worker-opencode2-scan`
runs the Trivy CRITICAL gate + SBOM, and `worker-opencode2-promote` publishes
the immutable `$CI_COMMIT_TAG-opencode2` tag. `ci-config` cross-checks the
`OPENCODE_VERSION`/`OPENCODE_REF` ARG defaults against the build script's
opencode2 case block — including its provenance `source_ref` — and the Rust
toolchain pin.

The opencode2 worker applies a checked build-profile patch to the pinned
upstream CLI script: `splitting: false` and `bytecode: false`. This avoids
split-chunk identifiers and ahead-of-time bytecode in the shipped executable;
it keeps upstream version injection, plugins, and artifact verification. Bun
parses the bundled source at startup instead, so startup time may increase.
The patch fails if either expected upstream setting is missing or duplicated,
requiring review when upgrading OpenCode. Executable bytes are not rewritten.

The started-entrypoint build smoke sets `WS_STATE_FILE` under
`/tmp/opencode2-runtime-smoke-entrypoint`, removed by its EXIT trap. The bridge
writes a timestamped WebSocket state file; leaving it at the default
`/tmp/lunarwing_ws_state.json` changed the runtime layer digest between the
candidate and clean rebuild (master pipeline #6658). Keep all smoke-generated
state inside the cleaned tree. The smoke creates a marker before starting the
entrypoint and fails closed if anything outside that tree under `/tmp` or
`/var/log/lunarwing` is newer when the checks finish, so a new residue path
fails the smoke step instead of surfacing only at the image digest comparison.

Image self-tests use `/tmp/opencode2-build-tests`, removed by an EXIT trap in
the same Docker `RUN`, and disable Python bytecode writes. The workspace-path
test also removes its own `oc2-ws-*` directory in `finally` for local runs.
These address the two reported sources of opencode2 digest drift: per-build
chunk IDs in the executable and leftover randomly named test workspaces.
The candidate versus uncached-rebuild **whole-image digest comparison remains
mandatory**; a passing binary check alone does not establish image reproducibility.

WI#510 records the v2.1.2 failure from master pipeline 6658: the smoke
residue was layer 29, but the Bun-compiled executable in layer 14 also differed
between candidate and rebuild. The two binaries had 3,293 differing bytes in
a table of per-build 64-bit IDs with stable `C0000xxxx` suffixes despite
identical source inputs. The checked `bytecode: false` / `splitting: false`
profile fixes the older split/bytecode ID class, but that does not establish
the cause of this intermittent recurrence. Two independently fresh local
v2.1.2 builds were byte-identical (`6c41398f...`, path-dependent, not a portable
checksum). WI#510 notes #12550/#12560 record matching binary and smoke layers
on master 6708; the binary cause remains open, not proven fixed by those
passes. Never mask bytes or weaken the whole-image digest contract.

Master 6708 exposed a third cause: candidate and rebuild crossed UTC midnight,
changing the account-creation layer's `/etc/shadow` last-change day. **All five
worker Dockerfiles now declare `ARG SOURCE_DATE_EPOCH=0` before runtime
`useradd` and assert in the same `RUN` that the account's shadow day equals
`SOURCE_DATE_EPOCH / 86400`.** Keep both the stage-local ARG and the assertion;
a later ARG (the old Kimi layout) cannot affect an earlier `RUN`. CI supplies
the source commit epoch; plain builds default to day zero. Shadow-utils encodes
day zero as an empty last-change field; the assertion treats that as zero but
still refuses a missing shadow entry. BuildKit's `rewrite-timestamp` normalizes
metadata, not this file content. The regression
suite `.gitlab/tests/test_worker_reproducibility.py` checks all five scopes and
both task/bridge accounts, executes the shadow assertions with
epoch-boundary/incorrect-day fixtures, and ties every snapshot to CI.
Protected whole-image candidate/rebuild, scan and exposure verification on the
changed tree remain required.

All five worker `DEBIAN_SNAPSHOT` defaults, the sixth
`ic/docker/sandbox.Dockerfile` pin (WI#1062) and `CI_DEBIAN_SNAPSHOT` now use
`20261230T083227Z` (WI#1311). All six are validated against `CI_DEBIAN_SNAPSHOT`
and a `LUNARWING_MT_SANDBOX_DEBIAN_SNAPSHOT` value that differs from it is
rejected, so a refresh must move every pin or fail. Its security indexes still supply patched
`libbrotli1` `1.0.9-2+deb12u1` (Bookworm) and `1.1.0-2+deb13u1` (Trixie),
the versions the earlier `20261105T082236Z` refresh (WI#514) selected to fix
CVE-2026-111497 without a new Trivy ignore; the 2.2.4.0 refresh needed no
change there. The three existing dated ignores were re-verified against these
package indexes and the Debian tracker; their
expiry dates are unchanged. This snapshot does **not** update Node's statically
bundled decoder or establish Bun's decoder status: WI#514 still owns those
base-runtime checks/upgrades and protected scan acceptance. Deployed tenants
need rebuilt images and recreated containers before any image fix applies.

The build-time self-test `RUN` steps also run under a throwaway
`HOME`/XDG environment rooted inside the trap-cleaned `/tmp/opencode2-build-tests`
tree, with `/root/.bun`, `/root/.local`, `/root/.cache`, and `/root/.config`
leak tripwires that fail the build. This is the work-item-#177 root cause fix:
OpenCode 2 appends a line stamped with the wall-clock time and a random run ID
(`timestamp=... run=...`) to `$HOME/.local/share/opencode/log/opencode.log` on
EVERY start — including `opencode --version` — so with the default root HOME
each build baked a unique log file into the runtime layer and the candidate
versus rebuild digests could never match (every opencode2 candidate job since
the lane landed failed the gate, e.g. pipelines #3862 and #3880; the v1 worker
is unaffected because opencode 1.x does not write that log). The compiled
executable itself was verified byte-identical across two patched-profile
builds, so the log was the only nondeterministic content in the image.

On a candidate/rebuild digest mismatch, `build-worker-image.sh` now also
prints a best-effort registry-side diagnosis before failing: it fetches both
pushed manifests with the job's registry credentials (busybox `wget` against
the GitLab `jwt/auth` token endpoint), reports both config digests and layer
counts, and diffs the layer digests — or, when all layers match, the two image
configs — pinpointing the first differing entry from the job log alone, which
is the layer-level comparison work item #177 called for.

Verification (2026-09-18, v2.0.5): built upstream commit
`79169fe966d58fb0e0a5e41133716184a0ab4ca6` with Bun 1.4.2 extracted from the
Dockerfile's pinned amd64 image, using `OPENCODE_VERSION=2.0.5 bun run build --
--single` in fresh build processes. Original-profile binaries differed in 3,295
bytes, including the reported random-prefix `C00000184`-style chunk keys.
Two patched-profile builds were byte-identical (`cmp`), SHA-256
`9f71bc51e6d778b0cceec8626a98d4815f3620e4f928358b403e4895f66baf69`.
This is host-build evidence, not a portable expected image/binary checksum.
The patched executable passed `--version` (`opencode v2.0.5`) and `serve --help`.

v2.0.8 bump (2026-09-19): upstream `packages/cli/script/build.ts` is
byte-identical between v2.0.5 and v2.0.8, so the checked build-profile patch
above applies unchanged; client/schema/protocol SDK changes in
`7673ed6bd6547ee0dcb81aab55f1392fb751d652` are additive against the bridge's
`@opencode/client/promise` usage. Whole-image reproducibility remains
CI-verified per revision.
(2026-10-11 correction, WI#329: this entry's "additive against the bridge's
`@opencode/client/promise` usage" claim was checked against protocol
identifier strings, not the generated promise client — the bridge then called
`session.message.list` / `session.permission.reply`, which never existed on
the promise client at v2.0.8 (WI#320 F7 observed the runtime TypeError at
v2.0.21). Both call paths were corrected in the v2.0.23 entry below.)
Bridge executor, result, workspace-path, build-profile, and study-notes tests
passed; workspace cleanup was also checked with an injected assertion failure.
Full image digest verification remains with CI: local Podman could not unpack
the base image because this account lacks sufficient subordinate UID/GID mappings.

v2.0.11 bump (2026-09-20): upstream `packages/cli/script/build.ts` is
byte-identical between v2.0.8 and v2.0.11, so the checked build-profile patch
above applies unchanged; client/schema/protocol SDK changes in
`9eb6902aaf3c35ce985b67c605a775992249066b` are additive against the bridge's
`@opencode/client/promise` usage — `OpenCode.make`, `session.interrupt`,
`session.execution.{succeeded,failed,interrupted}`, `session.idle`,
`session.message.list`, and `session.text.delta` all confirmed present.
Whole-image reproducibility remains CI-verified per revision.
(2026-10-10 correction, WI#329: this entry's `session.message.list`
"confirmed present" claim was checked against protocol/OpenAPI identifier
strings, not the generated promise client the bridge imports — `session.message`
exposes only `get`, so the method never existed at v2.0.11 (WI#320 F7 observed
the runtime TypeError at v2.0.21). The call path was corrected in the v2.0.23
entry below.)

v2.0.14 bump (2026-09-22): tag SHA `08462140ec0de1e4b17d4a353d8d5827f53cf7b0`
verified against both anomalyco/opencode and sst/opencode remotes. Upstream
`packages/cli/script/build.ts` is byte-identical between v2.0.11 and v2.0.14,
so the checked reproducible-build patch applies unchanged. The generated
promise client (`packages/client/src/promise/generated/client.ts`) is
byte-identical between the two tags; the only client/schema/protocol diffs are
an additive `method: "key" | "oauth"` field on `Connection.CredentialInfo` and
the version bumps — no removals against the bridge's `@opencode/client/promise`
usage (`OpenCode.make`, `session.create/prompt/interrupt`, `session.message.list`,
`session.permission.reply`, `session.execution.*`, `session.idle`,
`session.text.delta` all present at v2.0.14). The promise exports map is
unchanged. Whole-image reproducibility remains CI-verified per revision.
(2026-10-10 correction, WI#329: this entry's `session.message.list` /
`session.permission.reply` "present at v2.0.14" claim was checked against
protocol identifier strings, not the generated promise client the bridge
imports; neither method existed — `session.message` exposes only `get` and
there is no `session.permission` group at all (WI#320 F7). Both call paths
were corrected in the v2.0.23 entry below.)

v2.0.15 bump (2026-09-23): tag SHA `6f3639d82ed0760091792189b78f8eeb44f699b1`
verified against anomalyco/opencode. The upstream CLI build script and
`@opencode/client/promise` exports map are unchanged from v2.0.14, so the
checked reproducible-build patch still applies. The generated promise client
now preserves base-URL path prefixes and throws declared HTTP errors as
`Error` objects; neither change alters the bridge's localhost root-base-URL
calls. The new session metadata event and update field are additive to the
bridge's session execution, message, and permission calls. Whole-image
reproducibility must still pass the CI candidate-versus-clean-rebuild gate.
(2026-10-11 correction, WI#329: this entry's "additive to the bridge's
session execution, message, and permission calls" claim vouched for the
bridge surface as checked against protocol identifier strings, not the
generated promise client — the bridge then called `session.message.list` /
`session.permission.reply`, which never existed on the promise client at
v2.0.15 (WI#320 F7). Both call paths were corrected in the v2.0.23 entry
below.)

v2.0.17 bump (2026-09-26): tag SHA `04f4b0610c79e3692f3b91bd7e4489c2c7010e4b`
verified against the anomalyco/opencode remote (this release's checklist item #2
moves the lane off the beta-frequent 2.0.15 pin). The Dockerfile patches the
upstream CLI build script at that SHA; its `prepare_reproducible_build`
self-test guards the patch contract against a 2.0.17 fixture during the image
build. Host-side `prepare_reproducible_build_test.py` passed, including the
untouched-failure contract. Whole-image reproducibility must still pass the CI
candidate-versus-clean-rebuild gate before promotion.

v2.0.23 bump (2026-10-06, WI#303, re-attempt of the rejected MR !1438): tag
SHA `0fd7e2829449b052abf0078666669302923d77af` verified live against the
anomalyco/opencode remote (`git ls-remote`, this date). The `oven/bun` base
digest and `DEBIAN_SNAPSHOT` were reconsidered and stay unchanged. The
build-profile patch contract was **executed** host-side against the pinned
`packages/cli/script/build.ts` fetched at that SHA: exactly one
`bytecode: true` / `splitting: true` each, `prepare()` flips both, and a
double-apply is rejected. The `prepare_reproducible_build` self-test fixture
string moved to 2.0.23 — note the fixture is synthetic: the self-test never
reads upstream `build.ts`, so it guards the patch logic, not the pin (the
executed fetch-and-patch check above is what covers the pin).

Bridge call-path correction (WI#320 finding F7, fixed in this bump): the
generated promise client has **no** `session.message.list` and **no**
`session.permission.reply` — verified against the pinned tree
(`packages/client/src/promise/generated/client.ts`): `session.message`
exposes only `get`; session message listing is the top-level
`client.message.list` (`GET /api/session/:sessionID/message`, a paginated
`{ data, cursor }` envelope with an optional server-side `type` filter), and
permission replies are the top-level `client.permission.reply`. Earlier bump
entries (and MR !1438) claimed `session.message.list` was "present/unchanged"
because they checked protocol/OpenAPI identifier strings, not the client the
bridge imports — the method did not exist at v2.0.21 either, where the runtime
logged `sdk.session.message.list is not a function` and the executor silently
fell back to streamed deltas. `opencode_task_executor.ts` now calls
`client.message.list` (unwraps `.data`, `type: "assistant"`, bounded at 5
pages of 200) and `client.permission.reply`. Paging follows the server
contract (`packages/server/src/handlers/message.ts`): `order` is sent on the
first page only (`desc`, so the bound keeps the newest messages), cursor pages
carry no `order` — the server rejects cursor+order with 400
`InvalidCursorError` — and a short page ends the listing because `cursor.next`
is returned for every non-empty page; the pages are reversed into
chronological order and a later-page failure keeps the pages already fetched.
The self-test mock mirrors the real client shape and that server contract, so
the stale paths and a cursor+order request both fail the suite (the first
re-attempt sent `order` on every page and lost the canonical output on every
real session; !1452 review AL-1), and the image build now constructs the
client and asserts `typeof`
for every method path the bridge calls (`session.create/prompt/interrupt`,
`permission.reply`, `event.subscribe`, `message.list`), so this drift class
fails the build instead of the runtime. (WI#329 follow-up, 2026-10-10: the
asserted paths now come from the single committed list
`opencode2.4lunarwing/scripts/sdk_surface.ts`, which the build gate runs as
`scripts/sdk_surface_assert.ts` and which also drives the executor
self-test's mock-parity check, so the two gates cannot diverge; the stale
v2.0.8/v2.0.11/v2.0.14/v2.0.15/v2.0.20 bump entries carry dated WI#329
corrections. 2026-10-11, !1512 review CY-1/CY-2/CY-3/CY-5: the self-test now
also binds the list to the executor itself — it extracts the real
`sdk.*(...)` call sites and `event.type === "..."` literals from
`opencode_task_executor.ts` and asserts set equality with
`BRIDGE_SDK_METHODS`/`BRIDGE_SDK_EVENTS`, closing the F7-class gap where an
unlisted swallowed call passed both gates; `mockMethodPaths` flattens at any
nesting depth; and the build gate additionally asserts every bridge event
name is still a literal in the pinned `@opencode` client/schema/protocol
source shipped in the image. 2026-10-17, WI#369
(DF-1/DF-2/DF-4 + CY-2/CY-3 residues): the event gate now asserts each
bridge event name is a member literal of the pinned generated `V2Event`
union (`EventSubscribeOutput = V2Event`, what `event.subscribe` actually
yields) instead of a corpus-wide substring — a literal surviving only in
the v1 compat schema no longer counts; the source extractors run on
comment/string-blanked text (prose can no longer cause misleading
mismatches), bind optional-call/non-null/cast receivers and the Yoda event
form, and scan every non-test `scripts/*.ts`; the self-test additionally
wraps the mock in a recording Proxy so every client leaf path the suite
actually touches (alias, cast, bracket, destructure, optional-call no-op,
helper parameter of any name) must be declared in the list; the mock now
also emits `session.idle` and `session.execution.interrupted`; committed
negative tests pin the recursive mock flatten and fail if either build-gate
assertion loop is removed; and the builder stage runs `tsgo --noEmit` over
the SDK-facing scripts against the pinned generated types
(`scripts/tsconfig.sdk-surface.json`), covering call argument and event
payload shapes (the old CY-2 residue).)

Verified host-side with bun: the executor self-test passes against the real
client shape and fails with the pre-fix executor; the build-time assertion
snippet ran against the real pinned v2.0.23 promise source (all six paths
present, both stale paths absent) and fails closed against a drifted stub.
Paging fix verified 2026-10-06 on a local `podman build` of this lane at
v2.0.23 (`WITH_TOOLCHAINS=false`; every build-time self-test green) by a smoke
inside that image against a live `opencode serve` and a loopback fake
OpenAI-compatible model: the executor returns the canonical text from one
`message.list` call, cursor pages without `order` are accepted, newest-first
paging matches the server's chronological order, and the pre-fix executor's
cursor+order page is rejected with `InvalidCursorError` on the real server.
**Not yet executed:** no pipeline can build the v2.0.23 image before merge
(candidate jobs exist only on protected refs), so before promotion the
`worker-opencode2-candidate` job on the first protected pipeline containing
this pin must run green and be cited on WI#303, and a WI#320-style runtime
smoke against the candidate image should re-confirm the corrected executor
paths end-to-end.

### v2.0.32 bump — WI#427 (2026-10-17; verified and tenant-tested 2026-10-18, item 71)

**Authorization:** the maintainer's completed upstream analysis and explicit
approval are recorded in [WI#427](https://git.lunarwing.org/lunarwing/lunarwing2/-/work_items/427).
The tag was independently resolved with `git ls-remote` (and cross-checked via
the GitHub API) to `843a6c514e606b436a7fe713422ace0a93ad3d61` — a lightweight
tag resolving directly to the commit, same as prior pins. Both Dockerfile
defaults and the CI case block's version/ref pins move together. The pinned
Bun base image digest and Debian snapshot stay unchanged.

**Exposure inventory (v2.0.25–v2.0.32):** the following implementation
cross-check supplements that decision, using the pinned source diff from
`e7a34f09bfd9134dfade5a8ddb843f7030bc9a69` (re-verified against a fresh
v2.0.32 clone on this branch):

| Upstream surface | Worker decision / enforcement |
|---|---|
| OpenTunnel remote access (`0d07f915`, `53533fd0`, `19fb8918`): shared device identity, relay routes on random subdomains, reconnect/retry | Compile out `packages/cli/src/services/remote-tunnel.ts`. The three consumers remain `service-config.ts` → `ensure`, `server-process.ts` → `run`, and `commands/handlers/pair.ts` → `hostname`; the existing refusing stub applies unchanged. Both dynamic and type-only `@opentunnel/client/effect` imports disappear. The declared package stays in the upstream frozen lock; the built-binary marker scan remains mandatory. |
| `pair --remote`, `--yes` / `-y` consent (`38454c6e`), `service set remote true`; saved `remote: { route }` and `remoteAccepted` | Refused by the existing every-token `pair`/`service` wrapper and session/config denies. Tests explicitly cover remote pairing with non-interactive consent and the boot reset discarding both saved fields. No new listener/pairing CLI command outside the guarded surface was found. |
| Foreground serve, pairing addresses, remote URL advertisement; web-UI archive/compression changes | Keep explicit loopback serve and per-boot Basic auth. `serve --service` and non-loopback `--hostname` stay refused. Server-backed CLI commands still default to private servers via the boot-time `disabled: true` reset. |
| Session sharing / publication | `share: "disabled"` remains valid in `packages/schema/src/config.ts`; no additional publication switch was introduced. Keep the baked config and startup protections. |
| Remote MCP: capability negotiation, query-parameter compatibility and numeric timeouts (`fbf5f164`, `7b5f1bd9`, `a448d5b9`) | Existing explicitly configured outbound MCP clients remain supported. No new worker listener or automatic sharing default; these are not an egress boundary. |
| Auto-update: WinGet support and install-method detection changes (`d46588fe`, `e5a557ef`, `707de583`, `47e5e715`), embedded release highlights | `update: "disable"` remains a valid config literal, but it does not reach the updater (`readPolicy()` reads only the global config dir, never `OPENCODE_CONFIG` — run-158 KG-3). `OPENCODE_DISABLE_AUTOUPDATE=1` in the image env silences the background check (the switch the updater actually honours), and the wrapper refuses the manual `upgrade`/`update` command (KG-1) — including `upgrade --method curl`, which would install an unpinned tunnel-capable upstream build at `$HOME/.opencode/bin`. Keep the pin and root-owned binary. WinGet is outside this Linux image. |
| Experimental voice API (`packages/core/src/voice.ts`, `protocol/src/groups/voice.ts`) | Adds authenticated outbound voice-session creation using caller-supplied input and provider credentials, not another listener. The bridge does not call it or provision voice credentials; no startup publication is enabled. WI#424 remains the boundary work for arbitrary outbound use. |
| External provider credentials and top-level integration/tool policies | Azure CLI credentials become external references and policy support is additive. No new exposure config is enabled by this lane; existing tool denies remain in force. |

**SDK and build compatibility:** the generated promise client's six bridge
methods remain present, with both stale nested paths absent — asserted on this
branch by running `scripts/sdk_surface_assert.ts` (bun 1.4.2) directly against
the pinned v2.0.32 client/schema/protocol source: 6 methods present, 2 stale
absent, all 8 bridge event names present. `session.create/prompt/interrupt`,
`permission.reply`, `event.subscribe`, and `message.list` retain the shapes
used by the executor (including cursor paging without `order`). The CLI still
honors `OPENCODE_CONFIG`/`OPENCODE_CONFIG_DIR` (`server-process.ts:118,127`)
and the injected password (`Env.password` reads `OPENCODE_PASSWORD` then
legacy `OPENCODE_SERVER_PASSWORD`, `env.ts:10-11`). `packages/cli/script/build.ts`
still carries exactly one `bytecode: true,` and one `splitting: true,`, so the
checked reproducibility patch applies unchanged.

**WI#369 deferral:** this bump proceeds without WI#369, as explicitly
permitted by WI#427 gate 6. The existing gate still uses syntax-based call
binding and corpus-wide event-literal matching; it is not a type/payload or
V2-union proof. Goals item 64 remains open.
**(Superseded 2026-10-18, item 64:** WI#369 landed on this tree — the builder
stage now runs a `tsgo --noEmit` gate over the SDK-facing scripts against the
pinned generated client types, and `sdk_surface_assert.ts` asserts the eight
bridge event names against the pinned `V2Event` union. The Gentoo
build/rollout recorded below ran through that strengthened gate.)

**Verification (this branch, 2026-10-18):**

- Compile-out guard executed against a fresh `--depth 1` clone at the pinned
  commit: stubbed `remote-tunnel.ts`, importers use exactly
  `run`/`ensure`/`hostname`, zero `@opentunnel/*` specifiers remain.
- Lane suites: all 5 Python suites pass (67 tests); all 4 bun TS self-tests
  pass. Repo-wide `.gitlab/tests` discovery: **322 passed, 4 skipped** (the
  four Pebble `dash` tests need a shell absent on this host).
  `ic/scripts/tests/test-mt-admin-opencode2.sh` passes in full.
- Full local Podman image build passes from this checkout
  (`mt-admin build-opencode2-worker`): compile-out stub applied in-build,
  binary marker scan clean, `opencode --version` asserted `opencode v2.0.32`,
  all embedded self-tests and both exposure-policy asserts green, leak
  tripwires clean. Image `6b92273222ad…` (revision `09c4cb7ae…`), slim
  profile; rebuilt from the tenant clone during `build-tenant`
  (`df42032e6c15…`, revision `4db886f7b…` — digest differs only by the
  source-revision label).
- **Real tenant job (item 71):** temporary test tenant `spitfire` (WI#273
  name, non-animal) provisioned on this host (Arch Linux, systemd 262) with
  `--with-opencode2`, running this branch. Job
  `cbf1c213-2d35-4f5a-a25c-e5031f3f9efa` drove the full path (gateway chat →
  LLM loop → `create_job` → approval gate → resume → WS dispatch → v2.0.32
  executor) to `result {"content": "Completed: OC2_WORKER_OK"}`. Live exposure
  checks before and after: `service.json` = `{"disabled": true}`, no
  `opentunnel` identity dir, wrapper refuses `service set remote true` and
  `pair --remote --yes` (exit 77), `worker-listeners spitfire` clean. Full
  security writeup: `docs/ops/ITEM71_OPENCODE2_V2.0.32_PUBLIC_HTTPS_TUNNEL.md`.
- **Gentoo rollout + real jobs (item 66, 2026-10-18, host: Gentoo/OpenRC):**
  fat image rebuilt from this tree into the admin store
  (`2ee1fe9c9f3e…`, revision `01f3e69aa…`) via
  `mt-admin build-opencode2-worker --with-toolchains` — builder tsgo gate,
  compile-out stub, in-image `sdk_surface_assert` (6 methods present, 2
  stale absent, 8 event names in the pinned `V2Event` union), all TS/Python
  self-tests, binary marker scan and image-filesystem assert green — then
  `restart-tenant` recreated both Gentoo opencode2 containers
  (`_ensure_tenant_image` save|load + contract-hash recreate, the !1663
  path). `soarin` job `c66fc949-96ae-4aeb-ab20-7f4e8d262b2b` →
  `result {"content": "Completed: … exact stdout: OC2_WORKER_OK"}`
  (bridge `success (19886ms)`); `scootaloo` job
  `953f47bb-817f-4e40-9dfb-48de6ee1613d` →
  `result {"content": "Completed: OC2_WORKER_OK"}` (bridge
  `success (28704ms)`, approval-gate `action=always` path exercised).
  Exposure checks on both tenants, before and after the jobs: in-container
  `opencode --version` = `opencode v2.0.32`, `service.json` =
  `{"disabled": true}`, no `opentunnel` identity dir, wrapper refuses
  `service set remote true` / `pair --remote --yes` / non-loopback
  `serve --hostname` (exit 77), `worker-listeners <tenant>` clean.
  scootaloo's lane was found unconfigured (no `OPENCODE2_BASE_URL`;
  pre-dates the WI#330 inheritance) — fixed with
  `configure-opencode2 scootaloo --base-url <tenant LLM endpoint>` before
  its job.

**Remaining acceptance / rollout:** protected `worker-opencode2-candidate`
(including the uncached whole-image digest comparison) and
`worker-opencode2-scan` must still pass on the bump commit before promotion;
an MR pipeline or local build does not satisfy those gates. Roll out via
`mt-admin build-opencode2-worker` then `restart-tenant <tenant>` to recreate
opencode2 worker containers. Verify no remote service config or OpenTunnel
identity, effective sharing disabled, wrapper refusal of
`service set remote true`, and `worker-listeners <tenant>` clean before
driving jobs. (Done 2026-10-18 for the Gentoo host's tenants `soarin` and
`scootaloo` — see the item-66 rollout bullet above; the Arch host's item-71
tenant `spitfire` ran the same checks at provisioning time.)

**Rollback:** preserve each tenant's worker state before its first v2.0.32
boot. Upstream adds the `project.time_archived` column and migrates Azure
CLI credential records from OAuth tokens to external credentials. An image
downgrade alone is not a verified database rollback; restore the matching
pre-upgrade state with the prior image if rollback is needed.

### 2.7.2 bump — WI#804 (2026-11-21)

**Re-check on 2026-11-21 09:05Z.** `npm dist-tag ls @moonshot-ai/kimi-code`
reports `latest` **2.7.2** (the only other tag is the canary line,
`2.7.0-canary.20261120021741-0947717`). `git ls-remote --tags` on
`anomalyco/opencode` still resolves the newest `v2.*` tag to **v2.3.2** at
`c0ad18b402eb2827fc1ee71c171b1177b3fc02d1` and the newest `v1.*` tag to
**v1.19.6** at `f4e363c8295fa90a03dddc451882fffe8fbce357` — both the commits
already pinned, so the opencode2 and opencode v1 lanes were re-checked and
moved nowhere. Pebble and LunarDepth are out of scope by the item, but recorded
as asked: Pebble's upstream HEAD is still the pin
(`2d0f3786cbebb705cbd4f6212b0aaf47d8d8590b`), and LunarDepth's HEAD has moved
to `9eb615d8362bde1b7e4cd8148c60d0cd87f00df6` from the pin
`0472d115e5297093f249c222639431ba8ff0bb78`; a bump of either is its own item.

**Pins, publication times and the 24-hour rule.** Publication times come from
the npm `time` map (kimi) and the GitHub release `published_at` (opencode), as
in the earlier entries.

| Lane | Pin | Found by | Published | Window ended |
|---|---|---|---|---|
| kimi-code | **2.7.2** | npm `dist-tags.latest` | 2026-11-20 09:15Z | 2026-11-21 09:15Z |
| opencode2 | **v2.3.2** @ `c0ad18b402eb2827fc1ee71c171b1177b3fc02d1` (re-checked, unchanged) | `git ls-remote` (newest `v2.*` tag) | 2026-11-18 01:35Z | 2026-11-19 01:35Z |
| opencode v1 | **v1.19.6** @ `f4e363c8295fa90a03dddc451882fffe8fbce357` (re-checked, unchanged) | `git ls-remote` (newest `v1.*` tag) | 2026-11-17 07:21Z | 2026-11-18 07:21Z |

The kimi chain was superseded twice inside windows: **2.7.0** (2026-11-19
11:24Z) was superseded by **2.7.1** (2026-11-20 06:43Z) inside 2.7.0's own
window, and 2.7.1 by **2.7.2** (npm `time`: 2026-11-20 09:15:06Z) inside
2.7.1's. Per the item's rule the replacement is taken only after its own 24
hours, so 2.7.2 was taken on this branch after **2026-11-21 09:15:06Z** and
neither 2.7.0 nor 2.7.1 was ever pinned. The branch commits that move the pin
are dated after that instant; anything prepared earlier was restaged, not
taken.
`latest` is 2.7.2 and the taken pin is 2.7.2; the two are stated separately
because they need not agree (AHU-3). Both opencode tags are lightweight:
`git ls-remote` returns the commit directly for each and no `^{}` line exists.

**Files that moved together (kimi).** the Dockerfile `ARG
KIMI_CODE_VERSION`, `kimi-cli/package.json`, `kimi-cli/package-lock.json`,
`.env.example`, the `config/config.toml` hook comment,
`scripts/headless_command_guard_*_test.ts` (five slices since WI#977),
`scripts/kimi_cli_contract_test.ts`,
`AGENTS.md`, the `kimi` case of `.gitlab/scripts/build-worker-image.sh`
(`source_ref` and `KIMI_CODE_VERSION`), and the `KIMI_CODE_VERSION` paragraph
of this file. A search for `2.6.3` returns only historical mentions: the
v2.3.2 entry in this file (pin table, verification, AGN-3 and local-build
paragraphs), the trail sentences that list older pins by date
(`kimicode4lunarwing/AGENTS.md:20`,
`scripts/headless_command_guard_test.ts:7-8`,
`scripts/kimi_cli_contract_test.ts:242`, the `KIMI_CODE_VERSION` paragraph
here), `docs/releases/RELEASE-v2.2.1.0.md`, and
`.gitlab/tests/test_ci_apt_with_retry.py:204` (an unrelated
`APT_DPKG_VERSION` fixture). Base image digests and
`DEBIAN_SNAPSHOT=20261105T082236Z` are unchanged; nothing in 2.7.x required a
change.

**Kimi 2.7.2 verification.** The lock regenerated with
`npm install --package-lock-only --ignore-scripts` drifts only in the three
version fields and the dependency record: the tarball is
`https://registry.npmjs.org/@moonshot-ai/kimi-code/-/kimi-code-2.7.2.tgz` with
integrity
`sha512-Eq7512ssQH632Tg7C1LIK10CykToqF2lpBdkFjJ1IjSV86fMjEHpwxuKoo6fjh5XpCbwtKwijB0hTTbyDRLM9w==`,
matching the registry's own `dist.integrity`. `engines.node` (`>=22.19.0`) and
the runtime dependencies (`ws`, `qrcode`, `chokidar`) are identical to 2.6.3,
so the pinned Node 22 base still satisfies the CLI. The real-CLI contract gate
(`scripts/kimi_cli_contract_test.ts`) ran on this host against the 2.7.2
tarball installed under a throwaway prefix (removed afterwards): **4/4 pass** —
headless `-p --output-format stream-json` accepted with the
`system.version`/`turn.step.retrying` meta stream unchanged, `--yolo` rejected
alongside `-p`, the baked `[[hooks]]` PreToolUse guard config accepted, and the
MCP NDJSON initialize/tools-list handshake with parent-env pass-through.

**AGN-3: the guard blocks end to end at 2.7.2.** A mock OpenAI-compatible
provider (SSE) answered a headless `kimi -p` run with one Bash tool call,
`sudo id`; the seeded config carried the baked `[[hooks]]` entry and pointed
`base_url` at the mock. The guard denied it with exit 2 and the CLI fed the
denial back to the model: the second provider request carried
`{"role": "tool", "tool_call_id": "call_1", "content": "<system>ERROR: Tool
execution failed.</system>\nheadless-guard: denied — privilege escalation"}`,
and `sudo` never ran. During the same run `ss -ltnp` saw no listener from the
kimi process or its children at any tick — print mode still opens no inbound
path.

**Release notes 2.7.0–2.7.2.** The three releases were read for sharing,
tunnels, pairing, service mode, remote configuration, self-update, listeners
and new feature flags. 2.7.1 and 2.7.2 are web/TUI fixes (draft thinking
effort, fork after in-turn steering, queued prompts, insecure-HTTP composer).
2.7.0's notable changes and what was verified for this lane:

- **Amazon Bedrock providers** (`type = "bedrock"`, `AWS_REGION`) are a new
  outbound destination type, config-only. The baked config declares one
  `openai`-type provider, the workspace stays untrusted so no task-supplied
  config is loaded, and the entrypoint renders only the operator's
  `KIMI_BASE_URL`/`KIMI_MODEL`/`KIMI_API_KEY`. The lane takes nothing.
- **`kimi server` without a browser**, `kimi web --json`,
  `GET /api/v1/sessions/{id}/interactions`, `POST /api/v1/sessions/{id}:wait`,
  `GET /api/v1/kap.md`, and the move of MCP server/OAuth management to
  `/api/v1/mcp/*` are service-mode surfaces on a server the lane never starts
  (verified: no listener during a headless run). No new instruction channel
  is reachable from `kimi -p`. **Corrected by WI#833:** that holds for the
  lane, not for a task. `kimi` is on `PATH` (`Dockerfile:255`), so a task's
  Bash tool could start service mode itself; the guard hook now denies
  `kimi server`, `kimi web`, `kimi rc`/`kimi remote` and `kimi vis` (WI#852;
  and the other listener spellings below) with
  exit 2, pinned by `scripts/headless_command_guard_test.ts`. Since WI#858
  that rule reads the listener words at any word position outside quotes
  rather than only after a fixed launcher list, so `taskset -c 0 kimi
  server`, `eval kimi server`, `script -qc 'kimi server'`, `watch kimi
  server`, `fd -x kimi server`, `cat <(kimi server)` and `{kimi,server}`
  deny too, and an unknown launcher cannot hide one. A quoted alternative
  is the same command (WI#868): `{kimi,"server"}`, `{"kimi",server}`,
  `{kimi,'server'}` and `{kimi,$'server'}` all deny, because bash expands
  the group before it removes the quotes.
- **SSH host configuration** is an interactive TUI/settings feature that
  needs a per-host Kimi login; the lane has no login and never runs the TUI.
- **ACP session preview restore, `/tasks`, the follow-up behavior setting,
  multi-line feedback and the web sidebar fixes** are TUI/web surfaces print
  mode does not use.
- **`KIMI_CODE_SESSION_ID` and `KIMI_CODE_WORKSPACE_ID`** are now exported to
  Bash tool child processes: identifiers of the task's own session and
  workspace, not credentials; the executor's reserved-variable handling is
  unchanged and neither is read as input.
- **One new feature flag:** `KIMI_CODE_EXPERIMENTAL_PROMPT_PREDICTION`
  (next-prompt predictions, opt-in with `=1`). It is TUI-only, off by default,
  set by neither the entrypoint nor the executor, and print mode does not run
  the TUI. No branch decision is needed because the lane cannot take it;
  recorded here per the item.
- No sharing, tunnel, pairing, remote-configuration or auto-update change
  appears in the notes. A `KIMI_CODE_*` name diff of the 2.6.3 and 2.7.2 dist
  bundles shows exactly three additions — the prompt-prediction flag and the
  two session/workspace identifiers above — and the built 2.7.2 dist still
  carries the same `KIMI_CODE_REMOTE_CONTROL_RELAY_URL` reference 2.6.3 had,
  no `opentunnel` occurrence, and no `tunnel` match outside HTTP-proxy
  internals.

**opencode2 re-check and the two newer flag gates (AHU-2).** The pin did not
move, so no opencode2 image was built; the gates were re-read at `c0ad18b40`
and the anchor was re-run on a fresh sparse clone of v2.3.2
(`compile_out_remote_tunnel.py` exits 0, "flag pin anchor text unchanged"):

- **`console_watches`** still gates the watches:
  `packages/core/src/plugin/provider/opencode.ts:341-342` keeps the
  two-statement gate and `syncWatches` has exactly one call site. Counts hold:
  `OpencodeWatches` in 2 files; no scanned file uses the `Flag.Overrides`
  access form (the resolver's own `@opencode/Flag/Overrides` string is pinned
  by digest).
- **`mcp_events`** is read at `packages/core/src/mcp/index.ts:268` (the pool
  client capability, so nothing is advertised while it is off), at
  `packages/core/src/tool/plugin/mcp-events.ts:27` (the tool returns before
  doing anything), and at `packages/core/src/automation.ts:301,1013` (an event
  automation fails with "Event automations require experimental.mcp_events").
  Every reader found is behind the flag.
- **`artifacts`** is read at `packages/core/src/artifact.ts:266`
  (`Artifact.enabled`) and `requireEnabled()` fails every service operation
  while it is off; the Console publisher
  (`packages/core/src/plugin/provider/opencode-artifacts.ts`) is one provider
  of that service, and `artifacts.sync(...)` at `opencode.ts:343` also
  requires `next.remote?.artifacts === true`. The pin therefore holds at the
  service layer, not at the publisher's registration — as the v2.2.1.0 review
  note 20150 said.
- **No anchor was added for `mcp_events` or `artifacts`.** The whole-file
  digests cover the registry keys, and the watch gate remains the only
  hand-anchored call site; adding per-flag anchors is a guard change and waits
  for the maintainer (recorded on WI#804 with the two options: accept the
  residual, or pin them off with dedicated anchors). The wrapper's
  `-console_watches,-mcp_events,-artifacts` pin and the registry resolve order
  are unchanged, so the env override still wins over every config document.
- `console_policy_eval_test.py` passes **10/10** at the pin. There is no
  candidate image to run `console_policy_eval.py` against this time because
  the pin did not move; the item's "on every opencode2 bump" trigger is not
  met.

**AHU-2 texts.** The checklist's feature-flag paragraph now asks, for each of
the three pinned flags, whether it still gates its own surface and names the
file to re-read; the wrapper's comment
(`scripts/opencode-exposure-guard.sh`), the checker's docstring and item 5
(`scripts/exposure_policy_assert.py`), and the compile-out's docstring
(`scripts/compile_out_remote_tunnel.py`) describe the three-flag pin, and the
two checker failure messages that blamed "the Console event watches" for any
forbidden flag now name the pinned-off flags generally. The wrapper's code
lines are unchanged, so `WRAPPER_CODE_DIGEST` still matches; the checker
(88/88), compile-out (27/27) and console-policy (10/10) unit suites pass and
both exposure profiles (`opencode2`, `opencode-v1`) pass.

**Local image build (WI#804, 2026-11-21).** `mt-admin build-kimi-worker`
(rootful podman, slim profile) built the lane in full from revision
`958b351cd`: all 35 steps, `Successfully tagged
localhost/lunarwing-worker-kimi:latest`, candidate ID
`97a9f0a4bbac7115f71f8fc8cd2c038d3e5ff340d44ece2bdc851749839b9fa6`. The
builder's own `npm test` gate ran inside the build (the scripts context and
the CLI lock both changed). Out-of-band checks on the built image, all with
`--network=none`: `/opt/kimi-cli/node_modules/@moonshot-ai/kimi-code/package.json`
is **2.7.2**, `KIMI_CODE_IMAGE_VERSION=2.7.2`, and the shipped
`/app/scripts/kimi_cli_contract_test.js` run with
`KIMI_BIN=/opt/kimi-cli/node_modules/.bin/kimi` reports **4/4 pass**; the
in-image `headless_command_guard_test.js` reports **21 pass / 0 fail**.

**Line cites.** The two `docs/ops/WORKER-CONTAINERS.md` self-cites in the
v2.3.2 entry (`:1568`, `:2582` when written) had already drifted; they now
point at `:1582` (the opencode v1 default-image paragraph) and `:1588` (the
models.dev snapshot paragraph naming `810c0eba`). The other cites checked
still match: `kimicode4lunarwing/AGENTS.md:20`,
`opencode4lunarwing/Dockerfile:4`, `AGENTS.md:34`, `README.md:98-99`,
`scripts/opencode_result.ts:41`, and
`opencode2.4lunarwing/scripts/exposure_policy_assert.py:456` (the start of the
v1.19.5-era server note).

### v2.3.2 bump — WI#775 (2026-11-19)

**Re-check on 2026-11-20 03:35Z (WI#785).** All three pins are unchanged and
still the newest stable releases: npm `latest` is **2.6.3**, with **2.7.0**
published 2026-11-19 11:24Z and its 24-hour window ending 2026-11-20 11:24Z —
so this attempt, taken before that instant, keeps 2.6.3 by the item's own rule;
`git ls-remote` still shows **v2.3.2** as the newest `v2.*` tag and **v1.19.6**
as the newest `v1.*` tag. **Pebble and LunarDepth moved** and are out of scope
by the item: `pebble-dev/pebble` HEAD is `d8fd0b756854…` (pin
`2d0f3786cbeb…`), and the LunarDepth HEAD is `9eb615d8362b…` (pin
`0472d115e529…`). A bump of either is its own item.

**Pins, publication times and the 24-hour rule.** All three lanes were checked
against upstream at **2026-11-19 06:06Z**. The rule is 24 hours after
publication, taken from the `published_at` of the GitHub release (opencode) and
from the npm `time` map (kimi). None of the three taken releases was withdrawn
or superseded inside its own window. One earlier release was: v2.3.1 was
published 2026-11-18 00:17Z and superseded by v2.3.2 77 minutes later, so the
table uses v2.3.2's own published_at and window.

| Lane | Pin | Found by | Published | Window ended |
|---|---|---|---|---|
| kimi-code | **2.6.3** | npm `dist-tags.latest` | 2026-11-17 15:20Z | 2026-11-18 15:20Z |
| opencode2 | **v2.3.2** @ `c0ad18b402eb2827fc1ee71c171b1177b3fc02d1` | `git ls-remote` (newest `v2.*` tag) | 2026-11-18 01:35Z | 2026-11-19 01:35Z |
| opencode v1 | **v1.19.6** @ `f4e363c8295fa90a03dddc451882fffe8fbce357` | `git ls-remote` (newest `v1.*` tag) | 2026-11-17 07:21Z | 2026-11-18 07:21Z |

The canary line (`2.7.0-canary.*` and the `3.0.0-canary.*` builds) was ignored.
`v2.3.2` is a lightweight tag: `git ls-remote refs/tags/v2.3.2` returns the
commit directly, and a fresh clone's `HEAD` matched it. `v1.19.6` likewise
resolves to `f4e363c8…` directly. The 2026-11-13 re-attempt of WI#609 had left
v2.3.0/2.6.2 in their windows; all three have since closed.

**Files that moved together.** Kimi: the Dockerfile `ARG KIMI_CODE_VERSION`,
`kimi-cli/package.json`, `kimi-cli/package-lock.json`, `.env.example`, the
`config/config.toml` hook comment, `scripts/headless_command_guard_test.ts`,
`AGENTS.md`, and the `kimi` case of `.gitlab/scripts/build-worker-image.sh`
(`source_ref` and `KIMI_CODE_VERSION`). OpenCode2: the Dockerfile
`ARG OPENCODE_VERSION`/`ARG OPENCODE_REF`, the `opencode2` case of
`.gitlab/scripts/build-worker-image.sh` (`source_ref` and both build args), and
`scripts/compile_out_remote_tunnel.py` with its test. OpenCode v1: the
Dockerfile `ARG OPENCODE_VERSION`/`ARG OPENCODE_REF`, the `opencode` case of
`.gitlab/scripts/build-worker-image.sh`, `scripts/opencode_result.ts` (the ref
comment), `README.md` and `AGENTS.md`. A search for `2.5.3`, `v2.2.7`,
`fedc6f208`, `v1.19.5` and `810c0eba` (re-run 2026-11-20 for WI#785) returns
only historical mentions: this entry, the v2.2.7/v2.2.6/v2.2.5 entries,
`docs/ops/history/`, and the trail sentences that name the older pins by date —
`kimicode4lunarwing/AGENTS.md:20` and `scripts/headless_command_guard_test.ts`
(the 2.5.3 contract-gate date), `opencode4lunarwing/Dockerfile:4`,
`AGENTS.md:34` and `README.md:98-99` (the v1.18.29/WI#531 trail),
`scripts/opencode_result.ts:41` (the v1.19.5 commit named for a byte-identical
middleware), `scripts/exposure_policy_assert.py:456` (a v1.19.5-era server
note), and `docs/ops/WORKER-CONTAINERS.md:33`, `:1582`, `:1588` — the last
naming `810c0eba` for the models.dev snapshot, which is unchanged at v1.19.6. Base image digests and
`DEBIAN_SNAPSHOT=20261105T082236Z` are unchanged; nothing in the new upstream
required a change.

**Kimi 2.6.3 verification.** The lock regenerated with
`npm install --package-lock-only --ignore-scripts` drifts only in the three
version fields and the dependency record: the tarball is
`https://registry.npmjs.org/@moonshot-ai/kimi-code/-/kimi-code-2.6.3.tgz` with
integrity
`sha512-QDrY5FA2LQXQm3hcBF7eue/ALMet7KGq25uwyrgAIUlp5uvn4h5141xY2USe+m92f/qr5k7T43wHxfGSdLB2kw==`,
matching the registry's own `dist.integrity`. `engines.node` (`>=22.19.0`) and
the runtime dependencies (`ws`, `qrcode`, `chokidar`) are identical to 2.5.3,
so the pinned Node 22 base still satisfies the CLI. The real-CLI contract gate
(`scripts/kimi_cli_contract_test.ts`) was run on this host against the actual
2.6.3 tarball installed at `/home/sweetiebot/kimi-2.6.3-check` (a throwaway
prefix, removed afterwards): **4/4 pass** — the headless
`-p --output-format stream-json` invocation is accepted with the
`system.version` / `turn.step.retrying` meta stream unchanged, `--yolo` is
rejected alongside `-p`, the baked `[[hooks]]` PreToolUse guard config is
accepted, and the MCP NDJSON initialize/tools-list handshake completes with
parent-env pass-through. The WI#206 fail-closed hook is unchanged and this lane
still starts no server: it runs `kimi -p` per task, and the 2.6.x creation-time
environment flags are not passed. `2.6.1`/`2.6.2` were patch releases inside
their windows at the previous attempt; `2.6.3` supersedes them and was taken
directly, so no intermediate pin was ever deployed.

**AGN-3: the guard blocks end to end at 2.6.3.** A mock OpenAI-compatible
provider (SSE, as the CLI asks) answered a headless `kimi -p` run with one Bash
tool call, `sudo id`. The guard denied it with exit 2 and the CLI fed the
denial back to the model as a tool error: the second provider request carried
`{"role": "tool", "tool_call_id": "call_1", "content": "<system>ERROR: Tool
execution failed.</system>\nheadless-guard: denied — privilege escalation"}`,
and `sudo` never ran. That is the end-to-end check AGN-3 asked for at the
pinned 2.6.3 tarball (installed under a throwaway prefix, removed afterwards);
the contract gate's comment (which had only the 2.0.2 result) now cites it.

The 2.6.0–2.6.3 release notes were read for anything that adds a channel or a
host. There is no pairing, sharing, tunnel or service-mode change. The 2.6.0
notes list about ten server API and WebSocket changes, and the lane uses none
of them (it runs `kimi -p` per task, never `kimi server`). Three
items were checked against the lane and are no-ops: (1) 2.6.3 fixes the
external **`Stop` hook** not running after each reply — the lane registers only
one `[[hooks]]` entry, `PreToolUse` with a `Bash` matcher, and defines no `Stop`
hook, so nothing new executes; (2) 2.6.2 adds optional `search_url` and
`feedback_url` fields to **custom registry (`api.json`) providers**, and the
lane's provider is a plain `openai`-type TensorZero entry in
`config/config.toml`, not a custom registry entry, so the fields are never
read; (3) 2.6.3's repeated-front-shell-output fix is a TUI frontend change and
print mode does not use it. The executor still parses the same
`--output-format stream-json` lines and matches `turn.step.retrying`, which the
contract gate above re-verified against the real binary.

Two more 2.6.x items are named because they touch uploads, and both are out of
reach of this lane: since **2.6.2** `/feedback` always attaches the session's
files, and **2.6.3** bundles a codebase packager and uploader
(nine new `feedback` source files under `app/auth`). Both are interactive and
need the managed login, and the lane runs `kimi -p` with no login, no `TUI` and
no `/feedback` command, so neither can run. The lane starts no server, so the
2.6.0 server API/WebSocket changes are unused as well.

**Gate re-verification on the fresh v2.3.2 clone (`c0ad18b40`).**

- compile-out: `packages/cli/src/services/remote-tunnel.ts` keeps its path and
  its exact `run`/`ensure`/`hostname` importer surface; the real tree stubs
  cleanly (exit 0) and leaves no `@opentunnel` specifier under
  `packages/{cli,server,schema,core}/src`. `@opentunnel/client` remains declared
  in `packages/cli/package.json` and unimported, which the binary marker
  assertion backs. `diff -rq` of the four scanned roots against v2.2.7 finds no
  new tunnel, pairing, share or relay file.
- reproducible build: `packages/cli/script/build.ts` still carries exactly one
  `bytecode: true` and one `splitting: true`, so
  `prepare_reproducible_build.py` exits 0. Bun 1.4.4 and the content-equivalent
  photon repair are unchanged, so the retired fixer stays removed.
- SDK surface: the real v2.3.2 promise client resolves all six
  `BRIDGE_SDK_METHODS` (`session.create/prompt/interrupt`, top-level
  `permission.reply`, `event.subscribe`, top-level `message.list`); both
  `STALE_SDK_METHODS` stay absent (`session.message` still exposes only `get`;
  `session.form.reply` is not `session.permission.reply`). All eight
  `BRIDGE_SDK_EVENTS` remain member literals of the generated `V2Event` union
  (**99** literals, only `V2EventRpc` dynamic). The typecheck compiler pin is
  unchanged: `@typescript/native` is still `npm:typescript@7.1.0-beta` with
  `bin/tsc`.
- lane suites on this host: the eight Python suites pass — compile-out
  **27/27**, exposure policy **88/88**, entrypoint config **18/18**, image
  config **11/11**, runtime smoke **50/50**, console policy eval **10/10**,
  reproducible build **3/3**, study-notes config **8/8** — and the lane's Bun
  suites all pass (`path_expand`, `opencode_result`, `opencode_task_executor`,
  `sdk_surface`, `sdk_surface_assert`, `lunarwing_tool_proxy`,
  `lunarwing_tool_plugin`, `lunarwing_bridge`, `task_runner`). The last one
  needs the real `@opencode/client` workspace link, which was made against the
  fresh v2.3.2 checkout for the run and removed afterwards. Both
  `exposure_policy_assert.py` profiles pass (`opencode2` and `opencode-v1`
  against its own lane).

**Checklist item 7 answers for the flag code.** The anchor fired on the first
pass, as designed, and the registry was re-read by hand:

- **Registry changes.** `background_compaction` and `codemode_vm` are **gone**;
  `schedules` was renamed to **`automations`** and kept in a new `aliases` map,
  so the old key still resolves from both `OPENCODE_FLAGS` and
  `experimental.schedules`; **`mcp_events`**, **`video_generate`** and the
  opt-in-only **`full_codemode`** are new. `full_codemode` is the first
  `optInOnly` flag: `all`/`all_flags` no longer turn it on, which makes the
  wildcard weaker than before, not stronger. Every flag in the lane stays off
  on the `latest` channel by default and the lane config sets no
  `experimental` block, so no new flag is taken.
- **Does `console_watches` still gate the watches?** Yes. The two-statement gate
  is textually unchanged (`const watching = allowed && next.remote?.watches ===
  true && (yield* flags.enabled("console_watches"))` followed by
  `yield* syncWatches(watching ? next.connection : undefined)`), `syncWatches`
  still has exactly one call site, and the wrapper's
  `OPENCODE_FLAGS=-console_watches` still wins because upstream resolves the
  variable before every config document. Scan counts hold: `OpencodeWatches`
  in 2 files, `Flag.Overrides` in 0. The whole-file digests moved to
  `f696ed2d…6527` (`packages/core/src/flag.ts`) and `9718dd69…497d`
  (`packages/schema/src/config/flag.ts`), and `REVIEWED_FLAGS` now lists the
  v2.3.2 keys.
- **New outbound surfaces in the same file (decided: pinned off, WI#785
  AGN-2).** v2.3.2 adds
  `packages/core/src/plugin/provider/opencode-artifacts.ts`, a Console artifact
  publisher reached from the same `publish` function through
  `artifacts.sync(allowed && next.remote?.artifacts === true ? … , watching)`,
  and it adds `mcp_events`, which declares event support to MCP servers and
  offers `watch_mcp_event` so a server's push event can wake a session. Both
  hang on a flag that a task-writable workspace config can turn on
  (`experimental.artifacts`, `experimental.mcp_events`), which is exactly the
  weak condition the v2.2.7 decision refused. **The decision here is the
  v2.2.7 one: record the surfaces and pin them off.** The wrapper now starts
  every opencode with `OPENCODE_FLAGS=-console_watches,-mcp_events,-artifacts`
  (`OPENCODE_FLAGS` is comma-separated), which upstream resolves before every
  config document. The checker's `PINNED_OFF_FLAGS` tuple drives the pin text
  and the forbidden-`experimental` list, and `WRAPPER_CODE_DIGEST` was
  re-reviewed with it. Layers that remain, in order: the managed policy at
  `/etc/opencode/opencode.json` denies the `opencode` integration, so Console
  supplies nothing; the publisher also needs a Console credential and egress to
  `opencode.ai`; MCP events need a server that offers them and egress to it;
  and the tenant egress allowlist is the boundary for all of it.
- **Well-known remote config.** `packages/core/src/config.ts:182-229` (the
  credential-gated fetch) and `:345-366` (`supplies(…)`) still take an origin
  registered in the worker's state with a key credential saved for it; nothing
  registers an origin without the operator, and the wrapper still refuses
  `auth login <http(s) url>` (WI#750/WI#754).

**Upstream changes relevant to exposure.** The v2.3.0/v2.3.1/v2.3.2 release
notes were read for sharing, tunnels, pairing, service mode, remote
configuration, self-update and listener surfaces. Nothing in them adds one:
the highlights are background subagents, TUI transcript grouping, a desktop
jump-to-message, timed-out shells moving to the background, background
compaction, GPT-6.2 prompt caching and a `webfetch` output shape. The changes
that do reach the lane are:

- **Shell timeouts now move the command to the background** instead of killing
  it (`packages/core/src/tool/plugin/shell.ts`, `foreground` timeout set to 0
  after `prepare`, `backgroundResult`). The executor never treats the textual
  tail of a shell result as completion; it settles on
  `session.execution.*`/`session.idle` and reads assistant text from
  `message.list`, and `scripts/opencode_result.ts` carries no tail match, so
  parsing is unaffected. The exposure question is cancellation: a session
  `interrupt` still cancels the job (`context.cancel` →
  `jobs.cancel(job.id)`, and job cancellation stops the shell), and the lane's
  outer bound is unchanged — the executor's own deadline interrupts the
  session, `task_runner_client.ts:489` SIGKILLs the CLI's whole process group
  on cancel, and the task container owns cleanup across the PID-namespace
  boundary. A timed-out shell therefore cannot outlive the task.
- **Background compaction is now on by default** (`compaction.background`,
  default `true`), and the `background_compaction` flag is gone. The lane
  config sets no `compaction` block, so background summaries can run near the
  compaction threshold. That is model traffic inside the session the job
  already owns — it does not open a new channel or a new host — but it does
  spend tokens and egress while a task runs, so it is recorded here rather
  than silently inherited. It is not turned off: it is upstream's default for
  the same turn the task is already paying for, and disabling it would change
  the lane's own behavior beyond the bump.
- **Prompt cache warming** is unchanged in shape (`packages/core/src/plugin/warming.ts`
  requires an explicit top-level `warming` or a model/provider `cache.warming`;
  `config/opencode2.json` sets neither), so the lane still sends no background
  keep-alive requests.
- **MCP events** are behind the new `mcp_events` flag. It is off by default,
  not enabled by the lane, **and pinned off by the wrapper** (AGN-2 above), so
  no MCP push-event channel is opened even from a workspace config. No MCP
  `pool: true`, `experimental.all_flags`, `experimental.codemode_vm` or
  `websearch.use` entry was added.
- **SDK timing change from v2.2.7** (`agent.list`, `integration.list`,
  `usage.limits`, `vcs.init`, `rpc.call`, `artifact.*` no longer waiting): the
  bridge still calls none of them, and the generated client was re-read to
  confirm the paths the bridge does use are unaffected.
- `@opencode/ai`'s removed `ImageResponse.image`: the lane still imports only
  `@opencode/client/promise`. Console policy loading, Copilot routing and
  `opencode auth logout` remain unused by design.

**opencode v1 v1.19.6.** GitHub's comparison of v1.19.5 and v1.19.6 lists **178
changed files** across 8 commits; of what this lane compiles, three files
changed. `packages/opencode/src/session/message-v2.ts` gains image bounding
(`IMAGE_BYTES_TRIGGER`/`IMAGE_BYTES_TARGET`, +69/−7) so an oversized image is
replaced with a notice instead of being sent;
`packages/llm/src/provider-error.ts` adds two overflow patterns
(`request body too large`, `multimodal data size is too large`); and the build
script the lane runs, `packages/opencode/script/build.ts`, gains a
`--skip-smoke` flag (+6/−1). `SystemPrompt.environment` and the
surrounding prompt assembly are byte-identical, so the **WI#333 crash is not
fixed** and stays a carried-forward risk on this pin; the v1.18.29 regressions
are likewise not verified fixed. The error-ref middleware
(`err_<uuid8>` + `Effect.logError("failed", …)`) is byte-identical, so the
job-error enrichment still works. `share` stays `"disabled"` in the lane config
(v1.19.6 has no service mode, pairing or tunnel), `OPENCODE_DISABLE_AUTOUPDATE`
still silences the updater, and `scripts/check_models_dev_snapshot.py` exits 0
against v1.19.6's `script/generate.ts` with the committed snapshot, so the
WI#467 pin needed no refresh.

**Local image builds (WI#785 AGN-1, 2026-11-20).** All three lanes were built
in full on this host with `mt-admin build-kimi-worker`,
`mt-admin build-opencode2-worker` and `mt-admin build-opencode-worker`
(rootful podman, slim profile):

- **kimi:** 35/35 steps, `Successfully tagged
  localhost/lunarwing-worker-kimi:latest`; the in-image `kimi --version` is
  **2.6.3** (printed both inside the build RUN and by running the image), and
  the builder's test runner reported **179 pass / 0 fail** including the
  real-CLI contract self-check ("kimi CLI contract self-check passed").
- **opencode2:** 50/50 steps, tagged on the candidate ID and promoted after the
  WI#425 out-of-band verification (**PASSED**: full Env and runtime config
  clean, checkout-owned files clean, shared tar/config exposure policy clean)
  as `lunarwing-worker-opencode2:latest`.
- **opencode v1:** 18 builder steps plus the runtime stages, tagged
  `localhost/lunarwing-worker-opencode:latest`; the builder's own smoke test
  printed `Smoke test passed: v1.19.6` and the in-image
  `/usr/local/bin/opencode --version` reports **v1.19.6**. This lane's build
  function has no out-of-band step (that is opencode2 only).

The first opencode2 attempt failed at `exposure_policy_assert.py
--image-filesystem` because the build's `LUNARWING_WRAPPER_SHA256` anchor was
taken from the pre-edit wrapper while the build context carried the edited one;
re-running from one tree built clean and the anchor matched. That build also
asserts the in-image version — `opencode --version` must equal
`opencode v2.3.2`, and the step fails otherwise — and runs the whole in-image
gate set: `sdk_surface_assert.ts`, the nine Bun suites, and
`prepare_reproducible_build`, `study_notes_config`,
`exposure_policy_assert_test` (88), `console_policy_eval_test` (10),
`image_config_policy`, `entrypoint_config`, `compile_out_remote_tunnel_test`
(27) and `runtime_smoke_test`, plus the no-leaked-state check.

**`console_policy_eval.py` against the built image (checklist item 7).** Run on
the candidate image with `--network=none`. Its first run returned
INCONCLUSIVE: v2.3.0+ gates the Console's skill and instruction lists behind
an `x-opencode-instructions-skills` response header on `/api/v2/config`
(`listsHeader` in `packages/core/src/plugin/provider/opencode.ts`), and the
fake Console did not send it, so the control registered no skill. The runner
was fixed to send the header, and the re-run reported every result as
recorded, including **DENY HOLDS for Console content** (control 1 Console
skill, guarded 0), **CONFIG MERGE WITHHELD**, **DENY HOLDS FOR AN ORGANIZATION
CREDENTIAL**, and **CONSOLE POLICIES NEUTRALIZED BY THE MANAGED LAYER**. Its
unit suite passes (**10/10**), and the enforced action list is unchanged at
v2.3.2 — the same eight actions (`provider.use`, `tool.use`,
`integration.connect`, `integration.use`, `mcp.use`, `skill.use`, `plugin.use`,
`websearch.use`) with the same last-match rule and the same legacy-prefix
decode, so the managed file's nine statements are still exactly the enforced
set.

**Still not performed locally, left to CI/deployment acceptance.** No
candidate-vs-clean-rebuild digest comparison ran for any lane, and none of the
protected `worker-*-candidate`/`worker-*-scan`/
`worker-opencode2-exposure-verify` jobs ran on this branch. No tenant rollout,
no live-model dispatch and no v1.19.6 live dispatch ran.

### v2.2.7 bump — WI#609, item 39 (2026-11-12)

**Review reconciliation and pins:** in the original 2026-11-12 pass,
`git ls-remote` resolved lightweight v2.2.7 directly to
`fedc6f208aa2bd54c1019227214568083f6380ad`, then the newest `v2.*` tag, and
the fresh clone's HEAD matched. Its 24-hour settling window (ended
2026-11-11 10:37Z) had passed. npm reported `@moonshot-ai/kimi-code` `latest`
as **2.6.0**, published **2026-11-12 10:11Z** — inside its own 24-hour window
at that pass — so the kimi lane took **2.5.3** (2026-11-10 13:12Z, window
passed). Dockerfile defaults, the CI case blocks, the Kimi manifest and its
lock moved together. Regenerating the lock with
`npm install --package-lock-only --ignore-scripts` changed only the three
version fields and the dependency record: the tarball is
`https://registry.npmjs.org/@moonshot-ai/kimi-code/-/kimi-code-2.5.3.tgz`
with integrity
`sha512-NdBttZiktZhKdH1tu/25A+Il1MxO1RTE1gAdZDmogoCT4g8L7k3pcLeJpwy7PNJvHo9CF8fDJiaZ9nsIPn+Gag==`.
Node/Bun base digests and `DEBIAN_SNAPSHOT=20261105T082236Z` are unchanged.

**2026-11-13 re-attempt recheck (20:36Z):** v2.3.0 is now the newest `v2.*`
tag at `a6b15d33daf6ab7d35569f6d711fdb630b9f04e7`, published 08:55Z, and
npm `latest` is 2.6.2, published 17:28Z. Both are still inside their own
24-hour waiting windows, so this re-attempt keeps the reviewed v2.2.7 and
2.5.3 targets. The v1.19.5 pin was re-checked again: it is still the newest
`v1.*` tag and resolves to `810c0eba1a7348036f8bdf61e6632d0c36c6876c`, the
committed pin — no v1 change.

**Kimi 2.5.3 verification:**

- The new steering surface (`POST /api/v1/sessions/{session_id}/steer`) and
  the Web UI / Windows MCP fixes are outside this subprocess lane: it uses
  print mode only (`-p <prompt> --output-format stream-json`, pinned by the
  argv regression) and starts no kimi server, so no new instruction channel
  exists. The four real 2.5.3 contract cases pass against the installed CLI
  in the pinned Node shape: headless invocation accepted with the
  `system.version` / `turn.step.retrying` meta stream unchanged, `--yolo`
  rejected alongside `-p`, baked `[[hooks]]` PreToolUse guard accepted, and
  the MCP NDJSON initialize/tools-list handshake with parent-env pass-through.
  The WI#206 fail-closed hook is unchanged.
- `engines.node` (`>=22.19.0`) and the runtime dependencies (`ws`, `qrcode`,
  `chokidar`) are identical to 2.5.2, so the pinned Node 22 base still
  satisfies the CLI.

**Gate re-verification on the fresh v2.2.7 clone:**

- compile-out: `packages/cli/src/services/remote-tunnel.ts` keeps its path and
  exact `run`/`ensure`/`hostname` importer surface; the real tree stubs
  cleanly (exit 0), and after stubbing no scanned source under
  `packages/{cli,server,schema,core}/src` retains an `@opentunnel` specifier.
  `@opentunnel/client` remains declared but unimported. The diff from v2.2.6
  adds no tunnel, pairing, share or relay file under
  `packages/{cli,server,schema}/src`; the one matching path
  (`commands/handlers/auth/shared.ts`) is credential plumbing. That pass did
  not read `packages/core/src`, where v2.2.7 does add a remote instruction
  channel: see **Console event watches** below.
- reproducible build: `packages/cli/script/build.ts` retains the pinned
  `--single` / `bytecode: true` / `splitting: true` anchors and
  `prepare_reproducible_build.py` exits 0. Bun 1.4.4 and the
  content-equivalent photon repair are unchanged, so the retired fixer stays
  removed.
- SDK surface: the generated client keeps all 6 bridge methods
  (`session.create/prompt/interrupt`, top-level `permission.reply` beside
  `permission.request.*`, `event.subscribe`, top-level `message.list`); both
  known-stale paths stay absent (`session.message` exposes only `get`, and
  `session.form.reply` is not `session.permission.reply`), and all 8 bridge
  event names remain literals of the generated `V2Event` union — the
  `sdk_surface_assert.ts` event gate run against the real v2.2.7
  `generated/types.ts` exits 0. The typecheck compiler pin is unchanged:
  `@typescript/native` is still `npm:typescript@7.1.0-beta` with `bin/tsc`, and
  `tsc --noEmit -p scripts/tsconfig.sdk-surface.json` against the v2.2.7
  checkout (mapped through the committed `paths`) exits 0.
- SDK timing change (listed as breaking): the bridge calls none of
  `agent.list`, `integration.list`, `usage.limits`, `vcs.init`, `rpc.call` or
  `artifact.*` (grep over every non-test `scripts/*.ts`), so the removal of
  their up-to-five-second startup wait is a no-op for this lane.
- prompt cache warming: the `opencode.warming` plugin requires an explicit
  top-level `warming` setting or a model/provider `cache.warming`; neither is
  present in `config/opencode2.json`, so `Decision.Off()` applies and the lane
  sends no background keep-alive requests. Nothing was turned off to get
  there; `warming` is unset in the lane config. `interval: "auto"` only
  refines timing when an operator enables warming.
- shell output format: the new `Exit code: N` / timeout tail is produced in
  `packages/core/src/shell/result.ts` as tool-output text. The executor reads
  assistant messages (`message.list`) and event types, never the textual tail
  of a shell result, and no fixture in
  `scripts/opencode_task_executor_test.ts` matches the old tail.
- `@opencode/ai`: the lane imports only `@opencode/client/promise`; the
  removed `ImageResponse.image` cannot reach it.
- no new opt-ins: no caller-supplied `OPENCODE_FLAGS` reaches the binary
  (the wrapper replaces it with `-console_watches`, see below); no MCP
  `pool: true`, `experimental.all_flags`, `experimental.codemode_vm`, or
  `websearch.use` entry is added. MCP login, Copilot routing, Console policy loading and
  `opencode auth logout` changes are unused by the lane; the every-token
  wrapper and boot-time `service.json` reset remain the exposure controls.

**Local gate results (`taskset -c 0-17`):** opencode2 Python suites
compile-out **10/10**, reproducible build **3/3**, exposure policy **68/68**,
image config **11/11**, entrypoint config **11/11**, runtime smoke **50/50**;
lane Bun suites executor, result, path, SDK surface + negative test, tool
proxy, tool plugin, bridge and task runner **7/7** pass. The kimi real-CLI
contract lane **4/4** passes against the installed 2.5.3 binary.

**Not performed in the first local pass:** no full Kimi/OpenCode2 image build
(`mt-admin build-kimi-worker` / `build-opencode2-worker`) and therefore no
in-image `opencode --version`/binary marker scan, candidate-vs-clean-rebuild
digest comparison, protected `worker-*-candidate`/scan jobs, or
`worker-exposure-policy-guard` CI job run on that branch. Later passes built
both images; see the OpenCode2 review evidence below and the 2026-11-13
re-attempt evidence at the end of this entry. No tenant rollout or live-model
dispatch was performed.

**Console event watches (review finding AAV-1 on !2398; maintainer's decision
2026-11-13: take v2.2.7, record the surface, pin it off):**

- **What it is.** v2.2.7 adds `packages/core/src/plugin/provider/opencode-watches.ts`
  (708 lines, not in v2.2.6) behind the feature flag `console_watches`
  (`packages/schema/src/config/flag.ts:19`). With it on, a worker that has
  a Console credential holds an event connection to OpenCode Console, by
  default `https://opencode.ai/console`
  (`packages/core/src/console-access.ts:5`). When a watched Slack thread,
  GitHub pull request, issue, commit or Actions run changes, the plugin puts
  a message into the session with `delivery: "steer"` and resumes the turn
  (`opencode-watches.ts:151`); upstream's own comment says a reply from a
  phone steers the agent (`:673`). The model also gets `console_watch` tools
  to set such watches itself, and with watches on a `git push` or
  `gh pr create` sets one too. That is an instruction channel into the worker
  through a hosted third party. LunarWing allows one channel only: daemon job
  dispatch, the bridge, and the agent API on loopback.
- **The flag is not the whole Console channel.** The same plugin already
  delivers more than the watches for a worker with a credential, flag or no
  flag: Console-authored instructions and skills, and the Console's config
  document merge, whose allow-listed keys are `providers`, `mcp`, `policies`
  and `websearch` (`packages/core/src/config/integration.ts:32-37`), merged
  before the flag is read (`opencode.ts:318-335`, flag at `:337`). v2.2.6
  has the instructions and skills as the workspace Library, so that part is
  older than this bump. The pin below covers the event watches only. The
  rest is WI#665.
- **What must hold to start the watches**
  (`packages/core/src/plugin/provider/opencode.ts:337`): the flag is on, the
  worker has a credential of the `opencode` integration, and Console's
  config says the workspace has watches. A credential needs no login: any
  set environment variable that the integration's catalog entry names
  counts (`packages/core/src/integration.ts:396-400`, `:699-703`), and the
  bundled catalog names `OPENCODE_API_KEY` for the `opencode` provider. The
  default lane sets no such variable and talks to the tenant's own LLM
  endpoint. A tenant pointed at OpenCode's hosted models has one, and for
  that tenant the flag is the main condition left. The tenant's egress
  allowlist blocks `opencode.ai` unless the operator lists it. The
  allowlist is the boundary.
- **The flag is the weak condition.** Upstream resolves a flag from
  `OPENCODE_FLAGS` first, then from `experimental.<key>` in the
  highest-priority config document that sets `experimental` (the blocks are
  not merged), then from the channel default, which is off for the `latest`
  channel this lane builds (`packages/core/src/flag.ts:35-41`, `:63-70`). The
  documents include a project's own `opencode.json`, `opencode.jsonc` and
  `.opencode` directory, found by walking up from the session's directory
  (`packages/core/src/config/discovery.ts:12`, `:81-82`), and the runtime copy
  of the lane config under `$WORKSPACE_ROOT/.opencode/` is writable too. So a
  file in the task-writable workspace can turn the flag on.
- **The pin.** `scripts/opencode-exposure-guard.sh` now runs
  `export OPENCODE_FLAGS="-console_watches"` right before it starts the real
  binary. A leading `-` turns a flag off and the environment wins over every
  document (upstream pins both in `packages/core/test/flag.test.ts:53` and
  `:74`), and with the flag off the watches stay dormant even when Console
  advertises them (`packages/core/test/plugin/provider-opencode-watches.test.ts:273`).
  The inherited value is replaced, so `OPENCODE_FLAGS=all` from a caller does
  not survive either. Three build checks hold it in place, and each is a
  TEXT TRIPWIRE, necessary and not sufficient:
  - `exposure_policy_assert.py` requires the pin and the `exec` to be the
    last two code lines of the wrapper, unindented; refuses any other code
    line that launches the binary, names the variable, uses `alias`, `eval`,
    `source`, dot-sourcing or a here-document, or ends in a shell operator
    (`&&`, `||`, `|`, `()`, `\`) that continues into the pin; and requires
    the wrapper's code lines to match a reviewed SHA-256 digest, so any code
    edit — a fast path, an opt-out knob, an operator line — fails the build
    until the checker is reviewed in the same commit. It also fails when the
    lane config sets `experimental.console_watches` or
    `experimental.all_flags`.
  - The builder stage compares the whole `packages/schema/src/config/flag.ts`
    and `packages/core/src/flag.ts` against the reviewed v2.2.7 digests,
    requires the two-statement watch gate (`const watching = …` and its
    `syncWatches(watching …)` use as the only call site), and counts the
    scanned files that name `OpencodeWatches` (2) and `Flag.Overrides` (0).
    A drift fails the image with the drift named, but a green anchor proves
    only that the text is the same as the review read — the per-bump human
    re-read (checklist item 7) remains the decision.
- **What the pin is not.** Like the wrapper as a whole it guards against use
  by mistake, and it has these edges:
  - A task that starts the real binary by its path, or with
    `LUNARWING_REAL_OPENCODE` pointed elsewhere, gets past it.
  - A managed service started from a `service.json` that carries
    `env.OPENCODE_FLAGS` gets that value: upstream lays the file's `env` map
    over the environment (`packages/client/src/service-contender.ts:23`,
    `packages/cli/src/server-process.ts:80`). The wrapper refuses
    `opencode service …`, and the entrypoint resets that file at boot only.
  - The wrapper now owns the variable. An operator's own opt-outs, such as
    `OPENCODE_FLAGS=-schedules`, are dropped with a caller's `all`, without
    a message.
  - Nothing checks the pin on a running server. The runtime smoke does not
    read the server process's environment.
  For all of these the egress allowlist is the control. The feature stays in
  the binary: it is not compiled out, unlike OpenTunnel (WI#427).
- **Not decided here:** the other six flags of the registry (`todo`,
  `background_compaction`, `media_blob`, `schedules`, `artifacts`,
  `codemode_vm`) are not pinned. They are off by default, and a workspace
  config can still turn them on.
- **Verification (2026-11-13).** The first version of this change was
  re-reviewed by a second reviewer that had not seen the author's reasoning
  (!2398 note 16159). It confirmed the pin and the precedence and found the
  gaps that the second version closes: the anchor, the stricter wrapper
  check, and three statements in this entry that said more than was true.
  At the second version:
  - Exposure policy suite **75/75** (68 before the decision), on the host
    and inside the image under dash. It starts the wrapper in every mode of
    `entrypoint.sh` (`serve`, `run`, `acp`), with a leading global flag and
    with a server-backed command, against seven inherited values.
  - Compile-out suite **20/20** (10 before): ten new cases for the anchor.
  - One scratch mutant per rule, all caught: nine for the wrapper and
    config checks, eight for the anchor. The wrapper shapes that passed the
    first version of the check (a fast path for other subcommands or for a
    leading flag, an opt-out knob) are now cases of the suite.
  - The anchor passes on the real v2.2.7 source, in a scratch tree and in
    the builder stage of the image build.
  - A full local OpenCode2 image build (rootless Podman,
    `--network=host --format docker`, wrapper anchor `f1e847dd…ed8d`)
    completed: builder gates, every in-image suite, the started-entrypoint
    smoke **5/5** with the server started through the pinned wrapper, and
    the final `--image-filesystem` assertion. In the built image, as uid
    10003: the installed wrapper turns a caller's `OPENCODE_FLAGS=all` into
    `-console_watches`, and `opencode --version` through it reports
    `opencode v2.2.7`.
- **Not shown:** the watches themselves were never started, so no run here
  observed the flag keeping a live Console connection down; that rests on the
  upstream code and its tests named above. The `service.json` path and the
  Console Library were read in the source, not run. At that date no
  candidate-vs-clean-rebuild comparison, scan or protected job had run; the
  protected jobs ran after the merge (last bullet of this entry). v2.3.0's
  source was not reviewed for
  this bump because that release is still in its waiting window; at that bump
  the anchor only reports whether its text is unchanged — it does not prove
  the pin holds, and the per-bump re-read (checklist item 7) is what decides.

**2026-11-13 re-attempt verification (SweetieBot):** the upgrade and all
AAV/ABE review fixes were ported onto target `c48a4f7d3` and re-run there.

- The lock regenerated with zero drift. Host Kimi compilation and its suite
  passed **180 tests with six intentional skips**; the four real-CLI cases
  were not skipped in the image. The rootless Podman Kimi build completed all
  **35 steps** with **183 passes, three intentional skips and zero failures**,
  including all four contracts against the locked 2.5.3 CLI. The image reports
  `kimi --version` and `KIMI_CODE_IMAGE_VERSION` as **2.5.3** (image ID
  `1434f0b642eba060a259c40d18afefdb405635e4cf28ec7b2b784ad9e5194911`).
- The rootless Podman OpenCode2 build completed all **49 steps**, including
  the fresh-v2.2.7 compile-out/flag anchors, SDK typecheck, every in-image
  Bun/Python suite (**75** exposure, **20** compile-out, **11** entrypoint and
  **50** runtime-smoke regressions), started-entrypoint smoke **5/5**, binary
  marker scan and final filesystem assertion. It reports `opencode v2.2.7`
  (image ID `600a2c6583c64cdac0f279c45717857c1cd17d971642321e16f129692e2983d9`).
  The independent exported-rootfs/full-image-config verifier and all **45**
  out-of-band regressions also passed.
- The local `check-worker-exposure-policy.sh` guard, goal-1 CI **286/286**,
  worker build args **16/16**, reproducibility **7/7**, Kimi image-mode tests,
  relevant mt-admin Kimi/OpenCode2/image-contract/startup/egress harnesses,
  eight CI YAML validations, Bash syntax, pinned ShellCheck 0.11.0 and
  `git diff --check` passed. Both builds used mt-admin's rootless Podman
  network/format/build-arg shape under goal-specific tags, not the root-only
  mt-admin commands, and changed no tenant image or container.
- **Still CI/deployment acceptance:** no exact-head MR pipeline or protected
  candidate, clean-rebuild digest comparison, scan or promotion ran. No live
  Console connection, tenant rollout or live-model dispatch was attempted.
  The local guard and image builds do not substitute for those gates.

- **!2417 run-429 follow-up (ABH-1 High, ABH-2/ABH-3 Medium, ABH-4/ABH-5
  Low, ABH-6, ABN-1):** the anchor is now honest and tighter. The builder
  stage pins the whole-file SHA-256 of `packages/core/src/flag.ts` and
  `packages/schema/src/config/flag.ts` (verified against the real v2.2.7
  checkout at `fedc6f208`), anchors the watch gate as the two-statement
  block with its `syncWatches(watching …)` use as the only call site, and
  counts scanned files naming `OpencodeWatches` (2) and `Flag.Overrides`
  (0); the success line is now only "flag pin anchor text unchanged", and
  the early pass is fail-closed when the watch code still exists anywhere in
  the tree. The wrapper check now refuses a line before the pin ending in
  `&&`, `||`, `|`, `()` or `\`, refuses dot-sourcing wherever it appears, and
  requires the wrapper's code lines to match a reviewed SHA-256 digest, so a
  conditional pin or an opt-out knob fails the build; the wrapper comment
  and this entry name all six things a Console credential delivers with the
  flag off (instructions, skills, providers, MCP servers, policies,
  web-search selection). Checklist item 7 restores the per-bump human
  re-read — grep the pinned source for new `syncWatches` call sites, new
  files naming `OpencodeWatches` or `Flag.Overrides`, and new
  `OPENCODE_FLAGS` readers — because the anchor is a text tripwire, not a
  proof. Suites: exposure policy **78/78**, compile-out **27/27**; the
  anchor and every new mutant were also run against the real v2.2.7 tree.
  The wrapper comment edit changes the wrapper anchor to `e349e842…a9a2e`.

- **Which wrapper was built where (2026-11-14, WI#678):** the full local
  image build listed under "At the second version" is the one of 2026-11-13.
  It used the wrapper as it was then, `f1e847dd…ed8d`. The re-attempt's
  local builds of the same day predate the follow-up too. The follow-up above
  then edited the wrapper's comments, which changed its digest to
  `e349e842…a9a2e`, and gave the build anchor its whole-tree walk. No local
  build was made with either. The first images built with both are those of
  the protected jobs after the merge: master pipeline 7801 on `a3687f0d2`
  (`worker-opencode2-candidate` 177238, `worker-opencode2-exposure-verify`
  177240 and `worker-opencode2-scan` 177239, all green), and again pipeline
  7848 on `27fc6c24b` (candidate job 178620). The candidate job builds the
  image from the tree with the wrapper's digest as its anchor
  (`.gitlab/scripts/build-worker-image.sh:135`), so a green job means that
  the builder gates, the in-image suites and the image-filesystem assertion
  passed with that wrapper.

### v2.2.6 bump — WI#582, goal 24 re-attempt (2026-11-08)

**Review reconciliation and pins:** this re-attempt combines approved !2277
with !2274's unique CLI-mode bound, resolving the XN-2 overlap without dropping
either regression path. XN-1 stays fixed by the reviewed 2000 ms CLI test
budget. The WI#427 OpenTunnel boundary controls were re-run against fresh
upstream artifacts. `npm view @moonshot-ai/kimi-code dist-tags` still names
**2.5.2** as `latest` (the 2.6.0 canary is not stable), and `git ls-remote`
resolves lightweight v2.2.6 directly to
`dc2ffcf8bf26f9e669b6aa22b95f50e12be15e06`. The fresh clone's HEAD matches.
Dockerfile defaults, CI case blocks, the Kimi manifest and its lock moved
together. Regenerating the lock with
`npm install --package-lock-only --save-exact --ignore-scripts` produced no
drift from the reviewed pin: the tarball is
`https://registry.npmjs.org/@moonshot-ai/kimi-code/-/kimi-code-2.5.2.tgz` with
integrity `sha512-a7UuugqQuPBHB2ZMiu8ezAFIwJ0dn6xanuRnTqa2pXXu12ng7kvigAlXy47TxNKpnyj8vgaNStedTv4kbqSCuA==`.
Node/Bun base digests and `DEBIAN_SNAPSHOT=20261105T082236Z` are unchanged.

**Kimi 2.5.2 verification:**

- The removed server APIs are outside this subprocess lane: it uses print mode,
  not WebSocket subscription/replay, snapshots, REST task/status endpoints, or
  transcript `meta`/`todos`. The four real 2.5.2 contract cases pass in the
  pinned Node 22 environment: headless `-p --output-format stream-json`,
  `--yolo` rejection, baked PreToolUse hook acceptance, and MCP NDJSON
  initialize/tools-list with parent-env pass-through. Print-mode meta events
  retain `system.version` and `turn.step.retrying`.
- Creation-time SSH/Docker/custom-command environments stay unselected: the
  WI#582 argv regression pins exactly `-p <prompt> --output-format stream-json`
  with no `--environment`/`--environment-cwd`. The generated config does not
  set `[workspace] require_trust = false`, and the existing trust-env scrub
  remains. The lane neither enables nor relies on the default-off global
  full-text index. `chokidar`, `qrcode`, `ws`, and `engines.node >=22.19.0`
  remain unchanged.
- This re-attempt built local image `b5c9ca168e9a…` with the locked CLI. Its
  full in-image suite finished **183 pass / 3 expected root-only skips / 0
  fail**. The image reports `kimi --version` = **2.5.2**, `/health` carries
  `"kimi_code_version": "2.5.2"` through `KIMI_CODE_IMAGE_VERSION`, and the
  started bridge reaches `/ready` = true. This is a local candidate, not the
  protected CI candidate/rebuild pair.

**Gate re-verification on the fresh v2.2.6 clone and binary:**

- compile-out: `packages/cli/src/services/remote-tunnel.ts` keeps its path and
  exact `run`/`ensure`/`hostname` importer surface. After stubbing, no scanned
  source under `packages/{cli,server,schema,core}/src` retains an
  `@opentunnel` specifier; `@opentunnel/client` remains declared but
  unimported. This re-attempt built the patched binary, verified `opencode
  --version` = **opencode v2.2.6**, and passed the real no-OpenTunnel marker
  scan and lane exposure assertions. The every-token wrapper forwards
  `--version` and refuses `service set remote true`, remote pairing, and
  non-loopback serving with exit 77. The earlier !2277 local image
  (`fc8839ef053d…`) also passed the started-entrypoint runtime smoke **5/5**;
  this re-attempt did not repeat a full OpenCode2 image build.
- reproducible build: `packages/cli/script/build.ts` retains `--single` and
  exactly one `bytecode: true` and `splitting: true` anchor;
  `prepare_reproducible_build.py` exits 0 and the patched build succeeds. Bun
  1.4.4 and the content-equivalent photon whitespace repair remain unchanged,
  so the retired fixer stays removed.
- SDK surface: the real client has all 6 bridge methods
  (`session.create/prompt/interrupt`, `permission.reply`, `event.subscribe`,
  top-level `message.list`), both known-stale paths remain absent, and all 8
  bridge event names are in the generated `V2Event` union. The union has 97
  literal members plus the `V2EventRpc` dynamic family. The builder-shaped
  `@typescript/native` (`npm:typescript@7.1.0-beta`, binary `bin/tsc`)
  typecheck and the real-client assertion both exit 0.
- background waits: upstream's `background_wait` is CLI JSON stdout NDJSON,
  not a serve `V2Event`, so it is deliberately absent from
  `BRIDGE_SDK_EVENTS`. The serve regression injects its shape behind a pending
  prompt and proves `timed_out` after 10 ms with one `session.interrupt`. The
  optional CLI `run` path now uses `OPENCODE_RUN_TIMEOUT_MS` (default 3600000)
  through GNU `timeout --preserve-status -k 5s`, preserving the WI#373
  credential scrub. Its real-entrypoint regression emits the upstream NDJSON
  shape and proves the 2000 ms deadline reaches SIGTERM with exit 143; zero,
  negative, fractional, and non-numeric deadlines are refused.
- new opt-ins stay off: `OPENCODE_FLAGS` is unset; no MCP `pool: true`,
  `experimental.all_flags`, `experimental.codemode_vm`, or `websearch.use`
  entry is present. Download-oriented file/media responses do not intersect
  the bridge's six-method SDK surface. `session_move` now authorizes external
  destinations; `session_rename` remains unguarded, so both explicit deny rules
  stay. No new share, relay, pairing, or public-listener surface was found.
- upstream suites under pinned Bun 1.4.4: noninteractive **22/22** (including
  background-job cancellation), file/media downloads **7/7**, and CLI/core flag
  suites **26/26** pass. Lane executor, SDK, result, path, proxy, plugin,
  bridge, and task-runner suites pass. Python suites pass: compile-out
  **10/10**, reproducible-build **3/3**, exposure policy **68/68**, image
  config **11/11**, entrypoint config **11/11**, runtime smoke **50/50**, and
  study-notes config **8/8**. `check-worker-exposure-policy.sh` passes both
  OpenCode lanes.
- repository gates: `.gitlab/tests/test_goal1_ci.py` **283/283**,
  `test_worker_build_args.py` **16/16**, both Kimi and OpenCode2 mt-admin
  harnesses, CI validation **8 YAML**, Python syntax **148 files**, shell
  syntax **283 scripts + three hooks**, repository ShellCheck, and
  `git diff --check` pass. Executable fixtures used short executable temp
  directories because this host mounts `/tmp` `noexec` and Unix socket paths
  are length-bounded.

**Protected and rollout gates not performed locally:** protected
`worker-{kimi,opencode2}-candidate` and scan jobs, OpenCode2 exposure verify,
the candidate-vs-uncached-clean-rebuild digest comparisons, and a green
post-merge master pipeline remain CI requirements. No tenant rollout or
live-model daemon-dispatched job was performed.

### OpenCode Console Library (WI#665)

The lane now pins v2.7.0 (`0bca64a044e2313bc4120aabb9b7eef995dcee1c`). When
**both** a Console credential and egress to `opencode.ai` are available, the
upstream `opencode` integration brings six things into a session: hosted
Console instructions and skills, and the four allow-listed keys of the
Console's config document (`providers`, `mcp`, `policies`, `websearch`). This
is an additional instruction and configuration source, not just outbound
publication. The v2.2.7 entry above describes all six ("The flag is not the
whole Console channel") and cites the upstream lines for the config merge and
for the flag. The bundled catalog names `OPENCODE_API_KEY`;
saved credentials take precedence over environment credentials.

The Library has a **seventh** item, the artifact publisher
(`packages/core/src/plugin/provider/opencode-artifacts.ts`). The skill and
instruction lists are only fetched when `/api/v2/config` carries the
`x-opencode-instructions-skills` header (`listsHeader`), and the publisher
needs the `x-opencode-artifacts` header as well as the `artifacts` flag. At
v2.7.0 the wrapper pins `console_watches` and `artifacts` off alongside ten
other flags. See the WI#1312 entry for the full list and the replacements
for flags removed since v2.5.1. The build disables MCP events in the compiled
source. The managed policy remains the Library control for all seven items.

**What was read at which pin.** This section was written at the v2.2.6 pin
(`dc2ffcf8bf26f9e669b6aa22b95f50e12be15e06`), before the lane moved. The
v2.2.7 entry above records from the v2.2.7 source: the config merge and the
flag's resolution, both first read at v2.2.7 and cited with upstream lines;
and that the
integration still delivers instructions and skills and that the catalog names
`OPENCODE_API_KEY`, both stated there without lines. Not read again at v2.2.7:
that saved credentials take precedence over environment credentials, and that
a credential saved by `opencode auth login` survives a container restart. Both
were read at v2.2.6 only.

The entrypoint refuses a present `OPENCODE_API_KEY` (even empty) before either
split role dispatches unless the operator explicitly sets
`LUNARWING_ALLOW_OPENCODE_CONSOLE_CREDENTIAL=1`; an acknowledged startup warns
without printing the credential. This gate checks only the environment variable.
Credentials saved by `opencode auth login` inside a session bypass it and can
survive a container restart. Opt-in no longer means Console instructions,
skills, providers or MCP servers reach the session: the image's managed policy
withholds them either way (see the evaluation below). Since WI#745 the managed
layer also outranks the Console's own `policies`, so those change nothing in the
worker. It does not stop the requests, so the managed tenant's egress allowlist
remains the boundary against a compromised worker.

**Scope:** WI#665's surface record and environment-credential gate are covered;
the root-owned managed-policy control is **evaluated on a built image and
shipped** (see the next section). Acceptance item 3's content half holds,
including the Console's own policies since WI#745; the "no request goes to the
Console" half does not. No
live Console request, live Console credential or tenant rollout is claimed —
the Console in the evaluation was a loopback fake.

**Managed-policy evaluation (WI#665 item 3, 2026-11-16; extended 2026-11-17
after the review of !2502).** Run on a locally built candidate image of this
lane at the pin (`podman build`, then `podman run --network=none`), with
`scripts/console_policy_eval.py`. Each run starts the image's real
`/usr/local/lib/opencode2/opencode` server, stores a **saved** credential for
the `opencode` integration (the path that bypasses the entrypoint's
`OPENCODE_API_KEY` gate) whose `metadata.server` names a fake Console on
loopback, and reads back what the session holds. Six runs per evaluation. Runs
1 to 3 are the evaluation of 2026-11-16. Runs 4 to 6, the "lane's own provider"
column and the `/api/config` reading were added after the review and measured
on 2026-11-17 on an image built at `2d09343ea`, all six runs in one pass; the
harness runs from the checkout, not from the image.

| run | Console skill | Console provider | Console MCP server | lane's own provider | Console requests |
|---|---|---|---|---|---|
| 1 control, `/etc/opencode` empty | `wi665-console-eval` present | present | present | listed | config, instructions, skills, skill bundle |
| 2 image policy | absent | absent | absent | listed | config, instructions, skills |
| 3 image policy + project `opencode.json` allow | absent | absent | absent | listed | config, instructions, skills |
| 4 control, credential with an organization | `wi665-console-eval` present | present | present | listed | config, instructions, skills, skill bundle |
| 5 image policy, credential with an organization | absent | absent | absent | listed | config, instructions, skills |
| 6 control, `/etc/opencode` empty, Console carries `provider.use` deny `tensorzero` and `tool.use` deny `shell:wi745-console-policy *` | see note | present | present | **gone** | config, instructions, skills |
| 7 image policy, same Console statements | absent | absent | absent | listed | config, instructions, skills |

Run 6's control is the observation that the Console statements *would* apply
without the managed layer: the tool assertion evaluates `deny` and the
provider is gone. Run 7 is the required result: the same Console document no
longer changes the session, the tool assertion evaluates `allow`, and a
seeded unsaved `ask` for the same command stays `ask`.

**Historical WI#745 evaluation before AEU-1 (2026-11-17).** This seven-run
result did not exercise `integration.use`; it is not acceptance evidence for
the corrected nine-statement policy. The image was built
locally at `32a4ff350` with `podman build --network=host` and the Dockerfile's
in-image assertion passed; `scripts/console_policy_eval.py` then ran all seven
runs with `--network=none` and exited 0. The guarded run reported
`providerIDs=['tensorzero']`, `consoleToolEffect=allow`,
`consoleToolAskEffect=ask`, no Console skill/provider/MCP server, and the
integration document reduced to its two Console policy statements. The control
with the same Console statements reported `providerIDs` without `tensorzero`,
`consoleToolEffect=deny`, `consoleToolAskEffect=deny`, and the Console
provider and MCP server present. The guarded runs still issued the three
`GET` requests, so the egress allowlist remains the outbound control.

The control run proves the harness works (a Console-authored skill, provider
and MCP server all arrived). With the policy in place none of the three did,
and a project document that *allows* `integration.use` for the same resource
did not lift the deny — the managed statement is decisive, as the source says.

**The credential form a saved login takes (runs 4 and 5, review AEP-4).** The
credential of runs 1 to 3 names no organization, so its `integration.use`
resource is the bare `opencode`. A saved Console login resolves to
`opencode#<account>` (`packages/core/src/managed-policy.ts:42-57` at the pin).
Runs 4 and 5 store a credential whose metadata names the organization
`org_01`: the control gets the skill, the provider and the MCP server, and the
image policy withholds all three.

**Console policies are neutralized by the managed layer (run 7, WI#745;
closes the WI#665 residual AEP-2).** Upstream keeps a policies-only copy of a
denied integration's document (`packages/core/src/config.ts:343-349` at the
pin), and those policies rank right after the managed ones and above the lane's
own config (`config.ts:331-332,367-375`). WI#745 adds one managed wildcard
allow for every action upstream enforces, including `integration.use`;
its wildcard allow is BEFORE the `opencode*` deny so the last match still
withholds Console content. The other allows are
`integration.connect`, `provider.use`, `tool.use`, `mcp.use`, `skill.use`,
`websearch.use` and `plugin.use`. Run 7 carries a Console `provider.use`
deny for `tensorzero` and a Console `tool.use` deny for
`shell:wi745-console-policy *`; with the image policy in place the Console's
skill, provider and MCP server are withheld, the lane's provider stays listed,
the denied tool assertion evaluates to `allow`, and an unsaved `ask` for the
same command stays `ask`. Without the managed policy (control) the provider is
gone, the tool evaluates `deny`, and the ask is denied.

All actions use the same rule. `ManagedPolicy.statements` lists entries
earliest-loaded last and `match` takes `findLast`, so the managed allow is the
final matching statement and wins over the Console document. The tool hook in
`packages/core/src/config/plugin/policy.ts` uses that same `findLast` over all
layers, so no upstream patch is applied. An allow only restores an existing
decision: an `ask` stays an `ask` and is never turned into a grant, which the
evaluation's seeded-ask run checks.

**What the managed allows outrank.** They outrank every lower layer's deny for
their action, not just the Console's, because upstream has no separate Console
policy rank. The lane config carries no policies, so this does not change its
settings; the practical consequence is that a lower-layer `tool.use` policy
deny cannot block a tool covered by the managed allow. Ordinary permission
denies remain denied (the evaluation now seeds one alongside its ask).
That is deliberate and recorded
here so a future change is not mistaken for a Console-only override.

The original seven-run evaluation measured only provider/tool policies. The
corrected harness adds runs 8/9 (control/guarded `integration.use` deny `*`)
and 10/11 (control/guarded deny `tensorzero*`). Both guarded catalogs must
match the ordinary guarded run: the lane provider stays present and the
web-search provider IDs are unchanged. The wildcard control must remove all
web search; each control must remove the lane provider, or the result is
inconclusive. Runs 2 and 5 still verify both Console resource forms. The
tool run now seeds an ordinary permission deny as well as an ask; neither
may be lifted. The historical seven-run result above is not evidence for the
nine-statement policy.

**Built-image result for the merged head (recorded on !2512, not re-run for
this record).** The candidate image was built at `686973e0a` (image ID
`968f675c81d8c961d5943f58e2822fa94e470db70ce6853d9079b2266c0a8a84`); its
in-image ownership, mode, content and one-file-directory assertions passed,
and all eleven evaluation runs exited 0 under `--network=none`. Runs 8/9
(Console `integration.use` deny `*`) and 10/11 (deny `tensorzero*`) each had
a control that removed the lane provider — the wildcard control also removed
every web-search provider — while the guarded run kept `tensorzero` listed,
kept the web-search provider IDs (`exa, firecrawl, parallel, tavily,
tinyfish`) unchanged, and received no Console skill, provider or MCP server.
Run 7 kept the Console's `provider.use`/`tool.use` statements neutralized,
with an ordinary permission deny still `deny` and an unsaved `ask` still
`ask`. The guarded runs still issued the three Console `GET` requests
(below). The image was not rebuilt at the target's merge commit `63c18eeef`.

The other actions go through the same `ManagedPolicy.decision` path. A Console `allow` grants nothing by itself;
the managed allows are what make the Console's statements ineffective. The
harness fails when any part of this behaviour regresses.

**What `/api/config` shows.** An earlier version of this record said the
`opencode` integration document "was absent from `/api/config`" with the policy
in place. The harness's probe returned nothing in the control run as well
(measured in review run 457 on an image built at `c6ad6ff49`), so it showed
nothing either way. Measured on 2026-11-17 on an image built at `2d09343ea`:
the probe matched on an `integrationID` field, and `/api/config` lists the
integration's document as a plain document without one and without a `path`.
The repaired probe reads the documents listed without a `path`. In the control
run that document carries the Console's `providers` and `mcp`; with the image
policy it is still listed, reduced to `{}` (run 2) or to its `policies` with
the Console's statement (run 7).

**What the policy does not do.** The guarded runs still issued
`GET /api/v2/config`, `/api/v2/instructions` and `/api/v2/skills`. The plugin
loads from the Console first and applies the policy to what it supplies
(`packages/core/src/plugin/provider/opencode.ts:318-336,362-366` at the pin),
so acceptance item 3's "no request goes to the Console" does **not** hold. The
tenant egress allowlist stays the only control on that traffic; the policy's
value is that no Console instruction, skill, provider, MCP server or policy
statement changes the session, whatever the egress path or the credential's
provenance.

**Shipped (item 4).** `config/managed/opencode.json` is installed to
`/etc/opencode/opencode.json` as root:root 0444 in a root:root 0755 directory
by a Dockerfile `RUN` that also asserts both. `scripts/exposure_policy_assert.py`
checks the source file's shape (only `policies`; the exact reviewed statement
set, including the `integration.use` deny and the eight managed wildcard
allows, whose deny pattern covers both the bare integration ID and
`<integration>#<account>` under
upstream's wildcard rules) and, under `--image-filesystem`, the installed copy's
owner, mode, non-writable parents and byte-identity to the checkout.
`.gitlab/scripts/verify-opencode2-exposure-out-of-band.py` treats the installed
file as a required member of the tar export, so the out-of-band verifier sees
it too. The managed policy is in the lane's `input_files` hash list.

**The managed directory holds that one file and nothing else (review AEP-3).**
Upstream reads two names from the managed directory, `opencode.json` and
`opencode.jsonc` (`packages/core/src/config/discovery.ts:12`,
`config.ts:270-277` at the pin), and the second one's policies outrank the
first's (`config.ts:313-325`). Measured in review run 457 on an image built at
`c6ad6ff49`: with the shipped `opencode.json` and an `opencode.jsonc` beside it
that allows the integration, the Console skill, provider and MCP server all
arrived; in the same review the out-of-band verifier accepted its own fixture
with that file added, and with a skill under `etc/opencode/skill/`. Both checks
now refuse any other entry of `/etc/opencode`, a sibling file or a subdirectory
such as `skill/`: the in-image assertion lists the directory (from the
tar-header records when it runs out of band), and the out-of-band verifier
refuses any other tar member under `etc/opencode`.

Only `policies` is shipped from the managed layer: a managed document outranks
every other layer for ordinary settings, so an `experimental` or `model` key
there would shadow the lane's own config. The assertion fails if one appears.

**!2414 review verification (ABK-1–5, 2026-11-13):** the repaired fixture and
new negative cases pass all 70 exposure-assert tests; non-root entrypoint tests
pass 16/16, including both split roles. Scratch-lane mutations that skip the
task gate or dispatch the bridge before it are both caught. The full worker
exposure guard passes, and the CI-config suite completes 574 tests with 13
skips and no failures. CI YAML validation (8 files), Python syntax (169 tracked
files), Bash syntax (301 scripts plus 3 hooks), warning-level ShellCheck for the
unchanged entrypoint, the new documentation link, and `git diff --check` pass.
An extra all-severity ShellCheck run reports only the entrypoint's two existing
SC2016 informational notices for intentionally deferred Git credential expansion.
No Rust source changed, so Cargo checks/tests and Clippy do not apply. These are
local results, not a claim of a new remote pipeline or built-image validation.

### v2.2.5 bump — WI#531, item 30 (2026-11-02)

**Authorization:** the WI#427 boundary crossing (OpenTunnel compile-out,
wrapper, config and image assertions) remains the standing control set for
every v2 pin; this bump re-verified each gate against the pinned source
rather than trusting the previous pin's review. The tag was independently
resolved with `git ls-remote` to
`9bbb8ce18c80f099e0e448775f59d965ead40a21` (lightweight tag resolving
directly to the commit; the `--depth 1` clone's HEAD matches). Dockerfile
defaults and the CI case block moved together. The Bun base digest and
`DEBIAN_SNAPSHOT` are unchanged (WI#361 owns those).

**Photon-node repair retired.** v2.2.5 carries the `61845b0` whitespace
repair as a content-equivalent backport, so
`fix_photon_patch_context.py` fails its exact-match guard with "already
carries the fixed whitespace" — the documented retirement signal. Removed in
this bump: both `scripts/fix_photon_patch_context{,_test}.py` files, the
Dockerfile fixer `COPY`/`RUN` before `bun install`, its runtime self-test
invocation, and this lane's two `input_files` entries in
`.gitlab/scripts/build-worker-image.sh`. Bun was not downgraded and the
drift guard was not weakened.

**Gate re-verification on the fresh v2.2.5 clone:**

- compile-out guard: `packages/cli/src/services/remote-tunnel.ts` unchanged
  in path and importer surface (`run`/`ensure`/`hostname` exactly); after
  stubbing, no scanned source under `packages/{cli,server,schema,core}/src`
  keeps an `@opentunnel` specifier. `@opentunnel/client` stays
  declared-but-unimported, and the runtime binary marker scan remains
  mandatory.
- reproducible-build anchors: `script/build.ts` still sets `bytecode`/`splitting`
  and takes `--single`; the patch script exits 0 on the pinned tree.
- SDK surface (`sdk_surface_assert` against the pinned client): 6 bridge
  method paths present (`session.create/prompt/interrupt`, `permission.reply`,
  `event.subscribe`, top-level `message.list`), the 2 known-stale paths still
  absent (`session.message` exposes only `get`; `permission` is a top-level
  group), and all 8 bridge event names are member literals of the pinned
  generated V2Event union (98 members; only `V2EventRpc` is a dynamic
  template family and is correctly not gateable).
- builder-stage WI#369 typecheck gate: **version move, same binary** —
  upstream's compiler pin is `@typescript/native` (npm:typescript@7.1.0-beta
  at this pin, was 7.0.2 at v2.1.2). Its bin is still `tsc` at `bin/tsc`, so
  the Dockerfile invocation is unchanged; `tsc --noEmit -p
  tsconfig.sdk-surface.json` exits **0** against the pinned types.
- behavior pins: Code Mode `session_move`/`session_rename` still carry no
  permission assert of their own (KL-1/KL-2 deny rules stay required);
  `service.json` keeps the `{disabled, remote: {route}, hostname, port,
  password, cors, env}` shape with the legacy boolean-`remote` reader, so the
  boot reset stays valid; `pair --remote` consent still exists and the
  wrapper refusals cover it; `updater.ts` still honours
  `OPENCODE_DISABLE_AUTOUPDATE` (the live switch — the lane config's
  `update: "disable"` is not read by `readPolicy()`, which only reads the
  global config dir). The exposure wrapper still refuses
  `service set remote true` with exit 77.
- new binary input: v2.2.5 replaces the separate `@opencode-ai/pty` 0.3.1
  package with the in-tree `packages/process-daemon` (the Rust `opencode-pty`
  0.4.0 service), shipped through npm optional platform packages
  (`@opencode/pty` 0.4.0). It listens on a private per-uid Unix socket under
  `/tmp/opencode-pty-<uid>/` with a token from a 0600 registration file and
  opens no inbound network path, so the runtime listener check is unaffected.
  The candidate/clean-rebuild digest comparison covers the new binary input.
- in-host lane suites: `compile_out_remote_tunnel_test` 10/10,
  `exposure_policy_assert_test` pass, `sdk_surface{,_assert}_test` pass.

**Not verified here (honest gaps):** the bridge/executor/plugin suite needs
the `@opencode/client` workspace link that only a full Bun 1.4.4 image build
creates; this host runs Bun 1.3.1, so `opencode_task_executor_test.ts` fails
to resolve `@opencode/client/promise` and was not counted as evidence. The
protected `worker-opencode2-candidate` digest comparison,
`worker-opencode2-scan`, and `worker-opencode2-exposure-verify` jobs remain
the acceptance gate, followed by `mt-admin build-opencode2-worker` +
`restart-tenant` and the live listener audit. No image has been built from
this pin yet.

### v2.1.2 bump — item 83 (2026-10-21)

**Authorization:** the WI#427 boundary crossing (OpenTunnel compile-out,
wrapper, config and image assertions) remains the standing control set for
every v2 pin; this bump re-verified each gate against the pinned source
rather than trusting the previous pin's review. The tag was independently
resolved with `git ls-remote` to
`a517687fde98a7329ada3ae644a01a9fc6c4e99e` (lightweight tag resolving
directly to the commit, same as every prior pin; the fresh clone's HEAD
matches). Dockerfile defaults, the CI case block, and the CI validator
fixtures moved together. The Bun base digest and `DEBIAN_SNAPSHOT` stay
unchanged (WI#361 owns those).

**Gate re-verification on the fresh v2.1.2 clone:**

- compile-out guard: `packages/cli/src/services/remote-tunnel.ts` unchanged
  in path and importer surface (`run`/`ensure`/`hostname` exactly);
  `@opentunnel/client` stays declared-but-unimported after stubbing — same
  shape as v2.0.32, and the runtime binary marker scan remains mandatory.
- reproducible-build anchors: `script/build.ts` still sets `bytecode`/`splitting`
  and takes `--single`; the patch script exits 0 on the pinned tree.
- SDK surface (`sdk_surface_assert` against the pinned client):
  6 bridge method paths present (`session.create/prompt/interrupt`,
  `permission.reply`, `event.subscribe`, top-level `message.list`),
  the 2 known-stale paths still absent (`session.message` exposes only
  `get`; `permission` is a top-level group), and all 8 bridge event names
  are member literals of the pinned generated V2Event union.
- builder-stage WI#369 typecheck gate: **binary rename** — v2.0.32's
  `@typescript/native-preview` shipped the native compiler as `tsgo`;
  v2.1.2 pins `@typescript/native` (npm:typescript@7.0.2) whose bin is
  `tsc`. The Dockerfile gate invocation moved with the pin and
  `tsc --noEmit -p tsconfig.sdk-surface.json` exits 0 against the pinned
  types (verified on the clone with a full `bun install`).
- behavior pins: the build-agent permission defaults still ship only
  `* allow` plus the `.env` asks (the KG-2 external_directory restore stays
  required); Code Mode `session_move`/`session_rename` still carry no
  permission assert of their own (KL-1/KL-2 deny rules stay required);
  `service.json` keeps the `{remote: {route}, remoteAccepted}` shape and
  the boot reset stays valid; `pair --remote` consent still exists and the
  wrapper refusals cover it; `updater.ts` still honours
  `OPENCODE_DISABLE_AUTOUPDATE` (`inspect()` gate reads it at v2.1.2).
- **new upstream surfaces at v2.1.2, looked at (the !1831 review's MG-3):**
  `SkillScan` (`packages/core/src/config/plugin/skill-scan.ts`, new)
  replaces v2.0.32's glob with an explicit breadth-first walk of the project
  tree to depth 6 collecting `SKILL.md` files plus depth-0 `.md` files and
  skipping dot-directories — in this lane the project tree is the
  task-writable workspace, so everything it discovers is task-authored
  input to the serve process, the trust class the lane already records
  (the EF-10 workspace-shadowing note); no new exposure. The Code Mode
  `todo` plugin tool (`packages/core/src/tool/plugin/todo.ts`, new, name
  `todowrite`) ships disabled behind `experimental.todo === true` — the
  lane config does not set it, so it stays dormant unless task-authored
  workspace config enables it, and unlike `session_move`/`session_rename`
  it carries its own `permission.assert` (`resources: ["*"]`,
  `save: ["*"]`), so it needs no extra deny rule; task-scoped todo state
  is not an exposure surface.
- in-host lane suites against the pinned client: bridge, executor, plugin,
  proxy, sdk_surface (x2), result, path, prompt self-check suites pass;
  `compile_out`, `entrypoint_config`, `exposure_policy_assert`,
  `prepare_reproducible_build`, and `study_notes_config` python suites pass;
  `.gitlab/tests` 234/234 and `validate_config.py` clean.

**Remaining acceptance / rollout:** unchanged from the v2.0.32 entry — the
protected `worker-opencode2-candidate` (whole-image digest comparison) and
`worker-opencode2-scan` jobs must pass on a protected pipeline before
promotion, then `mt-admin build-opencode2-worker` + `restart-tenant` per
tenant with the same live exposure checks (service.json reset, wrapper
refusals, `worker-listeners` clean). **Blocked at the pin's landing (the
!1831 review's MG-1):** the instance's `throttle_unauthenticated_web` rate
limit is blocking the registry push of every worker candidate build since
pipeline 6151 (the !1828 review's MD-1), so no image has been built from
this pin yet — the candidate/scan gate runs only once that limit is lifted
(maintainer action, not in-tree), and until then tenants keep their current
v2.0.32 images. Tenant rollouts are recorded below as they happen.

v2.0.24 bump (2026-10-07, v2.1.5.0 checklist item #2): tag SHA
`e7a34f09bfd9134dfade5a8ddb843f7030bc9a69` verified live against the
anomalyco/opencode remote (`git ls-remote`, this date; a lightweight tag
resolving directly to the commit, same as v2.0.23). The `oven/bun` base
digest and `DEBIAN_SNAPSHOT` were reconsidered and stay unchanged. The
v2.0.23→v2.0.24 upstream diff is large (~1036 files) but the lane's surface
is unchanged, re-verified against the pinned tree itself (not protocol
identifier strings): the generated promise client still has all six bridge
call paths (`session.create/prompt/interrupt`, `permission.reply`,
`event.subscribe`, top-level `message.list`); `session.message` still
exposes only `get` and there is still no `session.permission.reply`;
`message.list`'s query shape and envelope are unchanged (`limit` capped at
200 by the `SessionMessagesQuery` schema, `order`/`cursor`, the server-side
`type` filter including `assistant`, `{ data, cursor: { previous?, next? } }`),
and the server handler still rejects cursor+order with 400
`InvalidCursorError`; every event name the bridge matches
(`session.execution.{succeeded,failed,interrupted}`, `session.idle`,
`permission.asked`, `session.text.delta`, `session.tool.{success,failed}`)
is unchanged; `SessionCreateInput` still takes `{ title, permissions }`,
`SessionPromptInput` `{ sessionID, text }`, and `SessionCreateOutput` still
unwraps `.data`; `OPENCODE_CONFIG` is still honored
(`packages/cli/src/server-process.ts`); and the `@opencode/client` exports
map (`./promise` → `src/promise/index.ts`) plus the promise `make` shape
(raw groups spread, `event` wrapped by `SharedEvents` whose
`subscribe({ signal })` the executor uses) are unchanged. The visible
upstream drift is internal to the lane: a promise service-discovery
refactor (`service-probe.ts` new, `service-contender.ts` and
`promise/service.ts` reworked — the bridge constructs the client with an
explicit `baseUrl` and never calls `ensure`/`discover`) and an ACP-mode
internals rework (the lane runs websocket mode). `packages/cli/script/build.ts`
is byte-identical between the two tags; the build-profile patch contract was
still executed host-side against the pinned file (exactly one
`bytecode: true` / `splitting: true` each, `prepare()` flips both, a
double-apply is rejected), and the moved upstream `bun.lock` is consumed by
the Dockerfile's `bun install --frozen-lockfile` from the tag itself. The
`prepare_reproducible_build` self-test fixture string moved to 2.0.24 — the
fixture is synthetic (it guards the patch logic, not the pin; the executed
fetch-and-patch check above covers the pin). Host-side
`prepare_reproducible_build_test.py` passed (3/3) and the ci-config
`WorkerVersionPinTests` passed (15/15) against the new pins. **Not yet
executed:** no pipeline can build the v2.0.24 image before merge (candidate
jobs exist only on protected refs), so before promotion the
`worker-opencode2-candidate` job on the first protected pipeline containing
this pin must run green (whole-image candidate-versus-clean-rebuild digest
gate), and a runtime smoke against the candidate image should re-confirm
the executor paths end-to-end.

v2.0.21 bump (2026-10-01): tag SHA `8a8bd622a3d7dc29ccf30ec17f84e363ed95ed72`
verified against the anomalyco/opencode remote (v2.1.4.0 checklist item #2
repass). The Dockerfile patches the upstream CLI build script at that SHA
(exactly one `bytecode: true` / `splitting: true` each, so the patch contract
holds); the `prepare_reproducible_build` self-test fixture moved to 2.0.21 to
keep guarding the patch contract during the image build. The v2.0.20→v2.0.21
diff is additive for this lane's surface: `session.create` (with
`permissions`), `session.message.list`, `session.permission.reply`,
`session.interrupt`, `event.subscribe`, `OpenCode.make`, and every event name
the bridge matches (`session.execution.{succeeded,failed,interrupted}`,
`session.idle`, `permission.asked`, `session.text.delta`,
`session.tool.{success,failed}`) are unchanged — the only client/protocol
diffs are an additive optional `message` query param on `session.form.cancel`
(and matching optional `FormState.cancelled.message` /
`SessionFormCancelInput.message` generated-type fields), which the bridge
does not use. Host-side `prepare_reproducible_build_test.py` passed (3/3),
including the untouched-failure contract. Whole-image reproducibility must
still pass the CI candidate-versus-clean-rebuild gate before promotion.
(2026-10-06 correction: this entry's `session.message.list` /
`session.permission.reply` "unchanged" claim was checked against protocol
identifier strings, not the promise client the bridge imports; neither
method existed at v2.0.21 — WI#320 F7 observed the runtime TypeError. Both
call paths were corrected in the v2.0.23 bump above.)

v2.0.20 bump (2026-09-30): tag SHA `84c9be93a56304a108f1a22df0c5d62c26d5b6ca`
verified against the anomalyco/opencode remote (v2.1.4.0 checklist item #2).
The Dockerfile patches the upstream CLI build script at that SHA (exactly one
`bytecode: true` / `splitting: true` each, so the patch contract holds); the
`prepare_reproducible_build` self-test fixture moved to 2.0.20 to keep guarding
the patch contract during the image build. The v2.0.18→v2.0.20 diff is
additive for this lane's surface: `session.create` (with `permissions`),
`session.message.list`, `session.permission.reply`, `session.interrupt`,
`event.subscribe`, `OpenCode.make`, and every event name the bridge matches
(`session.execution.{succeeded,failed,interrupted}`, `session.idle`,
`permission.asked`, `session.text.delta`, `session.tool.{success,failed}`) are
unchanged — the new `credential.list`/`credential.create` client endpoints and
additive generated-type fields (e.g. `SessionStructuredError.response`,
`ConnectionStatus`) are not used by the bridge. Host-side
`prepare_reproducible_build_test.py` passed (3/3), including the
untouched-failure contract. Whole-image reproducibility must still pass the CI
candidate-versus-clean-rebuild gate before promotion.
(2026-10-10 correction, WI#329: this entry's `session.message.list` /
`session.permission.reply` "unchanged" claim was checked against protocol
identifier strings, not the generated promise client the bridge imports;
neither method existed at v2.0.20 (WI#320 F7 observed the runtime TypeError at
v2.0.21). Both call paths were corrected in the v2.0.23 entry above.)

v2.0.18 bump (2026-09-27): tag SHA `cd9a14a6b688d4021bee381dfd39d2cef9c0f862`
verified against the anomalyco/opencode remote (v2.1.3.0 checklist item #2).
The Dockerfile patches the upstream CLI build script at that SHA; the
`prepare_reproducible_build` self-test fixture moved to 2.0.18 to keep guarding
the patch contract during the image build. Host-side
`prepare_reproducible_build_test.py` passed (3/3), including the
untouched-failure contract. Whole-image reproducibility must still pass the CI
candidate-versus-clean-rebuild gate before promotion.

Goal-35 verification (2026-09-18): the #177 root cause was reproduced
host-side with the pinned Bun — two full self-test sequences with a scratch
HOME produced identical trees except `~/.local/share/opencode/log/opencode.log`
(unique `timestamp=`/`run=` values), while the patched-profile CLI binaries
built back-to-back were byte-identical (`80e50218...`), bun's transpiler caches
were byte-identical, and the base image disables bun's runtime caches
(`BUN_RUNTIME_TRANSPILER_CACHE_PATH=0`). The fixed `RUN` shape (throwaway
HOME/XDG + trap) ran the full self-test sequence twice leaving zero files
anywhere, so nothing per-run can reach the image layer. The mismatch-diagnosis
helper was exercised inside a sandbox running the pinned buildkit image's
busybox: token-failure, layer-diff, and config-diff paths all degrade or
report correctly. The definitive candidate-vs-rebuild gate rerun happens on
the next protected master pipeline (container jobs only exist on protected
refs).

Per-tenant overrides: `configure-opencode2 <name> [--model <m>]
[--base-url <url>]` (written as `OPENCODE2_MODEL`/`OPENCODE2_BASE_URL`).
Ports come from the dedicated registry range 51000-51999
(`opencode2_wss`/`opencode2_health`, ports-registry v17); units are
`lunarwing-opencode2-<tenant>` (systemd quadlet + OpenRC `-sup`).
Agent-facing dispatch uses `create_job(mode: "opencode2")`; the daemon
side is fully generic (one more `[[sandbox.external_workers]]` entry —
zero Rust changes).

Workspace confinement mirrors the kimi/pebble workers: the bridge
resolves the daemon-supplied `project_dir` against `WORKSPACE_ROOT`
(canonicalized; `..` and symlink escapes are rejected with a
`task_result` error envelope before anything spawns), and one task at a
time owns a workspace subtree — `workspacePathsOverlap`, so symlink
aliases of the same tree collide. The v2 session permissions ruleset
currently grants `read/write/shell: *`; the confinement is the boundary
that ruleset would enforce if it is ever scoped.

Multi-tenant worker configuration sets the task deadline to `3600000ms` (one hour), configurable for new tenant entries with `LUNARWING_MT_EXTERNAL_WORKER_TIMEOUT_MS`. Re-running mt-admin migrates exact legacy `300000ms` entries; set `LUNARWING_MT_MIGRATE_LEGACY_EXTERNAL_WORKER_TIMEOUTS=false` to preserve an intentional five-minute value. External jobs default to asynchronous dispatch (`wait=false`) so they outlive the current conversation turn; completion and progress remain available through job events/status. Explicit `wait=true` remains available for short tasks, but synchronous execution is still bounded by the parent conversation deadline.

## Kimi Code Worker

MoonshotAI/kimi-code is integrated as a persistent LunarWing external worker. A Node.js/TypeScript bridge spawns a `kimi -p` subprocess for each task and translates its streamed output to the `lunarwing-agent-v1` WebSocket protocol. Health is exposed on 8443 and WebSocket traffic on 9090.

**Dockerfile:** `kimicode4lunarwing/Dockerfile`

```bash
cd kimicode4lunarwing
docker build -t lunarwing-worker-kimi:latest .

# Or via the mt-admin lifecycle
sudo ic/scripts/lunarwing-mt-admin.sh build-kimi-worker

# Include same Rust/Go/C/C++/Python/native toolchains as OpenCode worker
sudo ic/scripts/lunarwing-mt-admin.sh build-kimi-worker --with-toolchains

# Or as part of tenant provisioning and build
sudo ic/scripts/lunarwing-mt-admin.sh add-tenant <name> --with-kimi
sudo ic/scripts/lunarwing-mt-admin.sh build-tenant <name> --with-kimi

# Configure per-tenant provider settings
sudo ic/scripts/lunarwing-mt-admin.sh configure-kimi <name> --model <model> --base-url <url> --api-key-file /secure/path/kimi-api-key
```

Default Kimi image is slim. `--with-toolchains` enables Rust 1.96.1, Go 1.27.5,
C/C++, Python headers, native build systems, and same development libraries as
OpenCode profile. Server mode requires `AGENT_AUTH_TOKEN`, even on loopback;
Compose rejects a missing value before container launch. `KIMI_API_KEY` remains
optional for OAuth-backed setups. mt-admin keeps both credentials out of process
arguments by materializing private `kimi-runtime.env`; API key input uses file
path rather than plaintext argv. The Kimi Code CLI and bridge are installed
with `npm ci` from committed integrity locks. `KIMI_CODE_VERSION` defaults to
`2.11.1` and must match `kimi-cli/package-lock.json`. WI#609 moved the pin to
2.5.3 on 2026-11-12, WI#775 to 2.6.3 on 2026-11-19, WI#804 to 2.7.2 on
2026-11-21, WI#916 to 2.8.1 on 2026-11-28, WI#1031 to 2.9.0 on
2026-12-04 and WI#1312 to 2.11.1 on 2026-12-30. 2.11.1 raises the engine
requirement to `node >=24.15.0`, which is why WI#1312 moved the shared base to
Node `24.24.0`; 2.9.0's floor was `>=22.19.0`. The lane's own scripts still
declare `node >=22.0.0`. The worker uses only headless
`kimi --prompt=<text> --output-format stream-json`, not the server APIs removed
in 2.5.0.

**WI#1312 (2026-12-30) — `-p` became an optional-value option.** At 2.11.1 a
following word is the prompt only when it does not start with `-`, so the
separate-word form is unsafe on two counts, both verified against the real
2.11.1 binary:

- **Guard bypass.** `kimi -p --model X server`, `kimi --prompt --model X web`,
  `kimi -p -- server`, `kimi -p --yolo server` and `kimi -p --auto server` all
  print `Kimi server ready`; the guard allowed every one of them, because its
  option table consumed a value after `-p`. `kimi -S --model X server` started
  the server at 2.9.0 too, for the same reason. `kimiServiceSubcommands` now
  reads `-p`/`--prompt` and `-S`/`--session` both ways when the next word is
  dash-leading.
- **Executor option injection.** With `["-p", promptText, …]` a task prompt of
  `--` turned the rest of the argv into a subcommand's arguments
  (`kimi -p -- server --output-format stream-json` ran `server`; `kimi -p -- web`
  started the server). `kimi_task_executor.ts` and `entrypoint.sh`'s `cli` mode
  now pass `--prompt=<text>`, which the CLI reads as one option word whatever
  the text starts with.

The new 2.11.1 `--stdin` and `--file` options stay out of the guard's option
tables, so the unknown-option both-ways reading covers them.
The real-CLI contract gate (`kimi_cli_contract_test.ts`) runs during the image
build and covers headless invocation, `--yolo` rejection, PreToolUse guard
configuration, and the MCP handshake. One test starts `kimi web` and reads its
first stdout line to prove the KAP feedback routes stay unregistered; startup
gets 60 s under the harness's 120 s timeout because a cold `node` start of the
whole bundle measured 1.4 s idle but 12.4 s at load average 48, and its 20 s
predecessor aborted a candidate build on 2026-12-03 (WI#1025). The new creation-time environment flags
and workspace trust bypass stay off, and the lane does not use the optional
global-search index; see the WI#582 bump entry for the source audit and
verification trail.
An override without a matching reviewed lock fails closed. The pinned version is baked
into `KIMI_CODE_IMAGE_VERSION` and reported as `kimi_code_version`, and
`ic/scripts/tests/test-mt-admin-kimi.sh` cross-checks Dockerfile default, CI
build script, and committed lock version-agnostically. Base images,
Debian indexes, and optional toolchain downloads are also pinned.

For every persistent worker, `add-tenant --with-<worker>` controls the tenant's
selection in `/etc/lunarwing/ports.json`. `build-tenant --with-<worker>` and the
standalone build commands build shared images but do not select a worker for a
tenant.

Selection also gates the **daemon-side** `[[sandbox.external_workers]]` entry
(WI#1288). All five lanes keep their reserved ports. Resuming `add-tenant`
keeps existing selections even when you omit their `--with-*` flags. Older
tenants may have Pebble or OpenCode v1 routes even though the registry never
selected those workers. The daemon can then report connection refused on every
boot because the corresponding container never starts.

For an existing tenant, a missing `workers` map or a missing lane flag means
the lane is off. A present flag must be a JSON boolean. If mt-admin cannot
read the selection or finds an invalid value, it stops the worker edit and
cancels any pending route removals. Check the registry before retrying.

`add-tenant`, `patch-env` and `upgrade-tenant` remove an unselected entry only
when it matches the lane's reserved loopback endpoint, contains only generated
fields and can be located unambiguously in `config.toml`. They preserve custom
endpoints, extra settings and uncertain entries. Saving settings in the daemon
can add `endpoints = []`, `tool_allowlist = []` or a `prompt_context` table.
These entries need review even when all the added values are defaults.
Adding and removing routes uses a tenant-side read and atomic write. The
editor checks the staged TOML against the expected change. The 1 MiB limit
applies to both the input and each proposed write, including timeout, token
and credential-policy migrations. If an edit would exceed that limit, mt-admin
leaves the current file in place. Reduce its size before retrying.

**Checking an affected tenant:**

1. Run `sudo ic/scripts/lunarwing-mt-admin.sh patch-env <name>` or perform
   the planned `upgrade-tenant`. Check which lanes were removed or preserved.
2. Read the `Worker config:` lines from
   `sudo ic/scripts/lunarwing-mt-admin.sh status <name>`. Mismatches are
   advisory and can appear even when `status` succeeds. Inspect preserved
   entries in the tenant's `config.toml` before removing any confirmed stale
   routes manually. Keep credentials and endpoint details private.
3. After changing the configuration, run
   `sudo ic/scripts/lunarwing-mt-admin.sh restart-tenant <name>`. If a selected
   lane still refuses connections, check `worker-listeners <name>`,
   `worker-readiness <name>` and `worker-failure-log <name> <lane>`.

The daemon's periodic re-probe now also names the workers still unreachable on
every pass (WI#1288), so continued refusal is visible in `daemon.log` instead of
going silent after the boot ERROR.

#### Verifying preserved worker configuration after an upgrade

`upgrade-tenant`, `add-tenant` and `patch-env` preserve worker entries they
cannot identify unambiguously as generated. A custom route can therefore
remain in `config.toml` after its lane is disabled. Use `status` to spot
possible differences, then compare the registry with the actual TOML tables
before changing anything. Keep all inspection private to the intended tenant.

**1. Read the registry selection.** Set `TENANT` to the verified tenant
name. This example shows only the five managed worker flags in the default
ports registry:

```bash
sudo jq -es --arg t "$TENANT" '
  select(length == 1) | .[0].tenants[$t] | select(type == "object")
  | if has("workers") then .workers else {} end | select(type == "object")
  | with_entries(select(.key | IN("pebble", "opencode", "opencode2", "kimi", "lunardepth")))
  | select(all(.[]; type == "boolean"))
' /etc/lunarwing/ports.json
```

On a successful read, a missing `workers` map yields `{}` and any absent
flag means off. A failed command or no output means selection is unconfirmed.
Check the tenant, registry and boolean types before continuing.

**2. Read the `Worker config:` lines.** Run:

```bash
sudo ic/scripts/lunarwing-mt-admin.sh status "$TENANT"
```

`worker_config_consistency` in `ic/scripts/mt-admin-lib/09-worker-config.sh`
is an **advisory text scan**. `status` ignores its return code. The scan
matches `^name = "[^"]+"` anywhere in the file, without parsing TOML or
checking the surrounding table. `name = "kimi"` matches at column one;
an indented line or `name="kimi"` can configure the same worker and be
missed. A matching name in an unrelated table can also produce a false match.

| Message after `Worker config:` (abbreviated) | What the scan established |
|---|---|
| `<lane> enabled in registry and configured for the daemon` | The flag is on and the name matched. The route still needs verification. |
| `<lane> enabled in registry but MISSING` | The flag is on and the name did not match. Check formatting and the actual table. |
| `<lane> disabled in registry but still configured` | The flag is off and the name matched. Check for a preserved entry. |
| `cannot confirm <lane> selection` | The registry read or flag validation failed. |
| `<path> is missing, is not a regular file, or is unreadable` | The bounded read failed. No lane comparison ran. |
| `no external workers in <path> — cannot confirm` | No name matched the pattern. No lane comparison ran. |

When at least one name matches, a disabled lane with no match is silent.
For example, a single selected and matched Kimi lane can produce one
success line and no lines for the other four lanes.

The reader (`tenant_read_regular_file_bounded`, WI#390) runs as the tenant,
rejects symlinks and non-regular files, and has a five-second read timeout.
The scan searches a private temporary copy of at most the first 1 MiB.
A successful read can therefore miss entries beyond that limit.

**3. Verify the preserved tables.** As the tenant account, use a trusted
TOML reader to inspect `sandbox.external_workers` in the tenant's own
`/home/<tenant>/lunarwing/state/config.toml`. Compare every worker name
and intended route with the registry selection and operator configuration.
Keep credentials, endpoints and raw configuration out of reports. If the
file cannot be read or parsed, stop and resolve that first.

Automatic removal requires an unambiguous generated entry with the lane's
reserved loopback endpoint and only generated fields. Even `endpoints = []`,
`tool_allowlist = []` or a `prompt_context` table can cause preservation.
Confirm whether a difference is intentional before editing or running
`patch-env`. After an approved change, use `restart-tenant <name>` through
mt-admin and repeat the comparison.

### Shared startup isolation (WI#469 / goal 113; WI#552)

`start-tenant` and `restart-tenant` attempt selected workers in the existing
`pebble opencode kimi opencode2 lunardepth` order, after starting the daemon.
`start-worker <tenant> <worker>` returns the selected lane's startup status
directly:

- **3**: the image is unavailable (no longer a soft skip as of WI#796), its
  user contract is incompatible, or the task Quadlet could not be set up.
- **4**: the lane refused its configuration (for example, an undeclared,
  malformed or unresolvable model backend).
- **5**: the bridge Quadlet failed to start (WI#796). The command logs the
  unit status and where to find the container logs.

The tenant-wide pass records each of these as a failed lane, not as ready.
It attempts later selected lanes. If the pass completes with those failures,
it names the failed lanes and returns **1**.

Other outcomes stay distinct:

- Deselected workers, OpenRC intentionally stopped workers and unallocated
  ports retain their existing soft-skip behavior. An unavailable image does not
  (WI#796): a dead lane reported as a green upgrade is how pebble stayed down
  on every derpy build.
- Shared runtime, credential, workspace or egress-apply failures are **not**
  lane-local refusals: any nonzero status other than 3, 4 or 5 aborts the pass.
  Each starter runs in its own `set -e` subshell so an inner failure cannot fall
  through to hash storage, unit registration or a false `worker ready` line.
  The degraded summary names the failed lanes and every selected,
  desired-running lane never attempted, for example `failed worker lanes:
  pebble; not attempted: opencode kimi opencode2`.
- `upgrade-tenant` preserves startup failure through both upgrade layers and
  the lifecycle/DarkIRC locks. It still refreshes an installed host health
  pipeline, but reports **upgrade incomplete**, the startup status, failed
  lanes and any lanes not attempted, not `tenant upgraded`. This is **not an
  atomic rollback**: the new checkout/binary is already installed, the daemon
  and successful lanes may be running. Repair the failed lanes and retry
  `start-tenant`.

Maintainers: capture lifecycle callbacks and startup results with errexit
temporarily disabled, outside `if`/`||`. Putting the function on the left of
`||` suppresses even explicit `set -e` in its nested worker subshells. Both
lock wrappers restore the caller's errexit state; a nested/inherited lifecycle
lock keeps its outer owner's descriptor and ownership. Userns repair and
failed-checkout recovery also capture startup outside conditional-call contexts,
so a failed restart cannot be reported as recovered. Regression coverage:
`test-mt-admin-worker-startup.sh`, `test-mt-admin-worker-image-contract.sh`,
`test-mt-admin-upgrade-clean-tree.sh` and
`test-mt-admin-upgrade-build-failure.sh` (WI#527).

**WI#456 runbook — kimi dispatch fails with `Connection refused (os error
111)`, no kimi ERROR lines in daemon.log:** one verified cause is refusal before the
container listens whenever a tenant store still holds a pre-WI#400 kimi
image (`USER 10002:10002`, or `USER unset`) while the rootful admin store
has no rebuilt copy — `_ensure_tenant_image`'s admin-store-empty branch keeps
the stale tenant copy in play, and `start_tenant_kimi`'s image-user guard
(`ic/scripts/mt-admin-lib/09-worker-config.sh`) refuses it loudly, leaving
the daemon-side `[[sandbox.external_workers]]` route hot against a dead
socket. WI#469 also allowed an earlier stale lane (especially pebble) to abort
the startup pass before Kimi was attempted at all. The isolation above fixes
that amplifier, **not** the stale image itself. Same class as the pebble
WI#452 — the boot-time liveness probe below covers both lanes.
**Remediation:**
`sudo ic/scripts/lunarwing-mt-admin.sh build-kimi-worker`, then
`start-tenant <name>` (or `start-worker <name> kimi`) — image distribution to
tenant stores plus the image-ID launch contract force-recreates the stale
container on the next start. Capture mt-admin's exit status and failed-lane
summary; rebuild each refused lane, not just the first one. Check
`sudo ic/scripts/lunarwing-mt-admin.sh status <name>` using the tenant's
registry-allocated ports, then verify the worker's authenticated WebSocket
handshake, readiness and a canary dispatch. Never substitute a bearer into
logs or command arguments. The 2026-10-22 image-recovery path was verified
end-to-end on temporary tenant
`kimi93test` (2026-10-22, item 93): fresh image `USER 0:0` at CLI pin 2.3.0,
container root with the setpriv task drop, WS handshake `101 Switching
Protocols` with the scoped bearer (401 with a wrong one), `/ready` true —
see `docs/ops/ITEM93_KIMI_WORKER_456.md`. The item also hardened the three
2026-10-22 hunter findings: WI#461 (the rootful workspace chown walk is
`if !`-guarded with a clean rc-1 refusal instead of a bare-command
set-e/errexit hazard), WI#462 (the task-uid PATH ordering at the setpriv
drop now keeps root-owned entries ahead of task-writable toolchain dirs),
and WI#463 (a bare-name `kimi` in
the drop argv now resolves through the bridge's own root-ownership-checked
PATH, failing closed on lookup failure; absolute `KIMI_BIN` overrides pass
through unchanged).
That historical reproduction is **not** evidence that today's reporting
tenants are repaired. WI#456 remains deployment-gated; WI#512's 2026-10-28
all-three-workers connection-refused report needs current host-side evidence.
This change neither rebuilds fleet images nor adds daemon boot-time liveness
probing (the latter is WI#464 — see "Dead worker socket is logged at boot"
below).

### Dead worker socket is logged at boot (WI#464)

A configured external worker whose socket is dead at daemon start used to
be invisible: `External workers configured: kimi, pebble, opencode` only
means the config parsed, and the first dial happened on the first dispatch,
where a refusal surfaced as a failed job and (on the blocking `wait=true`
path, fixed in the same change) produced no ERROR line at all.

The daemon now probes every configured external worker in a background task:
one real WebSocket handshake per endpoint (bearer + `lunarwing-agent-v1`
subprotocol + the worker's `ready` frame), bounded by a 5-second deadline
that is separate from the worker's dispatch `timeout_ms`. A dead or non-WS
socket therefore reads as unreachable.

Timing matters here. `start-tenant` and `restart-tenant` start the daemon
first and the worker containers afterwards (there is no
`After=lunarwing-<tenant>.service` on the worker units), so an immediate
probe would log a fault on every cold start and host reboot. The first pass
therefore waits a **30-second grace**, reports an unreachable worker as:

```
WARN External worker '<name>' not yet reachable at <host>:<port> (still starting?): <reason>
```

and confirms once the worker's own **120-second startup budget** has elapsed
(the worker Quadlets carry `TimeoutStartSec=120`, and the split launchers
wait up to 120s for the task runner socket before exec'ing the bridge); a
worker still dead then is promoted to:

```
ERROR External worker '<name>' unreachable at <host>:<port>: <reason>
```

Every endpoint of a load-balanced worker is dialed, so one line is emitted
per dead endpoint; when the worker is still usable through another endpoint
the line is `WARN ... endpoint <host>:<port> is unreachable (worker reachable
via another endpoint)`. A healthy fleet logs one summary line,
`INFO External worker liveness probe: all N worker(s) reachable`.

The start-time readiness pass in mt-admin (`check_tenant_worker_readiness`,
run at start/upgrade and as `worker-readiness`) polls the **remaining part of
each lane's 120-second start budget** (WI#994): every enabled lane's published
loopback port must accept and hold a connection. A bridge that has already
been up longer than the budget — or whose start time the runtime cannot report
— is probed once and reported, so a later `worker-readiness` costs a dead lane
a single dial. The pass that runs at start, restart or a recreating upgrade is
different: the bridge is seconds old and gets nearly the whole budget, so a
lane that never binds still holds the tenant lifecycle lock for up to 120 s —
that window is exactly what keeps a slow split lane from being reported dead.
A lane with no registry WSS slot is reported on the first pass (waiting cannot
allocate one). An explicit `LUNARWING_MT_WORKER_READY_WAIT_SECS=0` restores the
old single immediate probe, and an explicit value still caps the wait. A
healthy lane answers on the first dial. To answer "is this the right port and
does anything inside bind it" from the host, after that window:
`worker-listeners <tenant>` (published mapping + in-netns binds, with
`MISSING`/`UNREACHABLE`/`MISMATCH`/`UNCONFIRMED` findings) and `status
<tenant>` (per-lane `listening` / `dead (...)` verdict).

The probe never sends job content, never logs the bearer token, never fails
boot, never disables a worker, and never changes dispatch: a dead configured
worker still lets the daemon start, and its first dispatch still reports
`ExternalWorkerConnectionFailed` exactly as before. It works single-node and
multi-tenant from the WS URL the daemon already has; it does not consult the
mt-admin ports registry.

A 5-minute re-probe logs only on a state change (reachable→unreachable and
back), so a worker that dies after boot also produces an ERROR line before
the next dispatch. `lunarwing doctor` lists each configured worker with a
live reachable/unreachable result and endpoint under the External-workers
check (it probes live because doctor is its own process; the daemon's own
in-memory snapshot is not readable across processes).

Cosmetic note for the opencode and opencode2 lanes: the probe connection is
a hub client, so their bridge state file can flip `ready` to false while the
probe was the only connection (`updateState(connectionCount > 0)` on close).
Their units and the image HEALTHCHECK read `/health`, not `/ready`, so this
has no lifecycle effect; only kimi's health check reads `ready`.

When you see a boot ERROR naming a worker, the cause is host-side: a stale
pre-WI#400 image in the tenant store, a crash-looping container, or a port
mismatch (the same class as WI#452 for pebble and WI#456 for kimi — follow
those runbooks above). The probe is the detection signal, not the fix.

### Headless permission contract (WI#195, WI#206)

The Kimi worker runs every task through `kimi -p --output-format stream-json`,
a headless batch invocation with no TTY. WI#206 investigation against the
then-pinned CLI (2.0.2, verified empirically with a mock provider through the real
`-p` path plus bundle reading) established what print mode actually enforces:

- `-p` forces the **auto** permission policy regardless of
  `default_permission_mode` (`--yolo`/`--auto` are rejected alongside `-p`).
- The upstream dangerous-command guard is **skipped entirely in auto mode**
  (upstream code returns early for auto) — so with the old
  `dangerous_command_guard = false` bake, dangerous-class commands executed
  with no approval boundary at all. (Guard on/off changes nothing for
  stalls either: WI#195's stall no longer reproduces on 2.0.2.)
- `[[permission.rules]]` from `config.toml` never load in this version —
  user-configured deny rules are dead config.
- **PreToolUse hooks fire before permission checks in every mode**: exit code
  2 blocks the call and the stderr reason is returned to the model as the
  tool error — a bounded, explicit denial.

The worker therefore ships a fail-closed policy instead of blanket
auto-approval:

- `config/config.toml`: `dangerous_command_guard = true` (inert under `-p`
  today, but a future upstream change then fails closed) plus a `[[hooks]]`
  `PreToolUse` / `Bash` entry invoking the baked guard.
- `hooks/headless_command_guard.mjs`: denies privilege escalation
  (`sudo`/`doas`), power/disk destruction (`shutdown`, `reboot`, `mkfs`,
  `wipefs`, `mkswap`, `blkdiscard`, `sgdisk`, block-device writes including
  `/dev/mapper` and `/dev/disk/by-*` by redirection, `>|`, `of=`, `truncate`,
  `tee` or `cp`), fork bombs, remote-content-piped-to-shell, a decode command
  piped into a shell or an interpreter one-liner, recursive `chmod`/`chown` on
  system roots (including the bare `/`), a git command that discards
  uncommitted work, SSH agent use (the `/tmp/ssh-agent` mount path, the
  `SSH_AUTH_SOCK` variable and `ssh-add`), and deletion outside temp roots by
  `rm`, `find -delete`, `find -exec`/`-ok` with `rm`, `unlink`, `rmdir` or
  `shred`, `xargs rm`, `rsync --delete`/`--remove-source-files`, an `mv` of
  the guard's own trees, every member of `tar --remove-files`, or a Python,
  Perl, Ruby or Node one-liner. Every rule is checked on the original text and
  again on a shell-word view that drops quote characters and one level of
  backslash escaping, so `"sudo"`, `\sudo` and `/usr/bin/sudo` still match the
  privilege rule, a piped interpreter matches through a path or an
  `env`/`exec`/`busybox` prefix (`| /usr/bin/env bash`), and the recursive
  `chmod`/`chown` rule covers `/` (WI#813) and the GNU long-option
  abbreviations of `--recursive` (`--rec` and longer, the shortest form
  getopt accepts — `--recursiv` and `--rec` no longer pass; WI#843). The hook also
  joins shell line continuations for every rule, not only `rm`: bash builds one
  word from a backslash-newline pair, so a continuation inside a denied word is
  checked on the joined text (WI#813). It cannot tell a real quote from an
  apostrophe in a heredoc body or `$'…'`, so it reads the command three ways,
  whatever the quote state: every backslash-newline pair dropped (a
  continuation), every pair as a space (the line break that ends a comment or
  stays in quoted text), and pairs dropped outside single quotes but spaces
  inside them. Every rule is checked on each reading (WI#810). Absolute path
  tokens are also read lexically resolved, so `//etc`, `/./etc` and
  `/tmp/../etc` are the roots they resolve to (WI#826); normalising only adds
  a reading, so the raw spelling stays checked too. The non-`rm` deletion
  shapes use the same temp-root test as `rm`: the `find` start paths, the
  `find` that feeds an `xargs rm` in the same pipeline (with no `find`, the
  deleted set is unknown and the call is denied), the `rsync` destination for
  `--delete` and its sources for `--remove-source-files`, `tar --remove-files`' members (WI#849; a
  `-T`/`--files-from` list is unverifiable and denies, and a relative member
  — such as one below `-C` — is refused like every relative operand), every
  operand of a Perl deletion's comma list, and the first argument of a
  `rmtree`/`rmSync`/`unlink`-style call in another interpreter one-liner (a
  non-literal argument is denied as unverifiable). A rename is held to a
  narrower test (WI#849): an `mv` whose source or destination names, contains
  or sits inside the guard's own trees (`/home/kimi/.kimi-code`, `/app`, and
  `$KIMI_CODE_HOME`), or is a system root itself, is denied, because it moves
  a protected tree out of place and a later `rm -rf` of the new temp name
  would be trivially legal; `~`/`$HOME` are expanded, an operand holding a
  variable, a command substitution, `~user` or a find/xargs `{}` placeholder
  is refused because it can stand for any path, a `.kimi-code` component or
  a dot-glob that can match it counts wherever it appears, and any other glob
  stands for any name in its literal directory. GNU long-option prefixes
  (`--t=` for `--target-directory`) are read. Ordinary renames, a
  workspace `mv a b` or `git mv`, pass, and the command word is read like
  `rm`'s (`\mv`, `"mv"`). That shared
  test judges the **resolved** path (WI#830, from WI#812): each target's
  longest existing prefix and each safe root are passed through `realpath`
  (symlinks followed, not-yet-existing trailing components re-attached), and a
  target that cannot be resolved denies. A symlink under `/tmp` therefore no
  longer carries any deletion rule to its target, so
  `find /tmp/<link>/ -mindepth 1 -delete` denies as
  `rm -rf /tmp/<dir>/<link>/sub` does. A link that does not resolve yet also
  denies: its target can be created before the deletion runs, which would then
  remove through it. Deleting a link whose target is outside the temp roots
  denies even though only the link would go, and a link that resolves back
  inside the roots stays allowed. Words bash rewrites after the hook — `$`,
  backticks, quotes, globs, brace lists — and relative or `~` operands are
  refused before resolving, because the hook would otherwise check one shape
  and the deletion remove another; this is where a brace-list operand is
  contained (`rm -rf {/tmp/x,/home/kumo}` denies). Names the deletion creates
  rather than traverses are still allowed inside a temp root. One residual of
  the same class remains (WI#830 AIT-1): a link created **earlier in the same
  command line** does not exist at check time, so it cannot be resolved. A
  recursive or forced `rm` in a line that also creates a symbolic link
  (`ln -s`, `ln --symbolic`, `cp -s`, `cp --symbolic-link`) is therefore
  denied outright; other ways of creating a link in the same line, and a
  `find`/`xargs`/one-liner deletion in such a line, are the residual. The
  one-liner reader finds the eval flag after any number of options
  (`perl -MFile::Path -e …`), follows a deletion name bound by
  `from … import … as …`, `import … as …` or `x = shutil.rmtree`, resolves
  `getattr(module, 'rmtree')`, and reads Perl's `rmtree "dir"` /
  `unlink glob "dir/*"` deletion calls with or without parentheses, including
  every operand of a comma list; the `\"` and `\\` escapes a wrapping
  double-quoted shell word removes are unescaped first, because Perl never
  sees the backslashes (WI#840). `rmtree`/`remove_tree` option hashes and
  `rmtree`'s legacy numeric verbose/safe flags (second and third place of a
  call without an option hash) are not deletion targets (any other number,
  and any number given to `remove_tree`, is a path), an operand must be one string
  literal ending at `,`, `)`, `;`, `or`/`and` or a statement modifier (a
  concatenation, `&&`/`||`/`//` or other expression denies as unverifiable), and `glob(…)`, `<…>`, `qw(…)` and the implicit-`$_` forms are
  read as deletion calls, while `qw(unlink)` stays text and a `qw(…)` list of
  temp paths may pass (WI#851). The decode side counts
  `base64 -d`, `xxd -r`, `rev`, `openssl base64 -d`, the decompressors
  (`gzip`, `zcat`, `bzip2`, `xz`, `zstd`, with their `*cat`/`un*` forms),
  `printf` with `\x`/octal escapes, a `perl`/`python3` base64 one-liner, and
  `tr` — but only a `tr` that deletes nothing, because `tr -d '\r'` normalises
  text. The git commands are recorded as denied because the loss is
  irrecoverable: forced `git clean` (a dry run — `-n`, `--dry-run`, `-fdn` —
  passes), `git reset --hard`, a whole-tree `git checkout`/`git restore`,
  `git checkout -f`, `git switch --discard-changes`, `git stash -u`/`--all`,
  and `git stash -a`; `git status`, `git stash` without those flags and
  `git restore <path>` stay ordinary work. `git restore .` takes the same
  verdict as `git checkout -- .`, which discards the same changes (WI#832).
  The long options are read by any GNU-unambiguous prefix (`git reset --har`,
  `git clean --for`, `git stash --includ`, `git switch --dis`), the same way
  the `rm` rules already read theirs (WI#841).
  The git discard rules and the recursive `chmod`/`chown` rule also read the
  shell punctuation bash glues to a word (WI#853): a subshell `(…)`, a `$(…)`
  or backtick body (also inside double quotes) and a glued `)` end the word
  around them, so `(git reset --hard)`, `$(git clean -fdx)` and
  `(chmod -R 777 /etc)` take the plain spellings' verdicts.
  An alias is refused before the verb is read (WI#842), because the alias
  name is an arbitrary verb the rules have never seen
  (`git -c alias.z='reset --hard' z`). An `include`/`includeIf` path does the
  same through a file, so it is refused with it, and section names match
  without regard to case, as git reads them (`Alias.z` is `alias.z`). Denied:
  an inline `-c` or `--config-env` naming such a key, the
  `GIT_CONFIG_KEY_*`/`GIT_CONFIG_PARAMETERS` environment spellings of the same
  `-c`, `GIT_CONFIG_GLOBAL`/`GIT_CONFIG_SYSTEM` naming a config file, and a
  `git config` call that names such a key (the classic form, `--add`, the
  `set`/`get` subcommands), renames a section into or out of one (the
  `rename-section` subcommand or `--rename-section` option), or opens the
  editor (`edit`, `--edit`, `-e` before the first operand). git's own value
  options (`-C`, `--work-tree`, `--git-dir`, …) are stepped over, and
  `git config`'s value options and long-option prefixes are read as git reads
  them (`--fil` is `--file`). A `git config` clause longer than 4 KB is
  refused unread. Accepted residuals: an alias already in a config file, one
  the task wrote directly (`>> .git/config`), one in a file `HOME` or
  `XDG_CONFIG_HOME` points at, and a key held in a shell variable
  (`GIT_CONFIG_KEY_0=$k`); the guard cannot read those cheaply. Like the
  other rules, this one reads quoted text too, so a command that only
  mentions `git config include.path` can be refused.
  What remains to the container, named as accepted residuals: deletion by a
  utility this hook does not classify (`truncate` on a file, `install`, `dd` to
  a file, `sed -i`, an `mv` or `tar` behind a variable command word, a
  rename by `rename` or an interpreter, an `mv` of a relative operand without
  a `.kimi-code` name after a `cd` into a protected tree or its parent), an
  interpreter body that is
  not one of the classified deletion or decode shapes (`os.system("rm …")`, a
  script file rather than a `-e`/`-c` one-liner, a language other than Python,
  Perl, Ruby or Node), a decoder this list does not name (`uudecode`, `bsdcat`,
  a `dd`-piped payload), a quoted separator inside a `-c` body that the
  quote-aware split still mis-reads, and mixed shapes beyond the readings
  above, which can still pass. The container stays the boundary.
  It checks lowercase and uppercase short flags and GNU long-option
  abbreviations (WI#795). This is a text check, not a shell parser: quoted
  arguments and heredoc bodies can be denied if they mention a blocked
  command. Use file editing tools to write that text literally. The container
  remains the security boundary. Unparseable payloads deny. `/app/config` and
  `/app/hooks` themselves are root-owned and read-only to the runtime user,
  but the effective config the CLI reads is not: it is the task-owned
  `$KIMI_CODE_HOME/config.toml` copy written by `entrypoint-task-setup.sh`
  (see "Per-task guard re-assertion (WI#847)" below). Since WI#848 the hook also denies a command that names the
  user-level MCP registration through its config directory
  (`$KIMI_CODE_HOME/mcp.json`, `~/.kimi-code/mcp.json`, the absolute home
  spelling, and a bare `mcp.json` after `cd`-ing there). That covers the
  measured shell-redirect, interpreter-json-edit and `sed -i` writes. A path
  assembled from fragments, or written by a script file, gets past the text
  rule; `kimi_task_executor.ts` re-materializes the entrypoint's registration
  before every spawn, so such an edit cannot reach a later session. A nested
  `kimi -p` a task starts itself reads whatever the file holds at that
  moment, which stays an accepted residual — the container is the boundary.
- `entrypoint-task-setup.sh`: materializes `$KIMI_CODE_HOME/mcp.json` from
  the root-owned `KIMI_MCP_SOURCE` (`/app/config/mcp.json`; WI#848) at every
  container start, validating it as a JSON object with an `mcpServers`
  object. It replaces any existing file — the old write-if-absent guard
  preserved a task's edit across restarts.
- `entrypoint.sh`: injects the guard + hook into any `KIMI_CONFIG_SOURCE`
  that lacks them, never exports `KIMI_CODE_DANGEROUS_COMMAND_GUARD` or
  `KIMI_CODE_TRUST_WORKSPACE` (unsets both in CLI and bridge mode), and
  keeps `KIMI_CODE_PERMISSION_MODE_REMINDER=0` (prompt noise for a
  fixed-mode worker). `KIMI_CODE_TRUST_WORKSPACE` is kimi-code 2.2.0's
  workspace-trust switch: a truthy value (`1`, `true`, `yes`, `on`) makes
  the CLI spawn every MCP server listed in the repo's `.mcp.json` or
  `.kimi-code/mcp.json` at startup, before any model turn and outside the
  hook (WI#411).
- `kimi_task_executor.ts`: scrubs `KIMI_CODE_DANGEROUS_COMMAND_GUARD`,
  `KIMI_CODE_PERMISSION_MODE_REMINDER` and `KIMI_CODE_TRUST_WORKSPACE` from
  per-task environments after every merge, so task-controlled
  `context.environment` cannot change the approval policy or grant
  workspace trust. Since WI#848 the runner (and the legacy in-bridge
  executor) snapshots `$KIMI_CODE_HOME/mcp.json` at startup and rewrites
  the file from that snapshot immediately before every spawn. The restore
  is same-uid best-effort between concurrent tasks, not a boundary: a task
  can still race the window, and a nested `kimi -p` it starts reads the
  file as it stands. What it removes is persistence — a finished task's
  registration cannot reach the next session.
- mt-admin no longer mounts the tenant SSH-agent socket into the kimi
  container (both the imperative `podman run` and the Quadlet), adds
  `no-new-privileges`, and bumps `KIMI_ROOTLESS_LAUNCH_CONTRACT` so existing
  containers force-recreate. Other worker lanes keep the socket.

WI#829 moves the SSH rule from the bare `/tmp/ssh-agent.sock` literal — a
spelling no lane ever has — to the mount the lanes actually use. A lane that
gets an agent mounts the directory `/tmp/ssh-agent` and exports
`SSH_AUTH_SOCK=/tmp/ssh-agent/ssh-agent.sock`; Kimi and LunarDepth get no
agent at all. The rule now denies the directory, the socket inside it,
`ssh -o IdentityAgent=<socket>`, the `SSH_AUTH_SOCK` variable, and
`ssh-add`, the step that loads a key into an agent. Direct key-file
authentication stays allowed, and that is a deliberate residual of this rule,
not an oversight: the Kimi lane has no agent, so `ssh -i <key>` and the
lane's own `~/.ssh` keys behind `ssh -T` are the same non-brokered path, and
key-based push is a supported worker action (`openssh-client` and `git` are
image packages). The rule's boundary is that the lane must not become a
credential broker — an agent socket, or an agent holding keys — not which
files the worker may read; reads of its own home stay ordinary work. Because
`ssh-add` is denied, an agent the worker starts itself holds nothing to
serve, so `ssh-agent` startup is not separately matched. The guard test pins
both halves: the real mount spellings and `ssh-add` deny, and `ssh -T
git@github.com` and `ssh -i <key>` stay allowed. The in-image smoke check
probes the same directory alongside the bare literal, so a reintroduced
mount fails smoke rather than passing the old path check.

WI#824 adds an `rm` word-assembly check alongside the raw and shell-word
checks. It reads simple IFS separators as whitespace and looks for destructive
options without expanding brace lists or running substitutions. It denies
ambiguous command words with recursive or forced flags and refuses expanded
`rm` operands rather than guessing which paths they name. Ordinary brace
lists in non-destructive commands still work. This is not a Bash evaluator:
it cannot resolve values from scripts, functions, or state set at runtime.
The hook denies if its synchronous analysis exceeds its budget
(`ANALYSIS_TIMEOUT_MS = 5_000`, WI#1018), before the CLI's hook timeout (the
lane sets `timeout = 10` for this entry in `config/config.toml`; the CLI
default, `DEFAULT_HOOK_TIMEOUT_SECONDS`, is 30 at 2.9.0, unchanged from 2.8.1).
A hook that times out or exits with an error yields no `block` decision in the
CLI's `blockDecision`, so the call proceeds — the shorter analysis budget is
what keeps the hook's own verdict in front of that. Rebuild the Kimi worker
image and recreate the worker to pick up the updated hook.

WI#833 adds a separate command-position check for Kimi's `server` and `web`
subcommands and common listener tools. Since WI#852 the Kimi list comes from
the 2.7.2 command definitions — re-read unchanged at 2.8.1 (WI#916) — and
also denies `kimi rc` (alias `kimi remote`) and `kimi vis`, which start the
Remote Control server or the session visualizer. A print-mode prompt is data, even if its text is one of
those names. Since WI#845 the check reads the pinned CLI's
option table: a value-taking option (`-m`/`--model`, `-p`/`--prompt`,
`--output-format`, `--skills-dir`, `--agent`, `--agent-file`, `--add-dir`,
and `-S`/`--session` with its optional id) consumes the next word, and an
option the table does not name is read both ways, so no option value can
become the "subcommand" and hide the real one. `kimi --model X server` and
`kimi --port 9000 server` deny, while
`kimi -p 'summarize the server logs' --output-format stream-json` still
passes. WI#839 reads through the shell punctuation
bash glues to a word: a subshell `(…)`, a `$(…)` or backtick substitution
(also inside double quotes) and a glued `)` or `}` are scanned as the command
they run, while quoted text that merely mentions `kimi server` stays data.
This check does not resolve dynamic command names or recognize every program
that can listen; the container's network policy remains the boundary. The
executor strips the relay URL and keeps
`KIMI_CODE_HOME` worker-owned (or unset), regardless of task input. Auto-update
and telemetry stay disabled. This change also requires a rebuilt Kimi worker
image and a recreated worker.

Verified end-to-end on 2.0.2: `rm -rf <non-temp>`, `sudo`, `shutdown`, and
`curl … | sh` are denied in ~3s with an explicit reason; ordinary commands
(`echo`, `grep`, `git status`, builds, tests) execute unchanged.

The hook is baked into the Kimi worker image. Tenants pick up WI#795, WI#826,
WI#829, WI#830, WI#832, WI#833, WI#839, WI#840, WI#841, WI#845, WI#852 and WI#853
only after rebuilding the image with the fix and recreating their workers; see
[Rebuilt image rollout](#rebuilt-image-rollout-image-id-contract).

### Per-task guard re-assertion (WI#847)

The guard registry the CLI actually loads is the task-owned copy, not the
baked one. `entrypoint-task-setup.sh` writes `$KIMI_CODE_HOME/config.toml` as
the task uid at mode `0600` inside `/home/kimi/.kimi-code`, so a task can
rewrite that file (`echo '' >`, `sed -i`, a heredoc, a Python one-liner,
`truncate -s 0`) and drop the `[[hooks]]` entry. The rewrite parses as valid
TOML, the CLI starts clean, and because setup runs once per container boot and
nothing re-asserted the hook afterwards, every later task in that container
ran unguarded.

`kimi_task_executor.ts` now calls `ensureGuardHook()`
(`scripts/guard_config.ts`) immediately before every spawn, as whichever
identity owns the file (container root in the single-container bridge, the
task uid in the delegated task runner; the in-place write keeps ownership and
mode so the CLI can still read it). The presence check is a small TOML
structure scan that blanks comments and multi-line strings, so a hook entry
that only *looks* registered (in a comment or a `"""` block) does not count;
an element carrying any key outside `event`/`matcher`/`command`/`timeout`
(an `enabled = false`, say) or a `timeout` other than `10` is not accepted
either, and neither is a `PreToolUse`/`Bash` element with a different command
(whether the CLI runs every matching hook or only the first is not pinned by
the contract gate, so the lane only vouches for configs where its own entry
answers for Bash). A repair appends the canonical WI#206 block and logs it.
Fail-closed:

- Managed shapes (identity drop or delegated runner) fail the task when
  `KIMI_CODE_HOME` is unset, when the file is missing/unreadable, or when it
  is not a regular file (a symlinked config is refused rather than written
  through).
- If the file ends inside an unterminated string or table, the appended block
  would not register; the task fails instead of spawning unguarded. The same
  applies when a task truncated or garbled the config: the repair cannot
  restore the operator's model/provider settings, so the CLI fails to start —
  a loud, fail-closed stop, not a silent unguarded run. Restarting the worker
  re-runs the setup script and restores the config from the baked source.
  A task that makes the file read-only after stripping the hook, or that
  leaves a rival `PreToolUse`/`Bash` entry behind, fails later tasks the same
  way: the failure is loud and a restart heals it, which is the intended
  trade against spawning anything unguarded.
- Host-side dev runs with no managed config (neither identity nor delegated
  runner) skip the check.

Accepted residuals, named so they are not mistaken for coverage: a task
running concurrently with a newly spawned one can still overwrite the file
between the re-assert and the new CLI's config read (the re-assert runs
immediately before the spawn to keep that window minimal); `mcp.json` in the
same task-owned home is not re-asserted (a task can register its own MCP
server, which the CLI spawns at startup outside the hook — the task already
runs as that uid, so this is guard-evasion, not privilege escalation, and it
is a separate change from this one); and `telemetry = false` /
`dangerous_command_guard = true` in the effective config are not re-checked —
telemetry is forced off by the executor's `KIMI_DISABLE_TELEMETRY=1` and the
upstream dangerous-command guard is inert under `-p`, where the hook is the
enforcement point.

## LLM endpoints for LLM-backed workers (WI#330)

The opencode, opencode2, and kimi worker images bake **placeholder** LLM
endpoints (`set-opencode-base-url.invalid`, `set-opencode2-base-url.invalid`,
`set-kimi-base-url.invalid` — the `.invalid` TLD is guaranteed NXDOMAIN).
Earlier images baked developer-network endpoints (an RFC1918 LAN address and a
NetBird MagicDNS name) that are unreachable from any other host; the MagicDNS
name also did not resolve inside the rootless worker containers on the MT
hosts where this was observed. Each entrypoint now **refuses to start** when
the placeholder survives to the effective runtime config (for opencode2 that
is `$OPENCODE_CONFIG` when the operator sets it), with a message naming the
missing env var, instead of dying at the first LLM request after N retries.

Multi-tenant provisioning has **no built-in LLM endpoint default**: `add-tenant`
fails loudly unless it is given `--tensorzero-url` (or fleet
`LUNARWING_MT_TENSORZERO_URL`), or `--llm-base-url` for a non-proxy tenant.
The tenant's TensorZero proxy uses its own `TENSORZERO_URL` from `proxy.env`,
not a fleet literal. systemd passes the validated URL as an argument; OpenRC
passes `--tensorzero-env` and loads the URL only after dropping to the tenant
(WI#376), so tenant data never becomes root-parsed init-script text. Existing
OpenRC deployments must first neutralize installed proxy units fleet-wide with
`render-units --all-proxies`, then update tenant proxy code before restarting.
The patched `upgrade-tenant` performs this mandatory neutralization before
service operations; see [the proxy URL boundary](MULTITENANCY-PRODUCTION.md#proxy-url-boundary-wi376).

mt-admin renders `OPENCODE_BASE_URL` / `KIMI_BASE_URL` / `OPENCODE2_BASE_URL`
into the tenant's `lunarwing.env`. Resolution order per worker:

1. Explicit per-worker flag (`add-tenant --opencode-base-url` /
   `--kimi-base-url` / `--opencode2-base-url`) or a later
   `configure-* --base-url` call.
2. An operator-set value already in `lunarwing.env` (any value without a
   `<KEY>_SOURCE=inherited` marker) — preserved across re-renders.
3. Inherited from the tenant's LLM endpoint: `--llm-base-url` /
   `LUNARWING_MT_LLM_BASE_URL` when container-reachable, else the tenant's
   TensorZero upstream normalized to `/openai/v1`. Inherited values are marked
   `<KEY>_SOURCE=inherited`, **re-derived on every render** (a TensorZero move
   reaches the workers without a per-worker `configure-*` call), and skipped
   by `export-tenant` so a migrated tenant re-derives them on the target host.
4. If none of those yields a URL and the worker is
   enabled, the render/upgrade fails loudly naming the fix — an unreachable
   default is never rendered.

Automatic inheritance excludes host loopback (`127.0.0.1`, `localhost`,
`[::1]` — inside a rootless container that is the container itself, and the
daemon's own proxy-loopback default is therefore never inherited) and known
overlay MagicDNS suffixes (`*.netbird.selfhosted`, `*.netbird.cloud`,
`*.ts.net`, `*.tailscale.net`). Use a numeric overlay/LAN IP or a public DNS
name. This is a hostname filter, not a network probe; operators must ensure
their chosen endpoint (including explicit per-worker overrides) is reachable.
Supplied URLs are shape-validated (http/https only, no whitespace or control
characters, no userinfo, no `%`) at `add-tenant` and `configure-*` time, and
written quoted.

**Upgrade note:** `upgrade-tenant` (and `patch-env`) backfills a missing
`*_BASE_URL` for every *enabled* worker from the tenant's endpoint —
`LLM_BASE_URL` when container-reachable, else the `proxy.env`
`TENSORZERO_URL`. Upgrade performs this preflight before stopping the tenant
or rebuilding worker images, and fails with services still running when no
endpoint is derivable. Pre-existing tenants therefore keep their workers
through the placeholder rollout; a tenant whose daemon endpoint
is itself loopback-only needs one explicit `configure-*` call.

Override knobs (no image rebuild; restart the worker afterwards):

```bash
sudo ic/scripts/lunarwing-mt-admin.sh configure-opencode  <name> --base-url <url>
sudo ic/scripts/lunarwing-mt-admin.sh configure-kimi      <name> --base-url <url>
sudo ic/scripts/lunarwing-mt-admin.sh configure-opencode2 <name> --base-url <url>
```

All three `configure-*` commands preserve omitted model/base URL values and
the URL's inherited marker. Model-only or Kimi API-key-only changes therefore
still follow future tenant endpoint changes and remain omitted from export;
only an explicit `--base-url` turns an inherited URL into an operator override.
Kimi trims model/URL overrides consistently while preserving API-key bytes.
For the standalone docker-compose developer path, the three `docker-compose.yml` files forward
the `*_MODEL`/`*_BASE_URL` keys from `.env`/the shell into the container; an
unset key still fails the entrypoint guard loudly.

The MR shell-harness lane exercises all three real entrypoint configuration
sections against the baked configs in isolated temporary directories (unset,
empty, whitespace, model-only, explicit URL, mounted config, and OpenCode 2's
effective `OPENCODE_CONFIG`). These checks stop before health/CLI startup;
whole-image builds remain the protected worker publication gate.

## Shared Protocol

All worker images use the `lunarwing-agent-v1` WebSocket subprotocol; the legacy `ironclaw-agent-v1` alias is no longer accepted. Messages are JSON envelopes with `id`, `type`, `timestamp`, `payload`. The worker sends `ready` on connect, receives `task_request`, streams `task_progress`, and sends a final `task_result`.

The terminal `task_result` status values on the wire are `success`, `error`, `cancelled`, and `timed_out`: every worker lane sends `error` for an honest failure, and each lane's `agent_comm_protocol.json` lists those four. `error` is also the failure term the daemon's own `tool_result` replies use. The daemon accepts `failed` as well — that is the word it stores and reports a failed result under (`Display for ExternalTaskStatus`, lower-case serde) — and both words map to the same failed outcome. Any other status is logged as unrecognized and still treated as `failed`.

### Gateway delegation recovery: wait for the job id (WI#478)

A rejected model draft is **not necessarily a terminal turn failure**. In
particular, `repl_argument_corruption` rejects the entire malformed REPL/tool
response before execution; no tool from that draft runs. The engine can still
recover with a fresh provider response and dispatch the job minutes later.
**Wait for the `create_job` result's `job_id` or a terminal turn outcome rather
than re-dispatching the request.** If the wait is unwanted, use `/interrupt` and
confirm the turn stopped; also check for an already-created job before retrying.
This guidance does not add an idempotency key or change job/approval policy.

Affected Engine V2 turns expose these additive, top-level fields in
`GET /api/chat/history`, including DB-backed/paginated history:

- `failure_kind`: the most recent model failure classification, such as
  `repl_argument_corruption`; never the raw provider diagnostic or rejected draft.
- `recovery_state`: `retrying`, `recovered`, `failed`, or `interrupted`.
- `recovery_attempt`: the engine thread's cumulative model-recovery attempt count.
- `error`: a safe explanation of the rejection/recovery and what to wait for.

While retrying, the history turn has `state: "Retrying"` and no `completed_at`.
A successful replacement draft changes it to `Processing` / `recovered`, which
still does **not** mean a job was created or finished. The final outcome changes
it to `Completed`, `Failed`, or `Interrupted` and supplies `completed_at`.
Recovery markers are tied to the originating persisted user-message id, survive
history reloads, and are not restored into model chat context. Older turns are
not backfilled from journals.

The user-scoped SSE event `turn_recovery` carries `thread_id`, `failure_kind`,
`recovery_state`, `recovery_attempt`, and the same safe explanation as `message`:

```json
{"type":"turn_recovery","thread_id":"…","failure_kind":"repl_argument_corruption","recovery_state":"retrying","recovery_attempt":1,"message":"The model draft was rejected before execution; no tools from that draft ran. Recovery attempt 1 is still running. Wait for the job id or terminal result; do not re-dispatch."}
```

`retrying` keeps the turn open; `recovered` means provider recovery succeeded,
not that the delegated job completed. `failed` means model recovery is unavailable
or exhausted; no automatic retry is running. Reconnect by reading history rather than treating a missing assistant
response as permission to send the same delegation again.

For a single delegation, the system/recovery prompt prefers the available
structured `create_job` tool with a plain-prose `description` and acceptance
criteria, without markdown fences or nested REPL drafts. Multi-step code work
can still use the REPL, and malformed-draft rejection remains enabled.

### Runtime control channel (WI#328)

External worker jobs are no longer fire-and-forget: while a task runs, the daemon can deliver follow-up prompts and text directives into it over the same per-task WebSocket connection. The channel is **capability-gated**: a worker advertises `capabilities: ["task_prompt"]` in its `ready` payload, and the daemon rejects prompts for jobs whose worker never advertised it (`ExternalWorkerControlUnsupported`, HTTP 400) instead of reporting a false "queued". Prompts submitted before the handshake completes are rejected as still-connecting (HTTP 409). Two envelope types extend the protocol:

- `task_prompt` (daemon → worker): `{task_id, seq, prompt, done}`. `prompt` is follow-up instruction text (TEXT directives only — validated daemon-side before enqueue; no shell/exec passthrough, 16 KiB cap, no NUL bytes). `seq` is monotonic per job for ordering and dedupe. `done: true` signals "no more prompts coming, wrap up cleanly" — it grants **one final wrap-up turn**: the daemon rejects every later prompt (HTTP 409) from the moment the wrap-up is accepted, and in the opencode worker the bridge closes the task's queue at accept time so a post-done frame is refused instead of queued-and-dropped. Workers must hold queued prompts until the current turn/LLM call ends — never mid-call.
- `task_prompt_ack` (worker → daemon): `{task_id, seq, accepted}` — a receipt meaning "the worker received and queued it". The daemon records acks only for seqs it actually delivered, and the persisted `control_ack` row carries the `accepted` flag (absent counts as accepted), so a worker-refused prompt is auditable as such rather than masquerading as delivered. A delivered seq whose ack never arrives (e.g. the worker's final-drain refusal races `task_result`) is persisted as an explicit `unacked` `control_prompt` row when the task ends, so the audit trail shows the gap instead of implying delivery.

Delivery is **at-most-once** and honest about it: the daemon's per-job control queue is bounded (32 in flight, 64 per job total — a full queue or cap rejects with HTTP 429), a failed send drops the prompt with a `delivery_failed` job event instead of killing the task, the queue is closed the moment the task's read loop exits (including at the start of the cancel handoff) so late senders get an explicit rejection (HTTP 409), and prompts still queued when the task ends are recorded as `dropped`. There is no redelivery; callers that need certainty should check the job event log for the `delivered`/`control_ack` rows. Every enqueue (with SHA-256 digest and length — never the prompt text), delivery, drop, and ack is persisted in the job event log (`control_prompt` / `control_ack` event types) for an auditable control history. Enqueued prompts do **not** extend the task's timeout/fuel budget.

From the agent side this is surfaced through `job_prompt`, which routes `external:`-mode jobs with a live task handle to the control channel instead of rejecting them — note that an "Always allow" approval grant on `job_prompt` now also reaches credentialed external workers, not just local sandbox jobs. From the browser side, `POST /api/jobs/{id}/prompt` routes the same way and job detail reports `can_prompt: true` only for running external jobs whose worker advertised the capability.

Worker support today: the **opencode** worker (`opencode4lunarwing`) consumes `task_prompt` — it validates frames bridge-side (positive integer seq, non-empty 16 KiB NUL-free prompt, per-task queue bound, seq dedupe), binds every queue to the connection that owns the task (a foreign socket's prompt or cancel is refused), injects queued follow-ups into the same opencode session at the turn boundary (session idle, gated against stale idle replays) framed as `FOLLOW-UP INSTRUCTION (seq=N) from the orchestrator`, closes the queue the moment a `done: true` prompt is accepted (the injected turn is the wrap-up turn), and closes it on every error/cancel/finish path so late frames are acked `accepted: false`. Its final `task_result` output accumulates every turn's canonical text — or the turn's streamed tool/text output when the assistant produced none — and a follow-up turn that fails or times out after the main turn banked completed output resolves as `success` with a `[control] follow-up seq=N failed/timed out` note (without completed output the failure/timeout stands — control notes alone cannot manufacture success), so a late "status?" can never turn finished work into Failed/TimedOut or replace the deliverable. The kimi, opencode2, pebble, and lunardepth bridges do not advertise the capability (pebble runs its CLI one-shot with no session to inject into) and therefore reject prompts explicitly.

`closed` seals **admission**, not consumption: already accepted prompts drain
in FIFO order through the final `done=true` turn. Any terminal failure, timeout
or cancellation records each remaining accepted prompt as
`[control] follow-up seq=N not run`. Permission-reply and SSE errors follow the
same policy as prompt errors. Preserving success requires actual completed
assistant/tool output; control notes alone cannot turn empty or permission-denied
work into success. Explicit cancellation remains `cancelled` and retains completed
output. The 16 MiB daemon WebSocket limit rejects oversized results; it does not
truncate accumulated output or guarantee delivery of an oversized deliverable.
The normal terminal path delivers the banked canonical turns joined. When no
turn was banked, the task resolves `error`; accumulated output is delivered as
diagnostics only (FG-1). Success is preserved through a failed or timed-out
follow-up only when a turn was banked (canonical assistant text, streamed
assistant text, or completed-tool output of that turn), including tool output
from a main attempt retried successfully with no text; a later failed
follow-up preserves that main turn's success (ER-1). For normally completed
turns, success is decided from completed output only: a turn whose sole stream
is a tool error or a transient-retry note banks nothing, so it resolves as an
empty-output (or denied-permission) error while the diagnostics stay in the
progress stream — the same rule in the opencode and opencode2 executors
(WI#386). Opencode2's explicit `session.execution.interrupted` settlement is
an exception: it retains its pre-existing behavior and may still succeed with
partial streamed text. Raw accumulated output feeds the delivered text on the
failure paths but never the success decision itself.

The daemon bounds prompts in UTF-8 bytes; the OpenCode bridge's additional
length check uses 16,384 UTF-16 units. Its queue holds at most 64 pending prompts.
Deduplication applies while admission is open; closed queues refuse redelivery
too. Invalid instructions retain valid task/sequence identifiers in refusal
acks; invalid identifiers themselves cannot be correlated.

Interop: pre-WI#328 workers that never send `task_prompt_ack` still function — the daemon tolerates missing acks and ignores unknown message types, and newer workers must likewise ignore `task_prompt` if they do not implement prompting (they simply omit the capability, and the daemon never sends them the frame).

### Job list lane attribution (WI#479)

`GET /api/jobs` now carries the lane on every entry, so attributing jobs during
multi-job testing no longer needs a detail call per job. Each `JobInfo` gains:

- `job_mode` — the same value the detail response reports (`external:kimi`,
  `external:pebble`, `harness`, …), **omitted** when the job is in the default
  `worker` mode, matching the detail response's omission rule.
- `worker_name` — the lane name for `external:<name>` jobs only, omitted
  otherwise.

Both come from the `job_mode` column already selected by
`list_sandbox_jobs_for_user` / the libSQL equivalent, so the list stays a
single query per source. Agent (non-sandbox) jobs have no sandbox mode and
report neither field. An optional `?mode=` filter accepts `worker`
(the default, also matching mode-less rows), `harness`,
`external` (any external lane) or `external:<name>`; the web Jobs table shows
a Mode column fed from the same field.

### Rebuilt image rollout (image-ID contract)

A worker container is bound to the image ID it was created from. `start-tenant` refreshes the tenant's rootless store with a rebuilt image (`_ensure_tenant_image`), but on OpenRC and the non-Quadlet fallback it then only `podman start`s an existing container, and an already-active Quadlet unit is not restarted, so a rebuilt image did not reach a running worker: the old container kept serving the old image until an operator removed it by hand (`restart-tenant` helped only on Quadlet hosts, where the unit re-runs `podman run`). This is how the kimi 2.2.0 image stayed in service without the WI#411/WI#412 fixes. Every worker lane (`pebble`, `opencode`, `opencode2`, `kimi`, `lunardepth`) now hashes the tenant-store image ID into its container contract (`_worker_launch_contract`, the same mechanism as the LunarVision/LunarVoice sidecar contracts), so `start-tenant` and `restart-tenant` force-recreate the container whenever the image ID differs from the one it was created from, on both init systems. The procedure after any worker change is therefore:

```bash
sudo ic/scripts/lunarwing-mt-admin.sh build-kimi-worker        # or build-<worker>-worker / build-tenant --with-<worker>
sudo ic/scripts/lunarwing-mt-admin.sh restart-tenant <tenant>  # logs "config changed for lunarwing-kimi-<tenant>; force-recreating"
```

Rollout note: the first `start-tenant` after upgrading mt-admin to this version recreates every worker container once, because the stored contract hash gains the image segment. The replaced image stays in the tenant store until the next rebuild's prune. `ic/scripts/tests/test-mt-admin-worker-image-contract.sh` pins the behaviour for all five lanes on both paths.

**Override env files are part of the contract (#1321 F1).** All five lanes
(`pebble`, `opencode`, `opencode2`, `kimi` and `lunardepth`) use a digest of
the optional `<tenant>/env/<worker>.env` file to decide whether to reuse
the task and bridge. On OpenRC and systemd, adding, changing or removing a
readable override causes mt-admin to recreate both containers on the next
worker start. On the first start after this upgrade, mt-admin also recreates
an existing pair with a readable override as the stored contract gains the
digest. Rewriting identical bytes leaves the digest unchanged.

For example, `configure-pebble --model` writes `PEBBLE_MODEL` to `pebble.env`.
When the bridge container exists, the command prints `stop-tenant <tenant>`
followed by `start-tenant <tenant>`. The `restart-worker <tenant> pebble`
used in the fleetfoot rehearsal also checks the contract on start. A model
change alone now triggers replacement, even with the same image.

`_worker_override_env_digest` reads a snapshot as the tenant (WI#390).
If the file is absent or the read fails, `_worker_launch_contract` omits
the override digest. That fallback applies only to the digest calculation:
`prepare_worker_task_launch` still needs a readable snapshot of a configured
override to stage the task environment. A failed read there can stop setup.
See `ic/scripts/tests/test-mt-admin-worker-override-env-contract.sh`.

**Which image is running now? (`worker-image`, WI#1336).** `status` reports the
revision in the tenant store and `worker-listeners` checks binds. Both can look
healthy while an older task or bridge container is still running. Use
`worker-image` to compare each role with the tenant store at inspection time.

```bash
sudo ic/scripts/lunarwing-mt-admin.sh worker-image <tenant>          # every selected lane
sudo ic/scripts/lunarwing-mt-admin.sh worker-image <tenant> pebble   # one lane
```

The audit leaves tenant configuration, images and containers unchanged.
Promotion requires separate authorization. As with other mt-admin commands,
the dispatcher can save an explicit `LUNARWING_CONTAINER_RUNTIME` choice
machine-wide in `/etc/lunarwing/container-runtime`. Leave that override unset
to use the host's existing runtime selection.

For each selected lane, the audit resolves `lunarwing-worker-<lane>:latest`
in the tenant store. It reads each container's running flag, status and image
ID together. Both task and bridge must report `Running=true`, `Status=running`
and the captured store ID. A stopped container retains its last image ID;
a paused or restarting container may still have `Running=true`.

The store and running roles each get labels from their captured **image ID**
using Docker or Podman's `Config.Labels`: `org.opencontainers.image.revision`,
`org.opencontainers.image.toolchain-profile` and, where applicable, the upstream
pin (`org.lunarwing.pebble.revision`, `org.lunarwing.lunardepth.revision` or
`org.opencontainers.image.kimi-source-ref`). An unavailable label is `unknown`.
The verdict uses IDs and state. The audit samples the store tag again after
checking both roles. If the tag moved or cannot be rechecked, repeat the audit
once the promotion has settled.

Exit 1 indicates a finding: a stale running image (`STALE`), a stopped,
missing or unreadable role, an absent or changing store image, or an
unconfirmed selection (`UNCONFIRMED`, WI#1300). Exit 0 means no findings
for the lanes checked. Unselected lanes are skipped.

**Configured override** reports only `PEBBLE_MODEL` in `pebble.env`. The
running task may still have the previous value until its container is
recreated. The audit reports `runtime model: unknown` and leaves the model
out of the image verdict. The tenant account checks and reads the file
through `tenant_read_regular_file_bounded` (WI#390). A missing, linked,
non-regular or unreadable file yields `not readable`. A file over 65,536
bytes yields `unknown` because a later assignment can override an earlier
one. Only a complete read can establish `unset`. Other lanes report `not read`.

Capture the report before and after an authorized promotion, close to job
dispatch. Compare the task ID and labels with the intended build and record
the model separately, holding it fixed where possible. These are separate
observations: containers can change between reads, and a later check cannot
identify which image handled a past job. WI#1336 still requires three
consecutive successful daemon jobs including a parallel turn and paired
receipts on WI#1321 alongside note 39453.
`ic/scripts/tests/test-mt-admin-worker-image-audit.sh` pins the contract.

**Upgrade rebuilds the containers (WI#796).** The image-ID contract only fires
when a lane's starter reaches its recreate path, so a lane that soft-skipped or
failed before it kept serving the pre-upgrade container while `upgrade-tenant`
finished green; on the derpy tenant that surfaced only as
`Connection refused (os error 111)` at dispatch. Both upgrade paths now call
`upgrade_refresh_worker_containers` after promotion: it distributes each
enabled lane's `:latest` image into the tenant's rootless store and removes the
bridge and task containers that still run a different image, so the following
start rebuilds them from the promoted image. It is idempotent (a lane already on
the current image is untouched), skips a deselected lane and an intentionally
stopped OpenRC lane, and only warns when an image cannot be distributed. On
OpenRC it stops each stale container's installed `-sup` supervisor before
removing that container. A failed supervisor stop warns and skips that removal
without changing boot registration or the lane's desired state.

**Unconfirmed selection (WI#1293).** Refresh confirms every lane before the
first image transfer. On OpenRC it also checks each selected lane's pause
state. An unreadable flag refuses the entire refresh. Check the upgrade log
for the last completed stage and the outcome of any rollback before restarting.

**If startup did not complete**, a persistent registry error can also block
worker configuration. The direct upgrade may roll back the images and remove
the rollback record, then fail to patch the environment and leave the tenant
stopped. The wrapper can exit during `add-tenant` (step 4), before the database
restore (step 5) and startup (step 6). Repair the named registry entries and
complete provisioning for the intended version. For rootless adoption, finish
and verify any pending database restore **before starting the tenant**.
`--keep-rootful` reuses the existing database.

**If only refresh failed and startup completed**, both upgrade paths return
nonzero and retain any promotion rollback record. Correct any invalid entries
for the named lanes in the ports registry. Set `tenant` to the affected tenant's
name and retry the refresh. After it succeeds, `start-tenant` recreates the
containers the refresh removed:

```bash
sudo ic/scripts/lunarwing-mt-admin.sh refresh-worker-containers "$tenant" &&
  sudo ic/scripts/lunarwing-mt-admin.sh start-tenant "$tenant"
```

Two related start-time refusals became loud in the same change. An enabled lane
whose image is absent now returns **3** (`image refused`) instead of a silent
`return 0`, and a Quadlet unit that exists but never starts returns **5**, named
by `worker_quadlet_start_failed` with the container log hint. Status 5 continues
the worker pass like 3 and 4 — one dead lane must not stop the others — but it is
listed under `failed worker lanes:`, so `start-tenant` returns 1 and
`upgrade-tenant` reports **upgrade incomplete** instead of a green summary.
`ic/scripts/tests/test-mt-admin-worker-container-refresh.sh` pins the refresh
step and `test-mt-admin-worker-startup.sh` pins the lane failure statuses.

mt-admin builds also stamp `org.opencontainers.image.revision` with the source checkout's commit (the `SOURCE_REVISION` build-arg every worker Dockerfile declares and CI already passed; mt-admin builds left it `unknown`). Standalone per-lane builds retain the live operator-checkout behavior: `-dirty` is appended when the worker directory has uncommitted or untracked changes and `unknown` is kept outside a git checkout, so a deployed image can be traced to a target commit:

```bash
podman image inspect -f '{{index .Config.Labels "org.opencontainers.image.revision"}}' lunarwing-worker-kimi:latest
```

For all five lanes, `build-tenant`, `build-all`, and pre-stop upgrade candidate
builds resolve the tenant checkout's HEAD as its owner and require the selected
worker directory to be clean. That SHA is the image's `SOURCE_REVISION`, but it
is a provenance identifier, not a trust boundary. The commit must already be an
object in the operator checkout and an ancestor of the release ref being
deployed. `build-tenant` and `build-all` use the operator checkout's current
local branch (`refs/heads/*`), or its HEAD commit as the ref when detached; the
tenant's branch name and detached state are never consulted. These default
builds accept any ancestor of that ref, including an older tenant commit when
the operator is detached. A 40-hex default ref does not itself impose an
exact-match rule.

Both upgrade paths instead resolve the explicit `upgrade-tenant --target` in
the operator checkout before tenant checkout. The target may name a local
branch, tag, remote-tracking ref, or commit. For an unqualified name, the
operator's `refs/remotes/origin/<name>` is tried before the local branch and
tag, so a stale local branch cannot silently select an older installation. Its
operator release ref remains the ancestry anchor, while the resulting full
commit is passed separately as the exact selected revision. The tenant is
checked out at that commit and its HEAD must equal it; an older on-release
ancestor or an off-release commit does not match and builds no image. Unknown
commits and selected commits outside the named operator release ref are
likewise refused before any image build.

Fetch and fast-forward the operator checkout's current local branch before a
default tenant build. Fetching only `origin/*` does not update that default, so
a tenant at the newer remote tip is refused until the local branch advances.
`--source-repo` / `LUNARWING_MT_SOURCE_REPO` selects the repository used to
clone or update the tenant checkout; it does not replace the operator-checkout
object and ancestry checks above.

The Dockerfile and context are extracted from `git archive` of that commit in
the operator checkout into a root-owned mode-0700 temporary directory. Links and
special files are refused, and the directory is removed on exit. Tenant-authored
working-tree bytes therefore never reach the rootful builder, and uncommitted
operator edits are excluded too. Standalone `build-<lane>-worker` commands keep
using the operator checkout directly. `build-all` retains its clean-source and
mixed-revision checks across tenants.

Podman builds retain `--network=host` because the affected hosts' default build
network cannot reach upstreams; this is an operator networking choice, and the
context is now the validated operator archive rather than a tenant directory.
It does not change the runtime per-tenant egress allowlist. Pebble's fat-build
smoke script is host-executed by root and likewise always comes from the
operator checkout (WI#507/WI#539). `test-mt-admin-pebble-build-inputs.sh` pins
these boundaries and the upgrade harness exercises the candidate call site.

### Upgrade ordering

Since the `ironclaw-agent-v1` alias was removed (2.1.1), a 2.1.1 daemon offers only `lunarwing-agent-v1` and cannot connect to a worker container that still only accepts the legacy name — every dispatch to such a worker fails the WebSocket upgrade (HTTP 400, no echoed subprotocol) and surfaces as an external-worker connection failure whose reason includes the `lunarwing-agent-v1` / `ironclaw-agent-v1` hint. Workers are protocol-compatible in the other direction (2.1.1 workers accept the primary name only, which pre-2.1.1 daemons also offer), so the safe upgrade order is **workers first, then the daemon**, or — simplest — recreate worker containers in the same maintenance window as the daemon. mt-admin managed upgrades (`build-tenant`, `build-pebble-worker`, `build-opencode-worker`, `build-opencode2-worker`, `build-kimi-worker`, each followed by `restart-tenant`) rebuild the image and, through the image-ID contract above, recreate the worker containers; only manual deployments can strand a legacy-only worker.

## Proxy Note

On networks with TLS-intercepting proxies (e.g., corporate networks), Docker builds will fail with "server certificate not trusted" errors. Either build on a network without MITM proxies, or add the proxy CA certificate to each Dockerfile before the `apt-get`/`apk` steps.


## v2.2.3.0 worker upstream re-check — WI#916 (2026-11-27)

### Post-window re-check (15:06Z)

**No pins moved.** SweetieBot posted the evidence and the maintainer choices in
[WI#916 note 23433](https://git.lunarwing.org/lunarwing/lunarwing2/-/work_items/916#note_23433).
Release times are from npm's `time` map for `dist-tags.latest` and GitHub's
`published_at` for the stable tags resolved by `git ls-remote --tags` on
`anomalyco/opencode`.

| Lane | Newest stable | Published (UTC) | 24-hour boundary (UTC) | Result |
|---|---|---|---|---|
| Kimi | `2.8.1` | 2026-11-26 11:55:36.675 | 2026-11-27 11:55:36.675 | Eligible; keep `2.7.2` pending the exposure decision |
| OpenCode 2 | `v2.4.2` at `fc31a485317970bcf6be7b431a9830aaef875731` | 2026-11-26 00:59:05 | 2026-11-27 00:59:05 | Eligible; keep `v2.3.2` pending the exposure decision |
| OpenCode v1 | `v1.19.6` at `f4e363c8295fa90a03dddc451882fffe8fbce357` | 2026-11-17 07:21:32 | 2026-11-18 07:21:32 | Re-checked; no newer stable v1 tag |

- **Kimi:** the `2.8.1` tarball's SHA-512 matched the registry and the temporary
  npm lock. Installed in a throwaway prefix at 15:09:21Z, after the window.
  The KAP feedback and attachment routes identified in `2.7.3` remain;
  dropping task-supplied `KIMI_CODE_FEEDBACK_BASE_URL` is not a feedback off
  switch. The note also asks for decisions on the changed interactive,
  provider, and session behavior. No new listener subcommand was identified.
  On the real CLI in a loopback-only namespace, the contract tests passed
  4/4 and a mock provider received the actual hook denial of `kimi web` as a
  tool error (an inert local shim stood in for the command). The hook alone
  refused 25/25 in-scope listener inputs without executing them. The candidate
  source still defaults to allow if the CLI's hook deadline expires or the
  hook errors; an explicit exit 2 still blocks. These are host tests and
  source findings, not image evidence.
- **OpenCode 2:** the candidate still gates Console watches and artifact
  operations, but it removed `mcp_events` and defaults automations to on.
  The unchanged OpenTunnel compile-out succeeds on retained `v2.3.2` source
  and stops before stubbing `v2.4.2` on flag resolver/registry drift. The
  existing maintainer questions still apply. No pin moved, so there is no
  candidate image for `console_policy_eval.py` or full bumped-image checks.
- **Record only:** `nanogpt-community/pebble` HEAD still equals the image pin
  `2d0f3786cbebb705cbd4f6212b0aaf47d8d8590b`. `lunarwing/lunardepth` on GitLab
  still has HEAD `4106cd15771d8c94d73bab22541fb4a980390de8`, ahead of image pin
  `ca905dfe5e998ebcac29f5c57b5ea04108498468`. Neither ref changed.

### Intake re-check (09:07Z, historical)

**Release review on hold; no pins moved.** SweetieBot recorded the release
metadata, source findings, and maintainer choices in
[WI#916 note 23349](https://git.lunarwing.org/lunarwing/lunarwing2/-/work_items/916#note_23349).
The 09:07Z check used the npm packument's `latest` dist-tag and `time` map,
and `git ls-remote --tags` on `anomalyco/opencode` with GitHub release
`published_at` timestamps. Both OpenCode tags below resolve directly to commits.

| Lane | Release | Published (UTC) | 24-hour boundary (UTC) | Result |
|---|---|---|---|---|
| Kimi | `2.8.1` (`latest`) | 2026-11-26 11:55:36.675 | 2026-11-27 11:55:36.675 | Inside its window at intake |
| Kimi | `2.7.3` | 2026-11-23 16:38:52.044 | 2026-11-24 16:38:52.044 | Eligible; `2.7.2` retained pending feedback decision |
| OpenCode 2 | `v2.4.2` at `fc31a485317970bcf6be7b431a9830aaef875731` | 2026-11-26 00:59:05 | 2026-11-27 00:59:05 | Eligible; `v2.3.2` retained pending exposure decision |
| OpenCode v1 | `v1.19.6` at `f4e363c8295fa90a03dddc451882fffe8fbce357` | 2026-11-17 07:21:32 | 2026-11-18 07:21:32 | Re-checked; no newer stable v1 tag |

Kimi `2.8.0` was superseded by `2.8.1` before its own window ended. Neither
`2.8.x` release was installed, built, or run. The registry tarball's SHA-512
matched the temporary `2.7.3` lock; its test install began at 09:11:28Z, after
the window. The repository lock and the worker image were not updated.

**Kimi.** The `2.7.3` registry bundle adds KAP feedback routes that can send
feedback and attach session/log data via an OAuth-backed gateway. Its new
`KIMI_CODE_FEEDBACK_BASE_URL` override is not set by the lane and is dropped
from task-supplied environment by `TASK_SETTABLE_KIMI_CODE_ENV`. That scrub
is not a feedback off switch. The decision to accept or pin off the feedback
surface is on the work item; no feedback route was exercised. The candidate's
`--help` and hidden server command definitions match the guard's listener list.
All 25 in-scope listener shapes were classified as denied without starting a
listener. With a loopback mock provider, the candidate returned an actual
PreToolUse denial as a tool error; the real-CLI contract passed all four tests.
Separate benign probes confirmed that a hook exit of 1 or a CLI hook timeout
still allows the Bash tool to run, unlike the guard's explicit exit of 2.

**OpenCode 2.** The `v2.4.2` source still gates Console watches and artifact
operations on their respective flags. It deleted `mcp_events`, so the wrapper's
`-mcp_events` no longer controls MCP event discovery. Automations now default
on via top-level config and can react to MCP events or run scheduled actions.
The unmodified OpenTunnel compile-out passes at the retained `v2.3.2` source
and stops on flag resolver/registry drift before stubbing `v2.4.2`. The local
`worker-exposure-policy-guard` command passed on the retained pins; this is
not a pass against `v2.4.2`. There is no bumped candidate image, so
`console_policy_eval.py` against one is deferred, as are full bumped-image
builds and CI proof. No wrapper, flag anchor, or base-image pins changed.

**Record only.** The image's Pebble upstream, `nanogpt-community/pebble`,
still has HEAD `2d0f3786cbebb705cbd4f6212b0aaf47d8d8590b`, equal to its pin.
`lunarwing/lunardepth` on GitLab has advanced to
`4106cd15771d8c94d73bab22541fb4a980390de8` from the image pin
`ca905dfe5e998ebcac29f5c57b5ea04108498468`. Neither is in scope for a bump.

### Feedback off control — maintainer decision B

[WI#916 note 23483](https://git.lunarwing.org/lunarwing/lunarwing2/-/work_items/916#note_23483)
approved disabling feedback, not either upgrade. Both Kimi image stages now
patch the installed CLI after `npm ci`. The patch checks the SHA-256 of the
reviewed bundle before editing it and fails on unknown versions or drift. It
makes built-in TUI feedback refuse before resolving a provider. On `2.8.1` it
also removes the Kimi Agent Protocol (KAP) feedback routes and capability and
makes the gateway refuse before reading `KIMI_CODE_FEEDBACK_BASE_URL` or
looking up credentials. Task env and the Bash guard are unchanged. Review
both feedback paths and refresh the patch's anchors when taking a later pin.

The offline contract suite passed seven tests on each patched bundle. An
authenticated loopback probe confirmed the capability is absent and all five
feedback routes return 404 even with the override set. The unpatched `2.8.1`
control still advertised that capability. A separate loopback provider fixture
received the existing Bash guard denial as a tool error from `kimi -p` on both
patched bundles; the inert command shim did not run.

The full local slim image build (`podman build --format=docker`) used revision
`5439291eeb22438bc006bbe8c1ada6e68dc73375` and the retained `2.7.2` lock. Its
regular suite passed 346 tests with seven skips; the offline real-CLI gate
then passed all seven tests. The same contract passed 7/7 on the final image
as the worker UID with a read-only filesystem and no external network. The
`2.8.1` contract ran against the patched npm bundle on the pinned Node base,
not as a bumped worker image.

**Pins stay unchanged.** Kimi `2.8.1` still needs the maintainer's interaction
and provider/session decisions. OpenCode 2 `v2.4.2` still needs its exposure
decisions, including what replaces the removed `mcp_events` gate; there is no
bumped image for `console_policy_eval.py`. OpenCode v1 `v1.19.6` is still the
newest stable v1 tag. Re-check the releases and run the full bump checklist on
the reviewed revision before promoting either pin.

### Re-check at 06:06Z, 2026-11-28 — no lane moved

**No pins moved.** This run re-read every lane at the head that carries the
merged feedback control and found no newer eligible release, so the holds in
[WI#916 note 23620](https://git.lunarwing.org/lunarwing/lunarwing2/-/work_items/916#note_23620)
stand unchanged. Release times come from the npm packument's `latest`
dist-tag and `time` map for Kimi, and from `git ls-remote --tags` on
`anomalyco/opencode` with GitHub release `published_at` for both OpenCode
lanes. Both OpenCode tags below still resolve directly to the commits shown.

| Lane | Newest stable | Published (UTC) | 24-hour boundary (UTC) | Result |
|---|---|---|---|---|
| Kimi | `2.8.1` | 2026-11-26 11:55:36.675 | 2026-11-27 11:55:36.675 | Window closed; hold `2.7.2` (`kimicode4lunarwing/Dockerfile:3`) |
| OpenCode 2 | `v2.4.2` at `fc31a485317970bcf6be7b431a9830aaef875731` | 2026-11-26 00:59:05 | 2026-11-27 00:59:05 | Window closed; hold `v2.3.2` at `c0ad18b402eb2827fc1ee71c171b1177b3fc02d1` (`opencode2.4lunarwing/Dockerfile:7-8`) |
| OpenCode v1 | `v1.19.6` at `f4e363c8295fa90a03dddc451882fffe8fbce357` | 2026-11-17 07:21:32 | 2026-11-18 07:21:32 | Re-checked; no newer stable v1 tag, lane unchanged (`opencode4lunarwing/Dockerfile:13`) |

Canary and pre-release builds were excluded; the only `canary` dist-tag is
`2.9.0-canary.20261127130549-5304618`. Nothing was installed, built or run in
this check. The `2.8.1` tarball still resolves to
`https://registry.npmjs.org/@moonshot-ai/kimi-code/-/kimi-code-2.8.1.tgz`
with `sha512-v64td7IvZp4Kd7LTNDs/KvTT/4QERkLNp2qZpJhYDOyb6ZwQDQgleo3qvTKbAg7nkWZjWx/ZNLhuhe2A+WLZqw==`,
the value [note 23620](https://git.lunarwing.org/lunarwing/lunarwing2/-/work_items/916#note_23620)
verified against the downloaded tarball and the temporary lock; its Node
requirement is still `>=22.19.0`. The committed lock
(`kimicode4lunarwing/kimi-cli/package-lock.json`) is unchanged and still pins
`2.7.2` at `https://registry.npmjs.org/@moonshot-ai/kimi-code/-/kimi-code-2.7.2.tgz`
with `sha512-Eq7512ssQH632Tg7C1LIK10CykToqF2lpBdkFjJ1IjSV86fMjEHpwxuKoo6fjh5XpCbwtKwijB0hTTbyDRLM9w==`,
matching `kimicode4lunarwing/kimi-cli/package.json`.

**Why neither candidate is taken.** The blocking items are maintainer
decisions, not verification gaps: the Kimi interaction/cross-session and
trust/provider/persistence choices of note 23433, and the OpenCode 2 exposure
choices, including what replaces the removed `mcp_events` gate. The feedback
row is already decided (B) and implemented in both Kimi image stages by the
patched `kimicode4lunarwing/scripts/disable_kimi_feedback.js`.

**Measured on this revision.** `.gitlab/scripts/check-worker-exposure-policy.sh`
(the `worker-exposure-policy-guard` job's command) exited 0 with both profiles
passing — `opencode2` and `opencode-v1` — and 186 tests across 10 suites; it
confirmed the forced `OPENCODE_FLAGS=-console_watches,-mcp_events,-artifacts`
(`opencode2.4lunarwing/scripts/opencode-exposure-guard.sh:181`), the wrapper
path in `entrypoint.sh`, and the managed policy. This is a retained-pin check,
not a pass against either candidate. With no pin moved there is no bumped
OpenCode image, so `console_policy_eval.py` against one is not applicable to
this hold.

**Green master pipeline.** The protected `master` pipeline for the merged
feedback control is green: pipeline 8870 (`merge_request_event`) and 8869
(`push`) both succeeded on `b94bbdf3237d`, the merge of
`aragents/kimil00p/v2.2.3.0` into `master`. `master` still allows no direct
push. This records the merge of the off control only; it is not acceptance of
a bumped worker pin.

**Unchanged guard inputs.** `KIMI_SERVICE_SUBCOMMANDS` still lists the same
five listener spellings (`kimicode4lunarwing/hooks/headless_command_guard.mjs:4750`)
and the task-env allowlist (`kimicode4lunarwing/scripts/kimi_task_executor.ts:72`)
still has `2.8.1`'s names scrubbed by default, including
`FEEDBACK_BASE_URL`. The hook deadline sentence at `:4506-4513` is
unchanged and still matches the read CLI behavior: exit 2 blocks, while a
hook error or CLI timeout can allow a call.

**Record only — no bump.** The Pebble image fetches
`nanogpt-community/pebble` (`pebble4lunarwing/Dockerfile:41`); its HEAD
`2d0f3786cbebb705cbd4f6212b0aaf47d8d8590b` still equals the image pin
`PEBBLE_REF` (`:1`). The LunarDepth lane reads
`lunarwing/lunardepth` (`lunardepth4lunarwing/scripts/image_config_policy.py:55`);
its HEAD `4106cd15771d8c94d73bab22541fb4a980390de8` remains ahead of the image
pin `ca905dfe5e998ebcac29f5c57b5ea04108498468`. Neither ref moved in this
check and neither is in scope for a bump.

**Next step.** Resume only after the maintainer decides the two open lanes;
then re-check the release windows, re-run the bump checklist
(`:1296`) from the reviewed revision, and refresh the feedback patch's
SHA-256 anchors and route anchors for the new bundle.

### 2.8.1 bump — WI#916 (2026-11-28)

**Re-check at 2026-11-28 21:06Z.** `@moonshot-ai/kimi-code` was read from the
npm packument's `dist-tags` and `time` map: `latest` is **2.8.1** (published
2026-11-26 11:55:36.675Z), and the only other tag is the canary line,
`2.9.0-canary.20261127130549-5304618`. `git ls-remote --tags` on
`anomalyco/opencode` still resolves the newest stable `v2.*` tag to **v2.4.2**
at `fc31a485317970bcf6be7b431a9830aaef875731` and the newest `v1.*` tag to
**v1.19.6** at `f4e363c8295fa90a03dddc451882fffe8fbce357`, so the opencode2
and opencode v1 lanes were re-checked and moved nowhere (the v2.4.2 port is its
own item, WI#947). Canary and pre-release builds were excluded.

**Pins, publication times and the 24-hour rule.** Publication times come from
the npm `time` map (kimi) and the GitHub release `published_at` (opencode).

| Lane | Pin | Found by | Published | Window ended |
|---|---|---|---|---|
| kimi-code | **2.8.1** | npm `dist-tags.latest` | 2026-11-26 11:55:36Z | 2026-11-27 11:55:36Z |
| opencode2 | **v2.3.2** @ `c0ad18b402eb2827fc1ee71c171b1177b3fc02d1` (re-checked, unchanged) | `git ls-remote` (newest `v2.*` tag) | 2026-11-18 01:35:12Z | 2026-11-19 01:35:12Z |
| opencode v1 | **v1.19.6** @ `f4e363c8295fa90a03dddc451882fffe8fbce357` (re-checked, unchanged) | `git ls-remote` (newest `v1.*` tag) | 2026-11-17 07:21:32Z | 2026-11-18 07:21:32Z |

2.8.1's window closed on 2026-11-27 11:55:36Z, before anything in this branch
was installed or run. **2.8.0** (2026-11-25 12:48:36Z) was superseded by 2.8.1
inside 2.8.0's own window and was never pinned, as were 2.7.3 (2026-11-23
16:38:52Z) and the earlier candidates recorded in the holds above. Both
opencode tags are lightweight: `git ls-remote` returns the commit directly and
no `^{}` line exists. `latest` is 2.8.1 and the taken pin is 2.8.1; the two are
stated separately because they need not agree (AHU-3).

**Files that moved together (kimi).** the Dockerfile `ARG
KIMI_CODE_VERSION`, `kimi-cli/package.json`, `kimi-cli/package-lock.json`,
`.env.example`, the `kimi` case of `.gitlab/scripts/build-worker-image.sh`
(`source_ref` and `KIMI_CODE_VERSION`), the hooks' service-list and option-table
comments (`hooks/headless_command_guard.mjs`), and this file's `KIMI_CODE_VERSION`
paragraph and guard section. A search for `2.7.2` after these edits returns
only historical mentions: the WI#804 bump entry above, the v2.2.2.0 hold
records, the guard test and executor comments that state what was verified at
that pin, the `disable_kimi_feedback.ts` reviewed-bundle table (2.7.2 keeps its
entry so the patch rejects it as an unreviewed bundle rather than passing it),
and `config/config.toml`'s note that the hook was verified there. None is a
live carrier: the Dockerfile default, the lock's resolved package and the build
argument are all 2.8.1.

**The reproducible pin is verified.** `kimi-cli/package-lock.json` pins
`node_modules/@moonshot-ai/kimi-code` at `2.8.1` with
`resolved`: `https://registry.npmjs.org/@moonshot-ai/kimi-code/-/kimi-code-2.8.1.tgz`
and `integrity`:
`sha512-v64td7IvZp4Kd7LTNDs/KvTT/4QERkLNp2qZpJhYDOyb6ZwQDQgleo3qvTKbAg7nkWZjWx/ZNLhuhe2A+WLZqw==`.
The downloaded tarball hashes to the same SHA-512 and to the registry's
`shasum` `d3f7318f3ee56ae879597ce5b2aaa5d830be0479`, and an `npm ci
--ignore-scripts` from the committed lock installs exactly 2.8.1. The package
still requires `node >=22.19.0`, satisfied by the pinned Node 22 base, and its
only optional dependency remains `@mariozechner/clipboard`. 2.8.1 bundles
`ws`, `chokidar` and `qrcode`, so the lock drops from 45 entries to 13 and no
lock URL other than the kimi tarball remains.

**The bump checklist is followed.** Item 7 was re-read from `:1296` and its
exposure questions answered below. `disable_kimi_feedback.js` was reviewed
against the 2.8.1 bundle: its SHA-256 `8239be59…` matches the reviewed entry
already in `scripts/disable_kimi_feedback.ts`, and both image stages keep
applying the patch after `npm ci`, so the built-in TUI feedback and the five KAP
feedback routes stay off without a runtime setting. The offline real-CLI gate
ran against the installed 2.8.1 CLI and passed 7/7, including the loopback KAP
probe that finds no advertised capability and 404s all five routes with
`KIMI_CODE_FEEDBACK_BASE_URL` set.

**Exposure review of 2.8.1 (WI#357).** The public `kimi --help` subcommand list
is unchanged from 2.7.2: `export`, `fork`, `provider`, `session`, `acp`,
`web`, `rc|remote`, `login`, `doctor`, `vis`, `install-desktop`, `app`,
`migrate`, `import-sessions`, `upgrade|update`. 2.8.1 adds one hidden command,
`server ensure-daemon`, which spawns or reuses a detached background server and
bridges stdio to its socket; it is a child of the hidden `server` command, and
`kimi server` is already denied by `KIMI_SERVICE_SUBCOMMANDS`
(`hooks/headless_command_guard.mjs:4750`, still `server`, `web`, `rc`,
`remote`, `vis`), so no new spelling is added to the guard and no new surface
reaches the maintainer. `kill`, `rotate-token` and `install-app` are likewise
children of `server`/`install-desktop` or local-only. Release notes 2.7.3,
2.8.0 and 2.8.1 were read for sharing, tunnels, pairing, service mode, remote
configuration, self-update and new feature flags; nothing in them adds an
inbound listener, a share target or an auto-update path.

**`KIMI_CODE_*` inventory.** A literal-name scan of the shipped `.js`/`.mjs`
bytes finds 107 `KIMI_CODE_*` names in 2.8.1 against 108 in 2.7.2. Added:
`FEEDBACK_BASE_URL` (confirmed read; the patched bundle no longer reads it,
and it stays off `TASK_SETTABLE_KIMI_CODE_ENV`, so a task cannot supply it).
Removed: `EXPERIMENTAL_SUBAGENT_FORK` and `EXPERIMENTAL_TOOL_SELECT`. The lane
sets `HOME`, `LLM_HEADERS_TIMEOUT_MS`, `NO_AUTO_UPDATE`,
`EXPERIMENTAL_PROMPT_PREDICTION=0` and `EXPERIMENTAL_FLAG=0`; the executor
drops `DANGEROUS_COMMAND_GUARD`, `PERMISSION_MODE_REMINDER`, `TRUST_WORKSPACE`,
`REMOTE_CONTROL_RELAY_URL` and both experimental switches from task input;
`VERSION` and `IMAGE_VERSION` stay the only task-settable names (metadata). Every
other name is scrubbed from task input by the WI#833 allowlist, so a new one
reaches the CLI only if the lane or the operator supplies it.

**The B row is enforced and tested (maintainer note 23483/23814).** Prompt
prediction resolves from its own env first, then the `[experimental]` table of
`$KIMI_CODE_HOME/config.toml` (which a task owns and can rewrite), then
`KIMI_CODE_EXPERIMENTAL_FLAG` (2.8.1 `dist/main.mjs` `FlagService.explain`).
The executor now forces `KIMI_CODE_EXPERIMENTAL_PROMPT_PREDICTION=0` and
`KIMI_CODE_EXPERIMENTAL_FLAG=0` after the task merge, like the auto-update and
telemetry switches, so no task-supplied value and no rewritten config can turn
either on. `kimi_task_executor_test.ts` covers the drop and the forced values.
No other interactive web/session input is reachable from the headless lane: the
worker runs only `kimi -p --output-format stream-json`, never a web server, and
those inputs live in the Web/TUI clients.

**The three A checks (trust, provider and persistence).** One worker owns its
state: `KIMI_CODE_HOME` is a per-tenant named volume
(`kimicode4lunarwing/docker-compose.yml`) and no session or lock store is shared
between containers, so cross-host lock reclaim has nothing to reclaim. Only the
baked servers are registered: `config/mcp.json` holds the single `lunarwing`
stdio server, the executor snapshots and restores that file around every spawn
(WI#848), and the guard denies a task that writes it. Provider media fetches
stay inside the per-tenant egress allowlist (`lw-egress-<tenant>`), which is the
boundary for any new fetch path.

**Guard proven end to end at 2.8.1.** A real `kimi -p --output-format
stream-json` run against a loopback OpenAI-compatible fixture, with the baked
`[[hooks]]` PreToolUse entry and an inert local `kimi` shim on PATH, requested
`kimi web`. The next provider request carried the tool result
`<system>ERROR: Tool execution failed.</system>` with
`headless-guard: denied — kimi service mode from a task: kimi web`, and the shim
marker never appeared. Hook unit tests pass 147/147 at this revision, and the
executor suite passes 33/34 with one root-only skip.

**Hook failure and timeout, re-read at 2.8.1.** Unchanged from the sentence at
`:4506-4513`: `runHook` maps exit 2 to `block`; a hook that cannot start, exits
with another code, or exceeds its `timeout` (the lane sets 10 s) yields an allow
result with a logged `hookExecutionError`, and `blockDecision` only blocks on an
explicit `action: "block"`. The guard's own two-second analysis deadline still
fits inside that, so the sentence stands.

**Local image.** A Docker-format slim Kimi worker image was built with
`podman build --format docker` from a `git archive` of `6bb2c6759` — the
branch revision that carries the pin, the lock, the executor switch and the
docs — with the unmodified base digests and Debian snapshot
(`20261105T082236Z`). All 35 steps ran, the image tagged as
`localhost/lunarwing-worker-kimi`, and its builder stage passed `npm test` and
the offline real-CLI gate. Out-of-band checks on the shipped image, all with
`--network=none` and as UID 10002: `require('/opt/kimi-cli/package.json')`
reports `2.8.1`, `dist/main.mjs` is root-owned mode 0555 with the feedback
refusal applied, the installed `/app/scripts/kimi_cli_contract_test.js` passed
7/7, and the in-image `headless_command_guard_test.js` reported 147 tests with
**0 failures** (146 pass, one filtered) when run from a writable working
directory — run from `/app`, five of its tests fail at `mkdtempSync` because
that directory is 0555 to the task uid, which is a harness path, not a guard
verdict; the image's own `npm test` gate runs from `/build/scripts` as root and
is unaffected. The
commit that adds this entry touches only this document, so the built revision
is the last code-bearing one. A protected pipeline on the exact head is the
remaining gate and is not claimed here.

**No opencode2 pin moved, so `console_policy_eval.py` has no candidate.** The
wrapper's forced `OPENCODE_FLAGS=-console_watches,-mcp_events,-artifacts`
(`opencode2.4lunarwing/scripts/opencode-exposure-guard.sh:181`) and the
v2.3.2 anchors are unchanged by this branch; `v2.4.2` is WI#947, and its
removed `mcp_events` gate plus the changed flag registry are that item's work,
not a side effect of this one.

**Record only — no bump.** `git ls-remote https://github.com/nanogpt-community/pebble HEAD`
returns `2d0f3786cbebb705cbd4f6212b0aaf47d8d8590b`, equal to `PEBBLE_REF`
(`pebble4lunarwing/Dockerfile:1`) and to the repository the image fetches
(`:41`, `nanogpt-community/pebble`). `git ls-remote https://git.lunarwing.org/lunarwing/lunardepth HEAD`
returns `4106cd15771d8c94d73bab22541fb4a980390de8`, ahead of the image pin
`ca905dfe5e998ebcac29f5c57b5ea04108498468`. Neither moved in this check and
neither is in scope for a bump. The Pebble record names `nanogpt-community/pebble`
as the repository it read, which is the one the image fetches; the v2.3.2 entry
above names `pebble-dev/pebble` and is not the repository this image builds
from (AJA-4).


## OpenCode 2 v2.4.2 exposure-control port — WI#947 (2026-11-29)

### Release window, reproducible pin, and moved files

**Fresh window check at 2026-11-30 00:04:13Z.** `git ls-remote --tags` on
`anomalyco/opencode` resolves `v2.4.2` directly to
`fc31a485317970bcf6be7b431a9830aaef875731`. Its GitHub release was published
2026-11-26 00:59:05Z and its 24-hour window closed 2026-11-27 00:59:05Z. The
only newer stable tag is **v2.4.3** at
`4e517ca4987fd57daffef1b47dd16c31c165b114`, published 2026-11-29 19:38:33Z;
its own window does not close until **2026-11-30 19:38:33Z**. It was not
installed, built, or run. v2.4.2 is therefore the newest stable release
eligible for this bump. The v2.4.2 source archive was fetched only after its
window had closed, and the archive was checked against the tag commit above.

OpenCode v1 remains **v1.19.6** at
`f4e363c8295fa90a03dddc451882fffe8fbce357`; Kimi remains **2.8.1**. Neither
lane's files changed. Base images, Bun 1.4.4, Node, and
`DEBIAN_SNAPSHOT=20261105T082236Z` are unchanged.

The live carriers moved together: `opencode2.4lunarwing/Dockerfile`'s
`OPENCODE_VERSION`/`OPENCODE_REF` and the opencode2 case of
`.gitlab/scripts/build-worker-image.sh` (`source_ref` and both build args).
The exposure wrapper, policy assert, compile-out, managed config, image
evaluator, and their tests changed with them; the lane `AGENTS.md`, README,
and this operations record document the new contract. A full-tree search for
the old commit and `OPENCODE_VERSION=v2.3.2` finds only historical mentions in
this file's earlier bump/hold entries. No live build or image carrier retains
the old pin.

### The v2.4.2 registry and enforced controls

The reviewed registry has 14 keys: `artifacts`, `compaction_jobs`,
`console_watches`, `full_codemode`, `home_memory`, `machines`, `mcp_skills`,
`media_blob`, `model_speeds`, `opencode_api`, `project_overlay`,
`recommended_api`, `sqlite_fts`, and `todo`. `automations`, `mcp_events`, and
`video_generate` are gone. The old `aliases` export (`schedules` to
`automations`) and its resolver fallback are gone too; the compile-out now
refuses their reappearance instead of carrying dead alias handling.

The wrapper owns `OPENCODE_FLAGS` on every start and forces six explicit
negatives. These are environment overrides, so they outrank a workspace's
`experimental` block and `all_flags`:

| Flag | Worker decision and reason |
|---|---|
| `console_watches` | Off: hosted Console event watches are a remote instruction channel (WI#609). The exact two-line gate and its single `syncWatches` call survive. |
| `artifacts` | Off: the Console artifact publisher is an outbound publication path (WI#785). Its eight `requireEnabled` operations remain gated. |
| `mcp_skills` | Off: MCP-provided skills are a new remote instruction channel; a server offering skills stops supplying ordinary instructions and supplies skill files instead. |
| `machines` | Off: a tool path could name another machine and act on its files and processes. |
| `home_memory` | Off: persistent home memory adds a maintenance session and reads prior home-folder conversations. |
| `project_overlay` | Off: a per-project personal config directory would rank above the repository and add another configuration/instruction layer. |

`exposure_policy_assert.py` and the compile-out carry identical reviewed key
tuples, with a test binding them. The assert rejects a negative that is not in
that registry; its test reintroduces `-mcp_events` and fails. The compile-out
parses the actual registry and requires exact equality, verifies the v2.4.2
SHA-256 of the registry, facade, and resolver, and fails a deliberately changed
anchor. The measured source counts are `OpencodeWatches` in three scanned
files and the literal `Flag.Overrides` in zero. The second count is unchanged
from v2.3.2; the study suggestion that it became one did not reproduce on the
exact tag.

**MCP events are compiled off, not pinned by a dead flag.** At v2.4.2 the
connection passes `events: true` unconditionally, and the plugin and
`list_mcp_events` tool no longer self-gate. The compile-out anchors the sole
event-enabled production connect block and the client's extension declaration,
notification handlers, and exposed-stream gate, then writes `events: false`.
An attached-client connect call that does not request events is intentionally
left alone. A second event-enabled call or drift in any anchor fails before the
OpenTunnel stub is written. The exact-tag run passed and changed the one
connection to `events: false`; changing that line back to
`events: input.mcpEvents` in a separate copy failed closed as required. The
compile-out suite passes **34/34**, including alias resurrection, a second
event-enabled path, and each client-gate drift.

**Automations are off above task config.** `config/managed/opencode.json` now
carries `automations: false` beside the existing nine policy statements, and
no other ordinary managed key is allowed. This is the one layer that outranks
a task-writable project document; putting the key only in `OPENCODE_CONFIG`
would not satisfy the requirement. The exposure suite passes **90/90** and
rejects a missing, true, string, or null automation value. The built-image
evaluator passes **14/14** unit tests for its verdicts and makes a real project
`opencode.json` with `automations: true`; its result is `AUTOMATIONS DISABLED —
managed false outranks the project document's true`.

**Remote MCP `auto` negotiation is a recorded residual.** Both baked remote
servers (`context7` and `exa`) leave `protocol` unset, so v2.4.2's default is
`auto`: try the newer protocol, then fall back to the legacy handshake. That
path is reachable and is required for those ordinary MCP connections; it is
not itself an event or skill grant. MCP event declaration/subscription is
compiled off and `mcp_skills` is pinned off. Remote endpoints remain bounded
by the per-tenant egress allowlist. The `list_mcp_events` tool may still be
registered, but with `events: false` the client neither declares the extension
nor exposes its event stream.

### Other new surfaces and release-note decisions

The v2.4.0, v2.4.1, and v2.4.2 release notes and the corresponding source were
reviewed for tunnels, pairing, sharing, listeners, service mode, remote config,
self-update, outbound publication, and new instruction channels.

- **Video generation:** `video_generate` is gone and `generate_video` needs no
  flag. The lane configures only its TensorZero text model, no video model, so
  the tool has no backend in the baked worker configuration. Adding a provider
  remains an explicit configuration action bounded by the tenant egress
  allowlist; this is recorded as a residual rather than claimed unreachable by
  a flag that no longer exists.
- **Desktop browser and imported sign-ins:** these belong to the desktop app,
  which this headless worker does not ship or start. No desktop browser profile
  or sign-in import is configured. Session browser persistence after an
  automation wakeup is moot while automations are disabled.
- **Floating plugin updates and plugin instructions:** the baked plugin is the
  root-owned absolute local directory `/app/scripts/lunarwing_tool_plugin`, not
  `name@latest`, a range, branch, or `semver:` range, so the new periodic update
  path has nothing to update. Project-supplied plugins remain the pre-existing
  task configuration surface, not a newly trusted baked instruction source;
  outbound fetches stay inside the tenant egress allowlist.
- **Claude Agent web search and `report`:** the lane does not configure a
  Claude Agent provider. `report` is an explicitly invoked skill, not a new
  daemon-dispatch or publication channel; any web search remains subject to
  the same permissions and egress policy.
- **Other registry flags:** `opencode_api` is both opt-in-only and local-only,
  hence off in this release build. `todo` became opt-in-only. `media_blob`,
  `recommended_api`, `model_speeds`, and `compaction_jobs` change storage,
  model selection, or compaction metadata without adding a new host or remote
  instruction source. `full_codemode` can expose other-session interruption
  and `sqlite_fts` can index/read other sessions in the same worker database;
  neither crosses the worker's existing authority boundary, because jobs that
  share a task container already share authority. They remain release-default
  off unless a task deliberately configures otherwise, and are recorded here
  rather than silently inherited.
- **Well-known remote config, service, pairing, sharing, and self-update:**
  their existing controls are unchanged. The wrapper still refuses URL-backed
  `auth login`, service/pairing and upgrade/update; `service.json` is reset to
  disabled at boot, `share` stays disabled, and
  `OPENCODE_DISABLE_AUTOUPDATE=1` remains in the image.

### Source, lane, and image verification

- `prepare_reproducible_build.py` passes on the exact v2.4.2 build script.
  The upstream lock still selects `@typescript/native` as
  `npm:typescript@7.1.0-beta` with binary `bin/tsc`; the SDK TypeScript gate
  passes. The SDK assertion finds all six bridge method paths, both known-stale
  paths absent, and all eight event literals in the pinned `V2Event` union.
- The exact-tag compile-out passes; the separate deliberately drifted copy
  fails as described above. The OpenTunnel importer surface remains exactly
  `run`/`ensure`/`hostname`, no `@opentunnel` import survives, and the built
  binary's marker scan is clean.
- `.gitlab/scripts/check-worker-exposure-policy.sh` passes both OpenCode
  profiles and every nested suite. `.gitlab/tests/test_goal1_ci.py` passes
  **306/306**. Shell/Python syntax checks and `git diff --check` pass.
- The rootless Docker-format image build completed all builder and runtime
  steps at code-bearing revision `5aac1ed1ee84fbdc1fde5182728d0a193bb2ffdb`
  (later changes are documentation only). The final image ID is
  `0ff7013e6c24cd305eb068d95fe379b999ba2bc060e271ca30c51d78447fc06c`.
  The in-image suites passed: all nine Bun suites, compile-out **34/34**,
  exposure **90/90**, console evaluator **14/14**, entrypoint **18/18**, image
  config **11/11**, runtime smoke **50/50**, reproducible build **3/3**, and
  study-notes config **8/8**. The started-entrypoint smoke passed **5/5** in a
  private network namespace, and `opencode --version` was asserted as
  `opencode v2.4.2`.
- This host's rootless `crun` cannot create its seccomp cache (`linkat`:
  `Operation not permitted`), so the successful builds used
  `--security-opt seccomp=unconfined`; the image's own policy was unchanged.
  A `chroot`-isolation attempt was not accepted as evidence because it let the
  runtime smoke see host listeners despite `RUN --network=none`, and that smoke
  correctly failed. No smoke or assertion was bypassed.
- `console_policy_eval.py` completed all **11 runs** against the candidate
  with no external network. Existing results hold: Console content and config
  merge withheld, a project allow cannot lift the deny, organization-qualified
  credentials are covered, Console policy statements are neutralized, and
  ordinary permission deny/ask behavior survives. The new result is
  `AUTOMATIONS DISABLED — managed false outranks the project document's true`.
  The evaluator used a temporary Podman launcher solely to apply the host's
  required seccomp option; its source and assertions were unchanged.

**Final artifact verification.** The Docker-format inspect carries the required
healthcheck and complete runtime config. The local export passed
`verify-opencode2-exposure-out-of-band.py`: full environment and runtime config,
tar-header ownership/modes, checkout-owned `/app` bytes, wrapper and real-binary
metadata, OpenTunnel marker scan, managed directory, and managed automation pin
are all clean. The 11-run `console_policy_eval.py` was then repeated on this
final image with the same all-pass results above. The worker build-argument
suite passes **29/29** and the out-of-band verifier's own unit suite passes
**50/50**. An earlier OCI-format local inspect lacked healthcheck fields and
was correctly rejected; no verifier rule was relaxed.

### Remaining protected acceptance

No protected pipeline has been run by this local work. The exact-head MR
pipeline must still show `worker-exposure-policy-guard`, `worker-opencode2-ts`,
the OpenCode 2 candidate, scan, and exposure-verify jobs green. The protected
candidate-versus-uncached-clean-rebuild digest comparison and a protected
post-merge master pipeline are not claimed. No tenant rollout or live-model
dispatch was performed. The release window must be checked again at merge time;
v2.4.3 becomes eligible only after its own window closes.

## OpenCode 2 v2.4.3 pre-window source review — WI#976 (2026-11-30)

### Hold: the release window has not closed

SweetieBot checked the release and tag state at **2026-11-30 13:11–13:12Z**. The
newest stable release is **v2.4.3**, published 2026-11-29 19:38:33Z, and its
lightweight tag resolves directly to
`4e517ca4987fd57daffef1b47dd16c31c165b114`. No v2.5 tag exists. Its 24-hour
window does not close until **2026-11-30 19:38:33Z**, so it is not yet eligible
for the lane. The live carriers stay at **v2.4.2** /
`fc31a485317970bcf6be7b431a9830aaef875731`: the Dockerfile and the opencode2
case of `.gitlab/scripts/build-worker-image.sh` are unchanged. OpenCode v1
(v1.19.6) and Kimi are unchanged too.

This is a source-review record, **not a bump or an acceptance claim**. The
v2.4.2 and v2.4.3 source archives were read at the two immutable commits above.
No repo pin, wrapper, registry checker, or compile-out was moved before the
window, and no image or protected-pipeline result is claimed below.

### Registry and new-flag decisions, reviewed at `4e517ca4`

The v2.4.3 registry has **16 keys**: the 14 reviewed at WI#947 plus
`browser_stream_tunnel` and `codemode_agents`. `optInOnly` is now only `todo`;
`opencode_api` left that set but remains the sole `localOnly` key, so it stays
unavailable in this release build. The resolver implementation is byte-identical
to v2.4.2: an explicit environment negative still outranks workspace
`experimental.<key>` and `all_flags`. The facade now maintains current values
and publishes flag changes on config updates; that does not change precedence.
The hand-re-read flag-file SHA-256 values for the post-window anchor update are:

- `packages/core/src/flag.ts`:
  `f1f55f452b3fd8975da765b05aa2ae253676d39c9dffeb84ef8b1465467540ed`;
- `packages/core/src/flag/resolve.ts`:
  `f1ac353f096591d6e23ea114dcb66e64a47f318198af589cecce9eec7cbe7c7e`;
- `packages/schema/src/config/flag.ts`:
  `9dccfb8c30c45eb4a0b7a56cee4b8271e60db3e99610e842d0a0bdd016d3cf62`.

Both new flags are **chosen off**, not merely left at their release defaults.
The post-window wrapper pin should therefore add
`-browser_stream_tunnel,-codemode_agents` to the existing six negatives, with
both keys added to both `REVIEWED_FLAGS` copies and to the forbidden lane-config
flags. Tests must prove the environment pin wins over inherited `all`, explicit
positives, and workspace opt-ins, and that every negative is a registry key.

- **`browser_stream_tunnel`:** `plugin/internal.ts` passes the flag to
  `BrowserTunnelGateway.hostForLocation`. The browser connection issues a ticket
  only when its attachment and this host enable streaming; the server upgrade
  route otherwise has no ticket to consume. The route uses an origin check and
  a single-use, attachment-bound 32-byte ticket with a 30-second TTL (at most
  2,048 pending), then hands a binary WebSocket to the live attachment. This is
  a new remote-desktop relay path that the worker must not open for itself
  (WI#357), so the explicit negative is required even though the default is off.
  The existing loopback bind and tenant egress allowlist remain separate
  boundaries, not reasons to leave the feature workspace-enableable.
- **`codemode_agents`:** the flag gates the plugin, the Code Mode `agent()` and
  `llm()` extension, session-context registration/instructions, and structured
  child-output handling. `agent()` uses the ordinary `subagent` permission
  action with the calling tool as its source and an allow-always save resource;
  children inherit the parent's location, metadata, cwd and session permissions,
  with the selected subagent's own rules also applied. Its model defaults to the
  selected agent's model, then the parent's, but a script can request another
  available model. `llm()` has no tools or history and also permits a model
  override. Generation usage is recorded on the parent session. Those inherited
  approvals and accounting do **not** supply a dedicated hard cost budget:
  per-script limits allow 100 agents and 500 `llm()` calls (16 and 32 concurrent,
  respectively), with caller retries, up to three structured-output attempts for
  `llm()`, and one structured-output reminder for `agent()`. Pin the fan-out
  surface off rather than allow workspace Code Mode to create nested jobs and
  model spend the lane did not request.

### MCP event anchor and remote-server re-read

The sole production `events: true` moved but remains unique in the scanned
sources. At `packages/core/src/mcp/connection.ts:268-275`, the reviewed block is
now:

```ts
            const opened = yield* McpClient.connect({
              ...input.spec,
              server: input.spec.name,
              authProvider,
              elicitation: input.elicitation,
              roots: !input.shared,
              events: true,
            }).pipe(
```

The post-window `MCP_CONNECT_BLOCK` must use this exact block, and the disabled
replacement must match its 14-space `events` indentation. It must still emit
exactly one `events: false`, leave no `events: true`, and fail on the old block,
a second enabled call, or any client declaration/handler/stream-gate drift. The
three client event anchors and the two Console watch lines are unchanged;
`OpencodeWatches` still occurs in three scanned files and `Flag.Overrides` in
zero. The OpenTunnel importers still use only `run`, `ensure`, and `hostname`.

The `oauth.ts`, `pool.ts`, `stdio.ts`, and new `target.ts` changes were re-read
with `client.ts`, `connection.ts`, and `index.ts`. They centralize parsing of the
configured local/remote target, credential-aware pooling, OAuth discovery and
refresh, and environment-aware stdio startup. OAuth authorization opens only a
loopback callback during an explicit login; ordinary connect does not start a
login. The remote dial still uses the configured MCP URL (optionally adding
`codemode=false`, then retrying that same URL without it on 400/404). No new
remote MCP endpoint class or implicit worker listener was found.

**The remote MCP `auto` residual stays.** Both baked remote servers leave
`protocol` unset, so the default remains `auto`. v2.4.3 additionally falls back
to legacy after an era-negotiation HTTP failure (including servers that answer
the discovery probe with 500), rather than only after a timeout. That fallback
is still required for ordinary context7 and exa connections and does not grant
MCP events or skills: event negotiation remains compiled off and `mcp_skills`
stays pinned off. Configured remote endpoints and OAuth discovery remain bounded
by the per-tenant egress allowlist; this is not claimed to be a new boundary.

### Remaining post-window work

After 2026-11-30 19:38:33Z, re-list stable releases before choosing the pin; a
newer release starts its own window and invalidates this candidate choice. Only
then move both live pin carriers and apply the reviewed wrapper, registry,
digest, and MCP-anchor changes with their drift tests. The full bump checklist,
exact-tag compile-out and deliberate-drift run, local Docker-format image with
all in-image suites, `console_policy_eval.py`, out-of-band verification, and
final bump record remain undone. MR `worker-exposure-policy-guard` and
`worker-opencode2-ts`, followed after merge by the protected candidate, scan,
and exposure-verify jobs, remain required; none is claimed by this review.

## OpenCode 2 v2.4.3 bump — WI#984 (2026-11-30)

### Release window check and moved carriers

**Fresh window check at 2026-11-30 21:00:45Z**, after the 24-hour window closed.
`git ls-remote --tags` on `anomalyco/opencode` lists `v2.4.3` as the newest
stable `v2.*` tag and resolves it directly to
`4e517ca4987fd57daffef1b47dd16c31c165b114`. Its GitHub release was published
2026-11-29 19:38:33Z, so its window closed 2026-11-30 19:38:33Z. No `v2.4.4`
or `v2.5*` tag exists, so the WI#976 candidate starts no newer window and
remains eligible. The v2.4.3 source was fetched at that commit only after the
window closed; the three flag-file digests below were re-read from it.

Both live carriers moved together: `opencode2.4lunarwing/Dockerfile`
(`OPENCODE_VERSION=v2.4.3`, `OPENCODE_REF=4e517ca4…`) and the opencode2 case of
`.gitlab/scripts/build-worker-image.sh` (`source_ref` and both build args).
OpenCode v1 stays **v1.19.6** at
`f4e363c8295fa90a03dddc451882fffe8fbce357`; Kimi stays **2.8.1**. Neither
lane's files changed. Base images, Bun 1.4.4, Node, and
`DEBIAN_SNAPSHOT=20261105T082236Z` are unchanged. A full-tree search for
`fc31a485` and `OPENCODE_VERSION=v2.4.2` finds only the historical mentions in
this file's earlier bump/hold entries.

### The v2.4.3 registry and enforced controls

The reviewed registry has **16 keys**, adding `browser_stream_tunnel` and
`codemode_agents` to the 14 reviewed at WI#947. `optInOnly` is now only `todo`
(`opencode_api` left that set but remains the sole `localOnly` key, so it stays
unavailable in this release build). The resolver implementation is
byte-identical to v2.4.2 (`f1ac353f…` unchanged); the facade now maintains
current values and publishes flag changes on config updates, which does not
change precedence. The hand-re-read digests at `4e517ca4` are:

- `packages/core/src/flag.ts`:
  `f1f55f452b3fd8975da765b05aa2ae253676d39c9dffeb84ef8b1465467540ed`;
- `packages/core/src/flag/resolve.ts`:
  `f1ac353f096591d6e23ea114dcb66e64a47f318198af589cecce9eec7cbe7c7e`;
- `packages/schema/src/config/flag.ts`:
  `9dccfb8c30c45eb4a0b7a56cee4b8271e60db3e99610e842d0a0bdd016d3cf62`.

The wrapper now forces **eight** explicit negatives:
`OPENCODE_FLAGS=-console_watches,-artifacts,-mcp_skills,-machines,-home_memory,-project_overlay,-browser_stream_tunnel,-codemode_agents`.
Both `REVIEWED_FLAGS` copies list all 16 keys, and the exposure assert's
forbidden lane-config flags include both new ones. An environment negative
still outranks a workspace's `experimental.<key>` and `all_flags`, because the
wrapper replaces the inherited value and the resolver implementation is
unchanged; the wrapper suite runs inherited `all`, explicit positives, and a
workspace-shaped opt-in list against every start mode and observes exactly the
eight-negative pin. The assert rejects a negative absent from the reviewed
registry, so a shipped or deleted flag fails closed.

| Flag | Worker decision and reason |
|---|---|
| `browser_stream_tunnel` | Off: streams remote desktop browser TCP traffic over a prewarmed, ticket-authenticated binary WebSocket per live attachment. That is a new remote-desktop relay path the worker must not open for itself (WI#357). Default-off does not make it workspace-enableable. |
| `codemode_agents` | Off: gates Code Mode `agent()`/`llm()`, which start nested subagents and model calls with inherited approvals and accounting but no dedicated hard cost budget (100 agents / 500 calls, 16/32 concurrent). Pin the fan-out surface off rather than let a task script create nested jobs and spend the lane did not request. |

### MCP event anchor

The sole production `events: true` moved to
`packages/core/src/mcp/connection.ts:268-275` and is still unique in the
scanned roots. `MCP_CONNECT_BLOCK` is re-anchored to that exact block,
including its 14-space `events` indentation
(`const opened = yield* McpClient.connect({`, `...input.spec`,
`server: input.spec.name`, … `}).pipe(`). The disabled replacement emits
exactly one `events: false` and leaves no `events: true`. The compile-out
still fails on the old v2.4.2 block, on a second enabled call, and on drift in
the client declaration, notification handler or exposed-stream gate; each has
a dedicated test, and the old-block test was added in this bump. The three
client event anchors and the two Console watch lines are unchanged;
`OpencodeWatches` still occurs in three scanned source files and the literal
`Flag.Overrides` in zero. The OpenTunnel importers still use only `run`,
`ensure`, and `hostname`.

**The remote MCP `auto` residual stays, with the WI#976 reasoning carried
forward.** Both baked remote servers (`context7` and `exa`) leave `protocol`
unset, so the default remains `auto`. v2.4.3 additionally falls back to legacy
after an era-negotiation HTTP failure (including a discovery probe answered
with 500), not only after a timeout. That fallback is still required for
ordinary context7 and exa connections and grants neither MCP events nor
skills: event negotiation is compiled off and `mcp_skills` stays pinned off.
Configured remote endpoints and OAuth discovery remain bounded by the
per-tenant egress allowlist; this is not claimed to be a new boundary.

### Source, lane, and image verification

- The exact-tag compile-out passes on a clean `4e517ca4` checkout: parsed
  registry equals `REVIEWED_FLAGS`, the three digests match, the removed
  aliases export/fallback stays absent, the watch gate holds, the 14-space
  connect block is rewritten to one `events: false`, and `remote-tunnel.ts` is
  stubbed with importers still `run`/`ensure`/`hostname`. The same run on a
  deliberately drifted copy (`events: input.mcpEvents`) fails closed with
  `exits=true calls: 0 … refusing to leave negotiation on` (exit 1).
- `prepare_reproducible_build.py` passes on the exact v2.4.3
  `packages/cli/script/build.ts`. The upstream lock still selects
  `@typescript/native` as `npm:typescript@7.1.0-beta` with binary `bin/tsc`.
- `.gitlab/scripts/check-worker-exposure-policy.sh` passes both OpenCode
  profiles and every nested suite locally.
- A rootless Docker-format image built from this tree at code-bearing revision
  `9e3840f696879b4e2402b29dfa89e97facb857d8` (this record and its comment
  updates are documentation-only). Final image ID
  `a42bbd4223d35b1ed61453825cddaa25b385ed35061e88619654927da333dd7a`. The
  in-image chain asserted `opencode v2.4.3` and passed all nine Bun suites,
  `prepare_reproducible_build` **3/3**, study-notes config **8/8**, exposure
  **90/90**, console-evaluator unit **14/14**, image config **11/11**,
  entrypoint **18/18**, compile-out **35/35**, and runtime smoke **50/50 with 3
  skips**; the started-entrypoint smoke passed **5/5**.
- This host's rootless `crun` cannot create its seccomp cache (`linkat`:
  `Operation not permitted`), so the build and image runs used
  `--security-opt seccomp=unconfined`; the image's own policy was unchanged
  and no smoke or assertion was bypassed. The evaluator was run through a
  temporary host-side launcher that only adds that option.
- The Docker-format export passed
  `verify-opencode2-exposure-out-of-band.py`: full environment and runtime
  config, tar-header ownership/modes, checkout-owned `/app` bytes, wrapper and
  real-binary metadata, OpenTunnel marker scan, the managed directory holding
  only `opencode.json`, the managed deny with `automations: false`, and the
  eight-negative wrapper pin are all clean.
- `worker-exposure-policy-guard` and `worker-opencode2-ts` remain required on
  the MR; after merge, `worker-opencode2-candidate`, `-scan` and
  `-exposure-verify` remain required on the target pipeline. None of the
  protected jobs is claimed here.

### `console_policy_eval.py`: repaired at v2.4.3 — PASS, exit 0 (WI#996)

**Why the v2.4.3 control registered no Console skill.** The managed deny was
not the cause. The library was already per-Location plugin state at v2.4.2
(`fc31a485`): `syncInstructionsAndSkills` (`:367`), `discovery.transform`
(`:516`) and the `ProviderRefresh.onSwitch("opencode", …)` subscription
(`:581`) all exist there too. At `4e517ca4` the integration document's
allow-list carries only `providers`, `mcp`, `policies` and `websearch`
(`packages/core/src/config/integration.ts:32-38`), while the plugin adds the
Console instructions as `InstructionDiscovery.File`s through
`discovery.transform` (`packages/core/src/plugin/provider/opencode.ts:513`)
and the Console skills through the skill service's `transform` (`:514-517`),
both gated by the same `allowed` value (`:336`, `:364`). Those transforms
exist only in a Location whose plugin instance has loaded the connection, and
the harness's session Location boots at server start, before the credential
is created. By source the global `Credential.Event.Switched` should refresh
it when the credential becomes active (`packages/core/src/credential.ts:
237-242`; `:252` skips publishing for an already-active credential;
`packages/core/src/plugin/provider/opencode.ts:585`), yet in this probe the
session Location still listed nothing while the fake Console had served
`/api/v2/config`, `/api/v2/instructions`, `/api/v2/skills` and the bundle to
another Location. **The upstream cause is not identified.** The changes on
this path from v2.4.2 to v2.4.3 are `allowed` coming from `config.integration`'s
`Applied` result instead of a document comparison, and the plugin's re-check
moving from 1 minute to 5 minutes plus up to 1 minute of jitter (`:38-39`,
`:571-575`). `POST /api/location/reload` is a harness workaround that made the
Console skill, provider and config document appear in the session Location;
it must be re-checked at every bump. What the Console needs before it
registers a skill at this pin: an allowed `integration.use` (the control's
empty `/etc/opencode`), a plugin instance in the session's own Location that
has loaded the credential (the reload), an `x-opencode-instructions-skills`
header on `/api/v2/config`, an entry from `/api/v2/skills`, and a bundle
whose `SKILL.md` parses
(`packages/core/src/plugin/provider/opencode.ts:765-790`).

**The evaluator changes (WI#996).** The runner now reloads the Locations
after creating the credential, waits (bounded) for the Console skill, and
observes **both** surfaces: the skill from `/api/skill`, and the Console
instruction through instruction discovery. The instruction arrives as a
discovery file (`Instructions from: OpenCode Console instruction
wi665-eval-instruction`, `packages/core/src/instruction-discovery.ts
renderUpdate`), and the session commits the rendered text on
`session.instructions.updated` (`packages/schema/src/session-event.ts:266-282`),
delivered on the public stream at `GET /api/event`. The probe subscribes to
that stream, runs a baseline prompt before the reload (the step commits the
instruction baseline before inference,
`packages/core/src/session/runner/llm.ts:229-236`), interrupts the turn the
unreachable lane model would retry forever, reloads, then runs a second
prompt: the Console instruction is the delta. The Console `tool.use`
assertion also moved after the reload, because the Console document's own
policies reach this Location on the same reload. Even after the reload the
document lands asynchronously, so the runner waits (bounded) for the document
carrying the run's statements and reports `policyDocumentObserved`; the
assertion runs only once it is listed.

The verdicts are strict and the probes prove they ran: every `fetch` fails on
a non-2xx response, each run reports `baselineObserved`, its wait times and
the policy-document observation, and a run without the baseline is
INCONCLUSIVE. **PASS (exit 0)** only when every control observes both the
skill and the instruction, every run observes the baseline, and every guarded
run observes neither. **INCONCLUSIVE (exit 2)** when a control lacks either
surface, a run lacks the baseline, or run 7's Console document never reached
the Location with both of its deny statements. **FAIL (exit 1)** when a
guarded run shows either surface or the policy neutralization regresses.

**Run against the built v2.4.3 image (2026-12-02, evaluator commit
`1a0e922cb`).** Image
`registry.git.lunarwing.org/lunarwing/lunarwing2/worker-opencode2:ef8f0340232aeacb64857c09f0f75546591d9c2e-9166-227165`
(pipeline 9166 on master at `ef8f03402`, repo digest
`sha256:e8933ea7853c275685d4e1f1d940ac6a7c713d6a090e4f8efb5315296167fce2`,
`opencode v2.4.3`), 11 runs, `--network=none`, **exit 0**. All five control
runs observed `console_skills=1 console_instructions=1
baseline_observed=True policy_document_observed=True`; all six guarded runs
(including the project allow, the organization credential, the Console
policy, and both `integration.use` denies) observed `console_skills=0
console_instructions=0` with the same baseline and policy-document
observations, and no Console provider or MCP server. The Console document
reduced to `[{}]` under the image policy, automations stayed `false`, the
organization-credential deny held (`opencode#org_01`), the Console's own
`provider.use` and `tool.use` statements were neutralized by the managed
allows while an ordinary `ask` survived (control `tool=deny`, guarded
`tool=allow ask=ask permission_deny=deny`), and both `integration.use`
denials left the lane provider and web search unchanged. The wait times are
printed per run; the guarded runs report the full 15 s skill and 10 s
instruction waits, which is the bounded absence the deny is meant to produce.

An earlier run of this evaluator against the same image finished at exit 2
because run 6's control read `tool=allow`: the Console policy document lands
asynchronously after the skill on the same reload, so the assertion could run
before the policy existed. The runner now waits for the document carrying
both statements and reports `policyDocumentObserved`; run 7 is INCONCLUSIVE
(exit 2) if it is absent, so the neutralization PASS can no longer be vacuous
(ARM-3).

The run option that differs from the image's own policy is the same as
WI#984's: this host's rootless `crun` cannot create its seccomp cache
(`linkat: Operation not permitted`), so a host-side launcher added
`--security-opt seccomp=unconfined` to each `podman run`; the image's policy,
the fake Console and every evaluation option were unchanged, and no smoke or
assertion was bypassed. The harness's own unit suite passes **34/34**
(`console_policy_eval_test.py`, `python3 -m unittest`), and
`.gitlab/scripts/check-worker-exposure-policy.sh` passes. The Console content
guard is now **closed** at v2.4.3; the earlier INCONCLUSIVE paragraph is
replaced by this record. Everything else in the bump checklist above is
recorded, and neither WI#976 nor this item claims the CRITICAL scan, the
protected rebuild-digest comparison, a post-merge master pipeline, a tenant
rollout, or a live-model dispatch.

## Kimi guard suite split for slow hosts — WI#977 (2026-11-30)

**The upgrade blocker is the in-image test gate, not the product.** Any
in-image test failure or cancellation fails the kimi worker image build, and
`upgrade-tenant` builds worker images from the release ref, so the N150 tenant
rolled back on `kimicode4lunarwing`'s own suite. Two budgets in that gate were
sized for CI runners: a 2 s spawn limit in one guard case (this item's
`352 / 344 / 1` result) and the per-file limit (`cancelled 1`,
`duration_ms 300716`).

**The earlier fix.** WI#977's first two MRs removed the 13 explicit `2_000`
spawn timeouts so `runGuard` uses its 10 s default (matching the CLI hook's own
`timeout = 10` in `config/config.toml`; the guard's internal
`ANALYSIS_TIMEOUT_MS = 2_000` still decides linearity and fails closed with
"command analysis exceeded its time budget" instead of a killed process), and
raised `--test-timeout` from 120 s to 600 s. That deadline denial is a case in
the words slice: a temporary copy of the hook with a 1 ms budget must refuse
the 16 KB brace command with that reason, so the item's second acceptance box
is checked on every gate run instead of only in a one-off copy. Both are in
`kimicode4lunarwing/scripts/package.json` and
`kimicode4lunarwing/scripts/headless_command_guard_test.ts` at this revision.

**What this change adds: the per-file headroom.** Even with the 600 s limit,
one file still carried all 144 guard cases and measured 257 s at four loaded
cores on this host — 86% of the item's half-limit target (300 s). The suite is
now five slices — `headless_command_guard_test.ts`,
`headless_command_guard_words_test.ts`,
`headless_command_guard_deletion_test.ts`,
`headless_command_guard_pipes_test.ts` and
`headless_command_guard_redirect_test.ts` (the WI#889 redirection reading,
split out of the pipes slice because it was that slice's heaviest contiguous
block) — sharing the spawn and fixture helpers in
`headless_command_guard_helpers.ts`. `node --test` runs test files side by
side, so the slices divide the 144 sequential `node` starts. Test bodies are
unchanged: all 144 cases were compared against the pre-split file before the
split landed.

**Measured on this host** (AMD Ryzen AI 9 HX 370, 18 cores) with
`taskset -c 0-3` so Node sees four cores, and N background busy loops pinned to
the same cores — the item's own recipe. Times are the sum of a file's test
durations, the method WI#977 note 25102 used to reproduce the item's 220.6 s.

| Load | Gate wall | Cases | Failures | Slowest file | vs 600 s |
|---|---|---|---|---|---|
| 4 loops | 120 s | 354 | 0 | `_pipes_test.js` 69.1 s | 12% |
| 8 loops | 156 s | 354 | 0 | `_pipes_test.js` 99.1 s | 17% |

The five slices take 69.1 / 65.4 / 54.2 / 33.9 / 29.9 s at four loops and
99.1 / 81.1 / 73.4 / 46.8 / 41.5 s at eight, so the slowest file is under a
fifth of the 600 s limit at the harsher load — inside the item's half-limit
target with the whole gate finishing in 156 s. Three consecutive eight-loop
runs before the redirection slice was split out all passed (slowest file
149.3 / 170.9 / 141.3 s); the five-slice shape was then measured once at each
load. Before any split the same host took about 248 s at four loops for the
single file, against 3.4 s for the next-slowest file.

**Re-measured 2026-12-01 at `3d8b0f29f`, with the deadline-denial case added
to the words slice.** Both in-image steps pass in three consecutive eight-loop
runs on cores 0-3 — 186.6 / 183.8 / 177.2 s of test time, each 355 tests,
352 pass, 0 fail, 3 skipped, with `npx tsc` clean. (The gate was
354 / 351 / 0 / 3 in 140.9 s at the head before the new case.) The two
heaviest slices run alone under the same load: `_pipes_test.js` 109 s for 25
cases and `_words_test.js` 100 s for 37 cases, 18% and 17% of the 600 s
limit. The new case never enters the deadline path at the real 2 s budget; it
passes a copy with a 1 ms budget and asserts the denial reason, and the same
16 KB input takes about 690 ms of analysis idle on this host, so the lowered
budget cannot pass by accident.

**Files that move together.** A new guard test slice must join
`kimicode4lunarwing/scripts/package.json`'s `test` script and the `kimi`
`input_files` manifest in `.gitlab/scripts/build-worker-image.sh`;
`validate_config.py` fails the build otherwise, because the Dockerfile's
`COPY scripts/*.ts` makes every bridge source a build input. The shared
fixtures live in `headless_command_guard_helpers.ts`; `rm` temp-root helpers
and `REDIRECT_FORMS` moved there from the first file.

**Not claimed by the change itself.** No image build and no protected pipeline
ran when it landed; `worker-kimi-ts` on the MR and `worker-kimi-candidate`
after merge were its gates. Both have since passed: `worker-kimi-ts` green on
pipelines 9070/9071, and `worker-kimi-candidate` (job 224314) green on master
pipeline 9095 at `d1e96a4aa`, the merge that carries this split, in 164.6 s.
The N150 tenant's upgrade to a release carrying this change is the item's last
open box.

## Kimi guard analysis budget — WI#1018 (2026-12-03)

The guard's synchronous classifier runs in `vm.runInNewContext(..., {
timeout: ANALYSIS_TIMEOUT_MS })`, and the timeout denies with "command
analysis exceeded its time budget; use simpler commands". That constant was
2 s (WI#977), and on a loaded runner it denied a command the classifier can
decide: the words slice's 16 KB brace command (`echo ` + `{`×8000 + `}`×8000)
tripped the budget in two CI sightings on runner 17 (jobs 226834 and 227861,
both green on retry with no code change), and the failing assertion reported
exit 2 with exactly that message.

**Reproduction and which lever applies.** The item offered raising the budget
or making the repeated-words path decide without rescanning. The path already
does not rescan — WI#977 measured the linear scans — so the lever is budget
margin. On this host (AMD Ryzen AI 9 HX 370, 18 cores) an instrumented copy
with the budget raised to 60 s measured the brace command's analysis at
547.9 / 547.3 / 547.4 ms idle, and 2807.8 / 2806.0 / 2777.9 ms pinned to one
core beside four busy loops. End to end, the words slice's named test at the
old 2 s budget failed under that load with exit 2 and the CI stderr at
`headless_command_guard_words_test.js:350:5` (test duration 7.98 s). So the
denial is a genuine slow-but-deciding analysis, not a spurious vm timeout.

**Fix.** `ANALYSIS_TIMEOUT_MS` is 5_000: still half the CLI hook's own 10 s
deadline, so a timeout here keeps the guard's message ahead of the CLI's, and
it has ~1.8x margin over the measured saturated cost. A saturated figure is
recorded in the constant's comment so the budget is not lowered again on a
fast host. The 1 ms lowered-budget case now lowers whatever value the
constant carries (a regex replacement instead of a literal `2_000` match), so
it still pins the deny path independently of the real value.

**Evidence.** The two affected words-slice cases were run three times on one
core beside four busy loops with the fix: `a long command of repeated words is
decided without rescanning` and `a lowered analysis deadline refuses instead of
being killed` passed in each run (12.0 / 12.1 / 12.0 s and 181 / 184 / 181 ms;
the slice spawns ten guard processes, hence the longer loaded duration). The
full `worker-kimi-ts` gate (355 tests, 0 failures) is the MR pipeline's check.

## v2.2.4.0 worker upstream re-check and bumps — WI#1031 (2026-12-04)

**Re-check at 2026-12-04 17:05Z.** `@moonshot-ai/kimi-code` was read from the
npm packument's `dist-tags` and `time` map: `latest` is **2.9.0** (published
2026-12-03 12:24:52Z), and the only other tag is the canary line
(`2.9.1-canary.20261204020453-af18509`). `git ls-remote --tags` on
`anomalyco/opencode` lists **v2.4.4** as the newest stable `v2.*` tag and
**v1.19.6** as the newest `v1.*` tag. Canary and pre-release builds were
excluded. Publication times for opencode come from the GitHub release
`published_at`.

| Lane | Pin | Found by | Published | Window ended |
|---|---|---|---|---|
| kimi-code | **2.9.0** | npm `dist-tags.latest` | 2026-12-03 12:24:52Z | 2026-12-04 12:24:52Z |
| opencode2 | **v2.4.4** @ `5b84793faccfc258d866080ae3d9bdc3586c6ae9` | `git ls-remote` (newest `v2.*` tag) | 2026-12-03 00:37:51Z | 2026-12-04 00:37:51Z |
| opencode v1 | **v1.19.6** @ `f4e363c8295fa90a03dddc451882fffe8fbce357` (re-checked, unchanged) | `git ls-remote` (newest `v1.*` tag) | 2026-11-17 07:21:32Z | 2026-11-18 07:21:32Z |

Neither window was open when anything was fetched, installed or run in this
branch: the 2.9.0 tarball, its `--help` output and the v2.4.4 source archive
were read after 17:05Z. **2.8.0, 2.8.1, 2.9.0-canary…, v2.4.0–v2.4.3** were
not taken where a later stable superseded them, and no pre-release was
considered. Both opencode tags are lightweight: `git ls-remote` returns the
commit directly and no `^{}` line exists. `latest` is 2.9.0 and the taken pin
is 2.9.0; the two are stated separately because they need not agree (AHU-3).

**Files that moved together (kimi).** the Dockerfile `ARG
KIMI_CODE_VERSION`, `kimi-cli/package.json`, `kimi-cli/package-lock.json`,
`.env.example`, the `kimi` case of `.gitlab/scripts/build-worker-image.sh`
(`source_ref` and `KIMI_CODE_VERSION`), `config/config.toml`'s contract-gate
comment, the guard's service-list and option-table comments
(`hooks/headless_command_guard.mjs`), this file's `KIMI_CODE_VERSION`
paragraph, and `kimicode4lunarwing/AGENTS.md`. A search for `2.8.1` after
these edits returns only history: the WI#916 bump entry and the v2.2.3.0 hold
records, the `disable_kimi_feedback.ts` reviewed-bundle table (2.8.1 keeps its
entry so the patch still applies the bytes it was reviewed against),
`kimi_task_executor.ts`'s WI#916 comment, and this file's hook-timeout
sentence, which names the 2.8.1 comparison. None is a live carrier: the
Dockerfile default, the lock's resolved package and every build argument are
2.9.0.

**Files that moved together (opencode2).** the Dockerfile `OPENCODE_VERSION`
and `OPENCODE_REF` (and its flag-anchor comment), the `opencode2` case of
`.gitlab/scripts/build-worker-image.sh` (`source_ref` and both build args),
`scripts/compile_out_remote_tunnel.py` (registry, digest, counts, prose),
`scripts/exposure_policy_assert.py` (registry), the tunnel test's registry
fixture, `README.md` and `AGENTS.md`. A search for `v2.4.3` and for
`4e517ca4` returns only history: the WI#947/WI#976/WI#984 entries and the
RELEASE-v2.2.3.0 notes, plus the evaluator paragraph that records what was
observed at v2.4.3. The opencode v1 lane was re-checked and moved nowhere;
nothing in `opencode4lunarwing/` changed.

**The reproducible pins are verified.** `kimi-cli/package-lock.json` pins
`node_modules/@moonshot-ai/kimi-code` at `2.9.0` with
`resolved`: `https://registry.npmjs.org/@moonshot-ai/kimi-code/-/kimi-code-2.9.0.tgz`
and `integrity`:
`sha512-E4S0jzSagEeaTvPXrE7VBgiZcKxo0XkXhry2hrfZVZFZ34BX0z9MFXNjGFwk0jPsENobfPzCrKhdyyvv/4lUEw==`.
The downloaded tarball hashes to the same SHA-512 and to the registry's
`shasum` `bc5d823a85955ffebefd7b56c358c70e1571a655`; its `package.json`
dependencies are byte-identical to 2.8.1's (no new dependency), the lock's
other entries are unchanged, and the engine requirement remains
`node >=22.19.0`, satisfied by the pinned Node 22 base. `v2.4.4` resolves to
`5b84793faccfc258d866080ae3d9bdc3586c6ae9` (the commit the tag names), and the
Dockerfile asserts `rev-parse HEAD` equals `OPENCODE_REF`.

**The bump checklist is followed.** Item 7 was re-read and its exposure
questions answered below. `disable_kimi_feedback.js` was reviewed against the
2.9.0 bundle: `dist/main.mjs` SHA-256 `eaafdaec…` is the new reviewed entry,
and the three anchors each still occur exactly once (`resolveTarget`, the KAP
`feedback: true` capability, the gateway). Upstream changed the KAP
registration (an added `feedbackProxy` field) and the gateway signature
(`(core, resolveProxy)`, with a proxy passed into `FeedbackGateway`), so those
two anchors are now per-version; the 2.7.2 and 2.8.1 entries keep the anchors
they were reviewed against. The patch was applied to the real 2.9.0 bundle and
the result passes `node --check`.

**Exposure review of 2.9.0 (WI#357).** The public `kimi --help` subcommand
list is identical to 2.8.1: `export`, `fork`, `provider`, `session`, `acp`,
`web`, `rc|remote`, `login`, `doctor`, `vis`, `install-desktop`, `app`,
`migrate`, `import-sessions`, `upgrade|update`. No new subcommand opens a
listener or a remote-control path, so `KIMI_SERVICE_SUBCOMMANDS`
(`hooks/headless_command_guard.mjs`, still `server`, `web`, `rc`, `remote`,
`vis`) is unchanged. `kimi acp` remains an ACP server **over stdio** (its
`--help` says so and it takes no host/port). Release notes and the bundle were
read for sharing, tunnels, pairing, service mode, remote configuration,
self-update and new feature flags: `KIMI_CODE_NO_AUTO_UPDATE` is still read by
`isAutoUpdateDisabledByEnv` and the lane still sets it, and no new inbound
listener, share target or pairing path was found.

**`KIMI_CODE_*` inventory.** A literal-name scan of the shipped bundle finds
113 `KIMI_CODE_*` names in 2.9.0 against 107 in 2.8.1. Added:
`CLOCK_FILE` (test clock file), `EXPERIMENTAL_CONTEXT_INSPECTOR`,
`EXPERIMENTAL_SESSION_MENTIONS`, `EXPERIMENTAL_SIDEBAR_MULTI_TAB`
(interactive UI flags), `SWARM` (default swarm mode for a new session), and
`TUI_MODE_PROMPT_STATE_FILE_NAME` (TUI state file). None is on
`TASK_SETTABLE_KIMI_CODE_ENV`, so every one is scrubbed from task input by the
WI#833 allowlist; none is set by the lane; the executor's forced
`KIMI_CODE_EXPERIMENTAL_FLAG=0` still overrides the experimental master
switch. No name was removed. Adding one to the task-settable list is the
maintainer's decision and none was added.

**Hook failure and timeout, re-read at 2.9.0.** The CLI default hook timeout
is still `DEFAULT_HOOK_TIMEOUT_SECONDS = 30`; the lane's `[[hooks]]` entry sets
`timeout = 10`, so the 10-second figure in the sentence was right for the lane
and wrong as a CLI default. `runHook` maps exit 2 to `block`; a hook that
cannot start, exits with another code or exceeds its timeout yields no `block`
action, and `blockDecision` only blocks on an explicit `action: "block"`, so
the sentence's "can allow a call" held and now says why. The guard's own
analysis budget is `ANALYSIS_TIMEOUT_MS = 5000` (WI#1018), still below the
lane's 10-second hook timeout.

**Guard proven end to end at 2.9.0.** A real `kimi -p --output-format
stream-json` run against a loopback OpenAI-compatible fixture (SSE), with the
baked `[[hooks]]` PreToolUse entry pointed at the committed
`headless_command_guard.mjs` and an inert local `kimi` shim on PATH, requested
`kimi web`. The next provider request carried the tool result
`<system>ERROR: Tool execution failed.</system>` with
`headless-guard: denied — kimi service mode from a task: kimi web`, and the
shim marker never appeared. The five hook slices pass 148/148 at this
revision.

**The three pinned opencode2 flags, re-read at v2.4.4.** The registry drops
`recommended_api` (upstream enabled each model's recommended API by default,
`#67250`) and adds `google_ai_plan` (`localOnly`: off in every release build,
whatever `OPENCODE_FLAGS` or config say) and `mcp_resilience` (MCP client
reconnect; release default off, not pinned). The other 15 keys are unchanged.
- `console_watches`: still a registry key, and the Console plugin's gate is
  byte-identical (`const watching = allowed && … flags.enabled("console_watches")`
  then `syncWatches(...)`). The build anchor for it holds.
- `artifacts`: still a registry key with the same description, still the
  repository's own experimental flag; the wrapper's `-artifacts` keeps the
  artifact publisher off. No build anchor existed for it and none was added.
- `mcp_events`: still **not** a registry key at v2.4.4; the control remains the
  build-time compile-out that rewrites the sole event-enabled MCP connect to
  `events: false` and anchors the client's event gates. An anchor for either
  of the last two is a guard change; none was made.

**Anchor update and what was reviewed for it.** `REVIEWED_FLAGS` is now the
17-key v2.4.4 registry (both copies, plus the tunnel test's fixture, which now
carries the exact v2.4.4 file bytes). `packages/schema/src/config/flag.ts`
digest becomes `d2bebf66…`; the facade and resolver digests did not move.
`WATCH_FILE_COUNTS` moves `Flag.Overrides` 0 → 1: v2.4.4's
`packages/server/src/handlers/machine.ts` **reads** the ambient override
reference to resolve the `machines` flag (`Flag.Overrides` is resolved in
`MachinesFlag.inline`); it does not provide an override, and the wrapper's
`-machines` entry still reaches it. `OpencodeWatches` stays 3. Suites:
`compile_out_remote_tunnel_test.py` 35/35 and
`exposure_policy_assert_test.py` 90/90 pass, and
`exposure_policy_assert.check_flag_registry()` accepts the eight wrapper
negatives against the new registry.

**New upstream surfaces, named.** (1) `opencode machine update` — a CLI
command that asks a remote machine's worker to self-update (`packages/cli/src/
commands/handlers/machine/update.ts`). Every `machine.*` route requires the
`machines` flag (`packages/server/src/handlers/machine.ts:327-338`), which the
wrapper pins off; `OPENCODE_FLAGS` is resolved ahead of every config document,
so a project's `experimental.machines: true` cannot lift it. The lane starts
only the one serve process the entrypoint owns, so a task has no server with
machines enabled to call. Decision: **residual, covered by the existing
`-machines` pin**; no new control. (2) `session.http.request` plugin hooks may
answer model HTTP requests directly (`#67635`) — a plugin capability; the lane
loads only its own directory plugin from `config/opencode2.json`, and managed
policies still gate `plugin.use`/`provider.use`. Decision: residual, egress
remains the boundary. (3) `google_ai_plan` and `mcp_resilience` flags:
`google_ai_plan` is `localOnly` (always off in the release-channel build);
`mcp_resilience` defaults off in the `latest` channel and adds no new server
set. Decision: residual, recorded; not pinned. No surface required the
maintainer's word because none is reachable in this lane without removing an
existing control.

**Well-known remote config, re-read at v2.4.4.** Upstream still merges remote
config from every registered well-known origin (`packages/core/src/wellknown.ts`,
`packages/core/src/config.ts:206-258` loading, `:260-300` the
`integration.use` gate). Registration still requires an origin in the
worker's state plus a saved key credential (the loader returns nothing
without one), and the wrapper still refuses `opencode auth login <http(s)
target>` (WI#750). Nothing now registers an origin without the operator. The
managed `opencode*` deny and the tenant egress allowlist are unchanged.

**WI#369 typecheck compiler.** v2.4.4 still pins `@typescript/native` as
`npm:typescript@7.1.0-beta` in the root `package.json` catalog, binary
`bin/tsc`; the gate is unchanged.

**Pebble and LunarDepth — record only, no bump.** `git ls-remote
https://github.com/nanogpt-community/pebble HEAD` returns
`2d0f3786cbebb705cbd4f6212b0aaf47d8d8590b`, equal to `PEBBLE_REF`
(`pebble4lunarwing/Dockerfile:1`) and to the repository the image fetches
(`:41`). **The repository this record read is `nanogpt-community/pebble`**, the
one the image builds from; the v2.3.2 entry's `pebble-dev/pebble` is not that
repository (AJA-4). Pebble upstream did not move, and a bump of it is its own
item. LunarDepth is recorded under WI#1168 instead: `LUNARDEPTH_REF` was
repinned to `8f89753706848b079ed39820c8e6f49ec3fe456e` (upstream `master` HEAD,
lunardepth!52), and both ancestry markers were checked against it.

**Local images.** A Docker-format slim Kimi worker image was built with
`podman build --format docker -f kimicode4lunarwing/Dockerfile` from
`b4f7403f0` (the image label `org.opencontainers.image.revision` records it)
with `KIMI_CODE_VERSION=2.9.0` and the unmodified base digests
and Debian snapshot (`20261105T082236Z`). All steps ran and the image tagged
as `localhost/lunarwing-wi1031-kimi:test`. Out-of-band checks on the shipped
image, all `--network=none`: `require('/opt/kimi-cli/package.json')` reports
`2.9.0`, `dist/main.mjs` is root-owned mode 0555 with the feedback refusal
applied, the in-image `headless_command_guard_test.js` passed 39 tests (38
pass, one filtered, 0 failures), and the in-image real-CLI contract gate
passed 7/7 including the KAP feedback-route probe.

An opencode2 image was built the same way with
`OPENCODE_VERSION=v2.4.4`, `OPENCODE_REF=5b84793f…`,
`WITH_TOOLCHAINS=false` and the checkout's `LUNARWING_WRAPPER_SHA256`. A
first build from `b4f7403f0` ran all steps (an attempt without the wrapper
digest had failed only at step 44's intended `LUNARWING_WRAPPER_SHA256 is
missing` check) and reported `opencode v2.4.4`. Six comments that still
said `v2.4.3` (the wrapper's registry note, the evaluator runner's four pin
cites, and the wrapper test's header) moved to `v2.4.4` in `703856ce3` and
`c406dc123`;
that changed the wrapper's bytes, so the image was rebuilt in full twice —
from `703856ce3` and then, after two more live pin cites in the evaluator
runner were corrected, from `c406dc123` (the final image's label records
that revision) — with the recomputed digest `ed6eb99d…` (unchanged between
the two, since the second fix was in the runner, not the wrapper). The
in-image `exposure_policy_assert.py` at step 44 passed all 24 checks on the
final build, including `installed wrapper /usr/local/bin/opencode is the
exposure guard and the real binary carries no tunnel markers`. The only `v2.4.3` left in a live file is the wrapper's note that
the browser-stream tunnel and Code Mode agent flags *appeared* at v2.4.3,
which is history.

**`console_policy_eval.py` at v2.4.4: INCONCLUSIVE (exit 2).** Run against
`localhost/lunarwing-wi1031-opencode2:test` on 2026-12-04, 11 runs, all
`--network=none`. Four of the five controls behaved as the item requires:
the control observed a Console skill (516–557 ms), a Console provider, a
Console MCP server and `automations=True`; every guarded run withheld the
skill (`console_skills=0`), the provider and MCP server, and read
`automations=False`; the managed `integration.use` deny was present and the
Console's own `provider.use`/`tool.use` statements stayed inert. The
reported failure is the fifth control: no run, control included, observed a
`session.instructions.updated` notice carrying the Console instruction
within the runner's 10 s instruction wait (`instruction:10000ms` in every
run), so the harness cannot distinguish withheld content from a broken
observation and returns INCONCLUSIVE rather than a vacuous pass (ARM-2).
The instruction path itself did not move at v2.4.4: `opencode.ts:368` still
builds `new InstructionDiscovery.File({ path: "OpenCode Console instruction
<id>", content })`, `instruction-discovery.ts`'s `render` is unchanged
(`Instructions from: <path>` + content), the `InstructionsUpdated` schema is
byte-identical, and the Console plugin diff is a `ConsoleAccess.request`
refactor plus an added `feedbackProxy` field. The likely cause is harness
timing at the larger v2.4.4 bundle, not a lane regression; that is a
hypothesis, not a measurement. The maintainer accepted the limited evidence
for v2.4.4. The four passing controls and unchanged instruction path do not
establish that the unguarded instruction was received.

**WI#1164: harness corrections; live comparison carried to WI#1159.**

- The fixture withholds the instruction marker at its source until the initial
  instruction event has been observed, the baseline turn interrupted, and the
  event reader is still open. The initial event may be textless; its metadata
  alone cannot establish that the marker was absent, so a baseline that never
  arrived leaves the marker withheld and the observation unproven. Only then
  does the fixture enable the marker and reload the Location.
- Warm-up and probe event history is append-only. A notice emitted once during
  warm-up is retained in both control and guarded runs; another prompt is not
  assumed to replay a committed delta. Notices seen before the timed probe are
  labelled `instruction_observed:before-probe`, separately from probe latency.
  Otherwise the probe uses bounded 10 s and 30 s attempts, and a notice that
  arrives during the final settle or subsequent HTTP calls is timed when
  parsed. Notices and reader health are captured together before shutdown.
  HTTP failures still produce an `EVAL_JSON:` report with the original error.
- A dead observer cannot certify guarded silence. The runner records every
  reason its event reader stopped (`observerStopped`,
  `instructionObserverHealthy`); a stream that ended or failed after the
  baseline is INCONCLUSIVE instead of reading as a quiet one, while an
  observed guarded leak still fails. The organization-credential and project-allow
  results each require a baseline and a live reader in both the control and
  the corresponding guarded run before reporting that the deny held.
- The full-set claim names five observations, not the five run names ending in
  `control`. It requires both Console catalog halves positively observed in the
  control, `automations=true` in every control and `automations=false` in
  every guarded run, including against the project document's `true`.
  An unproven observation is
  inconclusive and an observed violation fails; neither passes silently.
- Every verdict path emits an instruction observation class. `PASS` requires
  overall exit 0 as well as observed controls. With live readers, `OBSERVED`
  means every control saw the instruction but another check failed or is
  unproven; `PARTIAL` means only some controls saw it. The class is
  `HARNESS-INCONCLUSIVE` if no control saw it or any reader stopped. A guarded
  notice still fails (exit 1) even if the reader then stops or a baseline is
  missing.
- Deterministic fixtures exercise a textless initial event followed by one
  post-reload notice with no replay, on warm-up and probe turns, feeding the
  retained evidence into the real Python verdict for control and guarded runs.
  `scripts/console_instruction_probe.mjs` and `config/opencode2.json` are
  hashed into the lane's `worker-inputs.sha256` promotion evidence, because
  the image build runs the evaluator test suite. The TypeScript runner fixtures
  require Bun or Node with native TypeScript support. Older Node versions still
  run the JavaScript probe fixtures. The live evaluation is a separate step
  against the built image.

WI#1164 closed on the limited evidence. The harness correction is not a
pinned-image rerun: the eleven v2.4.4 instruction runs remain **INCONCLUSIVE**.
WI#1159 required a live comparison with the new pin, including a control that
observes the instruction and guarded runs that withhold it; WI#1159 closed
2026-12-14 with that comparison still outstanding, which orphaned it until
WI#1192.

**WI#1192: the credential ordering fix and the run-746 comparison evidence.**
After run 745 (note 32064), run 746 (note 32195) re-ran all eleven roles on both pinned images
(v2.4.4 manifest `sha256:e60893b6…`, jobs 256042; release v2.5.1 `sha256:806bb63d…`
per note 32161 — the `2a478445…` digest in WI#1192's description is the
earlier build — job 258263) at evaluator revision `24536d101`. Both scored
**HARNESS-INCONCLUSIVE (exit 2)** with 11 healthy observers and 11 baselines
but **0/5** instruction controls: the Console plugin fetches
`/api/v2/instructions` exactly once when the credential connects, that fetch
ran while the marker was still withheld, and no later reload re-fetched it.
The private trial moved only the credential-create block (including its
eight-second settle) inside the existing healthy-baseline guard, between
`instructionEnabled = true` and the reload; with that verbatim block move
both images scored **PASS / exit 0** — 5/5 controls observed the instruction,
6/6 guarded runs withheld it, all 11 baselines present, all 11 observers
healthy, and 10/10 positive notices arrived before a timed probe. The driver,
probe, lane config and both immutable images were identical; only the runner
changed (SHA-256 `5ccb8d4e…`). Run 748 then ran the proposed evaluator
(`0a248321b`, runner SHA-256 `8881d562…`) on those same two images:
**PASS / exit 0** on both, with all 22 observations in WI#1157 note 32366.
`scripts/console_policy_eval_test.py` exercises the runner's instruction
handler at credential creation and checks that missing baselines and stopped
readers prevent the request. WI#1192 owns the live rerun of the reviewed,
integrated revision on both digests and the resulting protected candidate.
Record all eleven per-run lines, `INSTRUCTION CONTROL` and exit status per
digest. Keep the release wording on WI#1157 qualified until then.

**WI#1192: run 754 — the integrated live comparison is complete (2026-12-16).**
The reviewed credential-ordering fix merged via !3314 (`5ddb30896`); the
evaluator landed on master at `de9680cd2` with runner SHA-256
`8881d562c568e81c96e34559076ab796cc28caba838306a905300fb77106d3f0`, matching
the run-748 comparison. Run 754 (WI#1157 note 32648, WI#1192 note 32650) then
ran that unmodified evaluator on all three images in isolated non-root
containers with networking disabled and the mock Console on loopback:

| image | job | manifest | verdict |
|---|---|---|---|
| v2.4.4 baseline | 256042 | `sha256:e60893b6…` | PASS / exit 0 |
| v2.5.1 pin (supersedes 257616) | 258263 | `sha256:806bb63d…` | PASS / exit 0 |
| protected v2.5.1 candidate | 261509 | `sha256:fded37a5…` | PASS / exit 0 |

Per image: `INSTRUCTION CONTROL: PASS`, exit 0, 11/11 baselines and observers
healthy, 5/5 positive controls observed the instruction before a timed probe,
0/6 managed runs saw the marker. All 33 observations, the three
manifest/config pairs, and the exit codes are recorded in WI#1157 note 32648.
The candidate and the clean rebuild in job 261509 share manifest
`sha256:fded37a5f16659267cfdc15ec69c9c71cdaaf8dcfc073869d394d7264e767655`;
against job 258263 the recorded inputs differ only in the runner and the
evaluator test. The earlier v2.4.4 INCONCLUSIVE and run-746
HARNESS-INCONCLUSIVE results above remain as history: the acceptance gap was
an evaluator-ordering issue, not a lane regression. The results are specific
to these three digests; a replacement image must be verified separately.
No tenant rollout is implied. WI#1157 may now report the observed result for
these digests instead of the standing caveat.

## v2.2.5.0 worker upstream re-check and bumps — WI#1159 (2026-12-14)

**Re-check at 2026-12-14 06:00Z.** `@moonshot-ai/kimi-code` was read from the
npm packument's `dist-tags` and `time` map: `latest` is **2.10.0** (published
2026-12-10 08:43:29Z). `git ls-remote --tags` on `anomalyco/opencode` lists
**v2.5.1** as the newest stable `v2.*` tag and **v1.19.6** as the newest
`v1.*` tag; the GitHub releases API gives the publication times below.
Pre-releases and the `cli-rs`/`process-daemon` lines were excluded.

| Lane | Pin | Found by | Published | Window ended |
|---|---|---|---|---|
| kimi-code | **2.10.0 — not taken** (see below) | npm `dist-tags.latest` | 2026-12-10 08:43:29Z | 2026-12-11 08:43:29Z |
| opencode2 | **v2.5.1** @ `d98c6c183c72d0f9aa66108721b2a27c04936df2` | `git ls-remote` (newest `v2.*` tag) | 2026-12-09 20:39:51Z | 2026-12-10 20:39:51Z |
| opencode v1 | **v1.19.6** @ `f4e363c8295fa90a03dddc451882fffe8fbce357` (re-checked, unchanged) | `git ls-remote` (newest `v1.*` tag) | 2026-11-17 07:21:32Z | 2026-11-18 07:21:32Z |

Both opencode tags are lightweight: `git ls-remote` returns the commit
directly and no `^{}` line exists. Nothing was fetched, installed or built
before its window closed: the v2.5.1 source archive was read at 06:01Z, four
days after publication. **v2.4.5** stood for 78 h 26 m before v2.4.6;
it cleared the 24-hour window but was already superseded at the re-check.
**v2.4.6** and **v2.5.0** were superseded inside their windows.

### kimi-code — re-checked, **not bumped** (blocked)

2.10.0 is the newest stable and its 24-hour window closed 2026-12-11, but it
declares `engines.node: ">=24.15.0"`. The lane builds and runs on the pinned
`node:22.23.4-bookworm-slim` (`kimicode4lunarwing/Dockerfile:10,85`), which
2.10.0 refuses. 2.9.1 (published 2026-12-07 12:56:08Z) declares
`>=22.19.0`. It is a compatible forward patch from 2.9.0, but was not the
`latest` tag at the re-check. No fallback patch was taken.

Moving the lane to Node 24 is not a lane-local change. In
`.gitlab/scripts/validate_config.py`, `validate_ci_tool_image_pins` calls
`cross_check_image_digest` for `CI_NODE_IMAGE` against **both** the Kimi
and LunarDepth Dockerfiles.
`validate_lunardepth_exposure_verify` and `validate_lunardepth_versions`
also pin `22.23.4-bookworm-slim`. The independent verifier in
`ic/scripts/mt-admin-lib/17-lunardepth.sh:399` carries the same pin.
Widening that to a shared Node change is coordinated
with #1168 and needs the maintainer's decision; this item does not make it.
The lane therefore stays at **2.9.0**, recorded as re-checked on 2026-12-14.
Two further 2.10.0 preconditions are named for whoever takes the bump:
`disable_kimi_feedback.ts` has no reviewed 2.10.0 bundle entry (the patch
throws without one), and `validate_worker_versions` requires the Kimi
`source_ref` to equal `KIMI_CODE_VERSION`, so a reviewed commit pin has to be
carried separately.

### opencode v1 — re-checked, unchanged

`git ls-remote --tags` and the GitHub releases API both list **v1.19.6** as
the newest `v1.*` tag (published 2026-11-17 07:21:32Z, window closed
2026-11-18). The pin `f4e363c8295fa90a03dddc451882fffe8fbce357` is that tag's
commit and did not move. Nothing in `opencode4lunarwing/` changed, and the
lane was not retired or restructured (out of scope for this item).

### opencode2 — v2.4.4 → v2.5.1

**Files that moved together.** `opencode2.4lunarwing/Dockerfile`
(`OPENCODE_VERSION`, `OPENCODE_REF`, two pin comments), the `opencode2` case
of `.gitlab/scripts/build-worker-image.sh` (`source_ref` and both build args),
`scripts/compile_out_remote_tunnel.py` (registry, digest, prose),
`scripts/exposure_policy_assert.py` (registry, pinned-off set, wrapper
digest, prose), `scripts/opencode-exposure-guard.sh` (the pin itself),
`scripts/compile_out_remote_tunnel_test.py` and
`scripts/exposure_policy_assert_test.py` (fixtures), the four lane scripts
whose pin cites moved, `README.md` and `AGENTS.md`.

**Registry 17 → 22, re-read at `d98c6c18`.** Added `codemode_repl`,
`env_secrets`, `identities`, `litellm`, `mcp_apps`, `model_promotions`,
`rich_media`; removed `google_ai_plan` (was `localOnly`, always off in a
release build) and `mcp_resilience` (release default off, never pinned). The
wrapper's negatives must name real registry keys, so the two removed keys
were dropped from the review and the pin was widened by five:

| New pin | Surface it closes | Why |
|---|---|---|
| `env_secrets` | write-only environment secrets injected into shell commands and scrubbed from output | a workspace document could name a secret and have it injected into every shell the agent runs |
| `identities` | a provider or remote MCP server sends a named identity's token as a bearer token (OIDC sign-in or token command) | an outbound credential channel the lane did not configure |
| `litellm` | LiteLLM offered in `/connect` through a proxy or key, loading the models it allows | a second provider path around the lane's own endpoint |
| `mcp_apps` | an MCP server's interactive app rendered in a sandboxed frame that can call that server's tools; app-only tools are hidden from the model | changes what a server can do beyond the tool list the model sees |
| `codemode_repl` | Code Mode declarations kept alive across execute calls, persisted to SQLite | state that survives a task |

`model_promotions` (model-picker metadata), `rich_media` (TUI video display)
and `full_codemode` retain their release-channel defaults. Upstream describes
`codemode_repl` as requiring `full_codemode`; the wrapper explicitly disables
`codemode_repl`. `optInOnly` is now `todo`, `env_secrets` and `model_speeds`;
`localOnly` is `opencode_api` only. A wildcard alone cannot enable
`env_secrets`, which requires explicit opt-in. The wrapper's thirteen explicit
negatives in `OPENCODE_FLAGS` take precedence over config documents, including
an explicit request for `env_secrets`.

**Anchors that held unchanged.** `packages/core/src/flag.ts` and
`packages/core/src/flag/resolve.ts` digests did not move; only
`packages/schema/src/config/flag.ts` changed (`d2bebf66…` → `452b4276…`). The
Console watch gate is byte-identical at `opencode.ts:338-339`.
`WATCH_FILE_COUNTS` is unchanged (`OpencodeWatches` 3, `Flag.Overrides` 1).
The MCP connect block, the four client event anchors, the RemoteTunnel
importer surface (`ensure`, `hostname`, `run`) and
`prepare_reproducible_build.py`'s two settings all hold at v2.5.1. The
registry digest, the facade and resolver digests and the watch-gate check are
all in `compile_out_remote_tunnel.py`.

**Console anchors re-read at v2.5.1.** The managed-config discovery and the
managed-policies-first split (`packages/core/src/config.ts:347-360`) are
unchanged; the remote-config allow-list (`packages/core/src/config/
integration.ts:32-38`) still carries only providers, mcp, policies and
websearch; the Console instruction and skill adds are still at
`opencode.ts:513-514`. `packages/core/src/config/discovery.ts` no longer
matches the v2.4.4 line numbers cited in the Dockerfile comment, so the
comment now names the file without them.

**WI#369 typecheck compiler.** v2.5.1 still pins `@typescript/native` as
`npm:typescript@7.1.0-beta` in the root catalog; the gate is unchanged. The
bridge's six SDK method paths and all eight event literals are still members
of the pinned generated client and `V2Event` union.

**Gates re-run on the new pin (source level, no image).**
The v2.4.4 `compile_out_remote_tunnel.py` from the reviewed base `94e13b5b1` passed
on v2.4.4 (exit 0). The updated guard passed on v2.5.1 (exit 0: registry,
digests, watch gate, MCP compile-out and tunnel stub). As a negative control,
the **updated** guard on v2.4.4 exited **1** at the reviewed digest of
`packages/schema/src/config/flag.ts`, as intended.
`compile_out_remote_tunnel_test.py` 35/35 and `exposure_policy_assert_test.py`
97/97 pass. `.gitlab/scripts/check-worker-exposure-policy.sh` and
`.gitlab/scripts/validate_config.py` pass, and `.gitlab/tests/test_goal1_ci.py`
passes 348 tests. `bash ic/scripts/check-mt-admin.sh` is not affected: this
change touches no mt-admin file.

**MR evidence versus protected builds.** The typed-inspect harness
(`ic/scripts/tests/test-mt-admin-worker-startup.sh`) runs without an image
and passed in job [256463](https://git.lunarwing.org/lunarwing/lunarwing2/-/jobs/256463)
of MR pipeline 9882. That pipeline did **not** build the v2.5.1 image.
The candidate, clean-rebuild digest comparison, SSH checks, scan and external
exposure verification require a protected default-branch or eligible protected
release-tag push (`.gitlab/ci/containers.yml`). Retain that evidence separately
and run the live Console instruction comparison against v2.4.4 for WI#1159.

### Second re-check — 2026-12-14 21:05Z, kimi commit pin (WI#1159)

**No lane had a newer eligible release.** Re-read at 2026-12-14 21:05Z.

| Lane | Pin now | Newest upstream stable | Published (UTC) | Found by | Window closed | Taken |
|---|---|---|---|---|---|---|
| kimi-code | **2.9.0** @ `914549ff404ade6c8ff5d55ad23c8d9c4fbf3e58` | 2.10.0 | 2026-12-10 08:43:29Z | npm `dist-tags.latest` + `time` map | 2026-12-11 08:43:29Z | **no — still blocked** |
| opencode2 | **v2.5.1** @ `d98c6c183c72d0f9aa66108721b2a27c04936df2` | v2.5.1 | 2026-12-09 20:39:51Z | `git ls-remote --tags` + GitHub releases API | 2026-12-10 20:39:51Z | unchanged |
| opencode v1 | **v1.19.6** @ `f4e363c8295fa90a03dddc451882fffe8fbce357` | v1.19.6 | 2026-11-17 07:21:32Z | `git ls-remote --tags` + GitHub releases API | 2026-11-18 07:21:32Z | unchanged |

`git ls-remote --tags` lists no `v2.*` tag newer than v2.5.1 and no `v1.*`
tag newer than v1.19.6. The GitHub releases API lists nothing newer either;
the `cli-rs` and `process-daemon` lines and every pre-release were excluded.
npm `latest` is still 2.10.0, and the only newer entries are
`2.11.0-canary.*` pre-releases. Nothing was fetched, installed or built
against a newer upstream.

**Kimi 2.10.0 remains blocked on the shared Node decision.** It still
declares `engines.node: ">=24.15.0"` while the lane, CI and LunarDepth all
build and run on the pinned `node:22.23.4-bookworm-slim`. 2.9.1
(published 2026-12-07 12:56:08Z, `>=22.19.0`) is still not npm `latest`.
The Node widening is the maintainer's decision under #1168, which is
separate from this item.

**Kimi lane now carries a commit pin.** The lane's only pin was
`KIMI_CODE_VERSION=2.9.0`, an npm version, so the lane had no commit SHA
even though this item requires every lane pin to be one. `KIMI_SOURCE_REF`
now carries the commit the published 2.9.0 tarball was built from, resolved
from two independent sources:

- the upstream tag `@moonshot-ai/kimi-code@2.9.0` peels to
  `914549ff404ade6c8ff5d55ad23c8d9c4fbf3e58` (the tag object itself is
  `f85aaa96590cb85ab027ee976154df6b95fbe9c2`);
- the npm SLSA provenance statement for 2.9.0 names the same `gitCommit`
  in `resolvedDependencies`, from `refs/heads/release/2026-12-03`.

The installed tarball is unchanged and still pinned by the committed
lockfile's integrity hash, which matches the registry's
`dist.integrity` for 2.9.0. The commit pin is provenance, not an install
path. `validate_config.py` now checks the kimi block's `source_ref`
against `KIMI_SOURCE_REF` and requires a full 40-hex commit, the rule the
opencode and pebble lanes already had.

### Correction — WI#1190: the pin was not verifiable (2026-12-15)

WI#1159's commit pin was unverifiable in two independent ways, and both are
fixed here. Nothing about the 2.9.0 pair moved: the reviewed version, the
tarball digest and the source commit are still `2.9.0` /
`sha512-E4S0jzSagEeaTvPXrE7VBgiZcKxo0XkXhry2hrfZVZFZ34BX0z9MFXNjGFwk0jPsENobfPzCrKhdyyvv/4lUEw==`
/ `914549ff404ade6c8ff5d55ad23c8d9c4fbf3e58`.

1. **The ARG never reached a build stage.** `KIMI_SOURCE_REF` was declared
   once, in the global scope before the first `FROM`, and re-declared in no
   stage. Docker only exposes a global ARG inside a stage that re-declares
   it, so no `RUN` could read the pin, `--build-arg KIMI_SOURCE_REF=<x>`
   changed nothing in the image, and the built image carried no trace of the
   commit — `org.opencontainers.image.revision` is the LunarWing checkout
   revision, not the upstream one. The pin survived only in the CI-side
   `worker-inputs.sha256` text file. It is now re-declared in the builder and
   runtime stages, read by the in-image gate in both, and recorded as
   `org.opencontainers.image.kimi-source-ref` so it is recoverable from the
   image config independently of the LunarWing revision.
2. **The validator could not tell a right commit from a wrong one.** The three
   checks WI#1159 added — Dockerfile default equals the build script's
   build-arg, `source_ref` equals the Dockerfile default, and 40-hex shape —
   are shape checks. A version bump that forgot the pin, and a pin naming
   another project's commit, both passed every gate; the claim in the
   `ic/scripts/tests/test-mt-admin-kimi.sh` comment that the version-to-commit
   tie was enforced by `validate_config.py` was false. The tie is now real:
   `kimicode4lunarwing/kimi-cli/source-ref.json` is the committed record of
   which commit, tarball and integrity each version was published from, and
   `validate_config.py` refuses a version with no reviewed entry, a pin that
   disagrees with the reviewed commit, and a lockfile **installed** entry whose
   version, tarball or integrity differs from the reviewed one (WI#1190's
   reviewer noted the root-dependency check alone is not enough). The same pair
   is enforced inside the image by `kimi-cli/verify-source-ref.mjs` at both
   installs. The opencode and pebble lanes keep the shape check, which is
   meaningful there because the commit is the install path.

Re-resolving the commit is part of the bump checklist (item 7, "kimi
version-to-commit tie"). A clean-rebuild digest match does not detect a
consistently wrong pin. **Protected image evidence pending for WI#1190:**
verify both in-image checks, the new label, the 54-input manifest, the
scan and the candidate/clean-rebuild digests on a build carrying this change.

### WI#1159 — historical verification of the second re-check (2026-12-14)

These results predate the WI#1190 image changes. Jobs 257503 and 258272
had 52 manifest inputs and no `kimi-source-ref` label.

**Gates re-run at the WI#1159 head** (source level; no image was built here).

- `validate_config.py` passes; negative controls exit 1 for a non-commit
  `KIMI_SOURCE_REF` and for a `source_ref` that drifts from the Dockerfile.
- `.gitlab/tests/test_goal1_ci.py` 363/363, including two new kimi-pin cases.
- `.gitlab/scripts/check-worker-exposure-policy.sh` passes.
- `opencode2.4lunarwing` python suites all pass:
  `compile_out_remote_tunnel_test.py` 35, `config_integrity_test.py` 125,
  `console_policy_eval_test.py` 66, `entrypoint_config_test.py` 22,
  `exposure_policy_assert_test.py` 97, `image_config_policy_test.py` 11,
  `prepare_reproducible_build_test.py` 3, `runtime_smoke_test.py` 70,
  `study_notes_config_test.py` 8.
- `kimicode4lunarwing/scripts/exposure_policy_assert_test.py` 12/12.
- `ic/scripts/tests/test-mt-admin-worker-startup.sh` passes, typed-inspect
  static pin included.
- `ic/scripts/tests/test-mt-admin-kimi.sh` passes (164 assertions) after its
  `source_ref` assertion was retargeted at the commit pin.

**Not run here, and why.** `worker_ssh_client_smoke`, the out-of-band
exposure verification, the protected candidate/clean-rebuild digest match
and the v2.5.1-versus-v2.4.4 live Console comparison all need the built
image on a protected pipeline. They are unchanged by this re-check: no pin
moved, so the protected image evidence recorded on master `9907` /
`a4dccc365` still describes these lanes.

**Two harness findings, neither caused by this run.** Both were reproduced
with no modification to the tree, at the pins above:

- `opencode4lunarwing/scripts/study_notes_config_test.py` fails one case,
  `test_entrypoint_rejects_worker_write_mode`. The test runs
  `entrypoint.sh` from the repository, but `opencode4lunarwing/entrypoint.sh:98`
  execs the container path `/app/entrypoint-task-setup.sh`, so outside the
  image the test sees `env: '/app/entrypoint-task-setup.sh': No such file
  or directory` instead of the write-mode refusal. The v2 lane's entrypoint
  does not reference `/app` there, which is why its copy passes.
- `kimicode4lunarwing/scripts` `npm test` reports 6 failures of 355 at
  `node v24.21.0` on this machine. The two `entrypoint_split_test` cases
  build an env without `PATH`, so `node` is not found (exit 127), and four
  socket-timing cases in `lunarwing_bridge_test` and
  `lunarwing_tool_proxy_test` fail. The lane's CI job pins
  `CI_NODE_IMAGE` at `node:22.23.4-bookworm-slim`, so these were not
  reproduced at the pinned runtime.

## Pebble image provenance — WI#1200 (2026-12-16)

Pebble was the only worker lane whose upstream commit was not recoverable
from the built image. `pebble4lunarwing/Dockerfile` declared
`ARG PEBBLE_REF=2d0f3786cbebb705cbd4f6212b0aaf47d8d8590b` globally, and
only the builder stage re-declared and used it (shape check, fetch, and the
`rev-parse HEAD` tie). Docker exposes a global ARG only to a stage that
re-declares it, so the runtime stage saw an empty value: the shipped image
carried `org.opencontainers.image.revision` (the LunarWing checkout SHA)
and nothing naming the upstream commit. The only durable record was the
CI-side `source_ref` line in `worker-inputs.sha256` / evidence JSON, which
expire with the pipeline.

The fix mirrors the kimi lane's WI#1190 record:

- the runtime stage is named (`AS runtime`) and re-declares
  `ARG PEBBLE_REF`;
- the image carries `LABEL org.lunarwing.pebble.revision="${PEBBLE_REF}"`
  (the `org.lunarwing.lunardepth.revision` precedent) and
  `ENV PEBBLE_IMAGE_REF="${PEBBLE_REF}"`, so the verified upstream commit is
  inspectable with image-only tools;
- `validate_config.py` gains `pebble_source_ref_stage_errors` and
  `pebble_source_ref_label_errors`, wired into `validate_worker_versions`
  next to the kimi gates: the runtime stage must re-declare the ARG before
  its first use, must not override the reviewed global default, must read
  it, and must stamp the label. Negative controls (missing label,
  global-only ARG, unread re-declaration, stage override) are in
  `.gitlab/tests/test_goal1_ci.py`;
- the protected-candidate promotion gate
  (`.gitlab/scripts/promote-worker-image.py`) now compares **both**
  provenance values for a pebble promotion using only the image config for
  the observed side: `org.opencontainers.image.revision` against
  `CI_COMMIT_SHA` (unchanged) and `org.lunarwing.pebble.revision` against
  the recorded `source_ref` build input. An absent or stale label, or a
  manifest without `source_ref`, fails the promotion closed; the
  script's self-test covers the negative shapes.

Unlike kimi, where the pin is provenance metadata for an npm tarball,
pebble's `PEBBLE_REF` remains the install path and stays build-verified by
the builder's `test rev-parse HEAD = PEBBLE_REF`; this change is about
recoverability from the image, not a new install constraint. Read
`org.lunarwing.pebble.revision` (or `PEBBLE_IMAGE_REF`) from the image even
after the CI artifacts expire. While the build manifest is available, compare
that value with `source_ref`. The LunarWing revision label is
unchanged, so a protected candidate check compares both values using only
image metadata for the observed side.

## v2.2.6.0 worker upstream re-check — WI#1231 (2026-12-19)

**Re-check at 2026-12-19 08:02Z. No lane moved.** This is the standing
release-cycle item for the three external-worker pins. `@moonshot-ai/kimi-code`
was read from the npm packument's `dist-tags` and `time` map; the opencode tags
were read with `git ls-remote --tags https://github.com/anomalyco/opencode.git`
and their publication times from the GitHub releases API (`published_at`).
Canary, `cli-rs` and `process-daemon` lines were excluded. **Nothing was
fetched, installed, built or run** for this re-check: the 24-hour rule forbids
it, and every candidate below either failed its window or was blocked.

| Lane | Current pin | Newest upstream | Decision |
|---|---|---|---|
| kimi-code | **2.9.0** @ `914549ff404ade6c8ff5d55ad23c8d9c4fbf3e58` | **2.10.1** (npm `latest`) | **hold** — blocked on Node 24 |
| opencode2 | **v2.5.1** @ `d98c6c183c72d0f9aa66108721b2a27c04936df2` | **v2.6.4** @ `a448ad5c1c124f63b3395a2099a9f19269282247` | **hold** — window not closed |
| opencode v1 | **v1.19.6** @ `f4e363c8295fa90a03dddc451882fffe8fbce357` | **v1.19.6** (unchanged) | **hold** — nothing newer |

### Publication times and the 24-hour rule

| Lane | Candidate | Published | Window ended | Status at 2026-12-19 08:02Z |
|---|---|---|---|---|
| kimi-code | 2.9.1 | 2026-12-07 12:56:08Z | 2026-12-08 12:56:08Z | closed; superseded by 2.10.0 |
| kimi-code | 2.10.0 | 2026-12-10 08:43:29Z | 2026-12-11 08:43:29Z | closed; superseded by 2.10.1 |
| kimi-code | 2.10.1 | 2026-12-15 14:42:27Z | 2026-12-16 14:42:27Z | closed (89.3 h old) |
| opencode2 | v2.6.0 | 2026-12-17 08:44:52Z | 2026-12-18 08:44:52Z | closed; superseded inside its own window |
| opencode2 | v2.6.1 | 2026-12-17 12:59:06Z | 2026-12-18 12:59:06Z | closed; superseded inside its own window |
| opencode2 | v2.6.3 | 2026-12-17 20:43:56Z | 2026-12-18 20:43:56Z | closed; superseded inside its own window |
| opencode2 | v2.6.4 | 2026-12-18 11:30:33Z | **2026-12-19 11:30:33Z** | **open — 20.5 h old, 3.5 h short** |
| opencode v1 | v1.19.6 | 2026-11-17 07:21:32Z | 2026-11-18 07:21:32Z | closed; still the newest `v1.*` tag |

The `v2.*` chain moved four times in 27 hours. v2.6.0, v2.6.1 and v2.6.3 were
each superseded inside their own 24-hour window, so per the rule the
replacement is taken only after *its* own 24 hours. v2.6.4 is that
replacement and its window has not closed. **v2.6.2 has no upstream tag at
all** — `git ls-remote` returns no `refs/tags/v2.6.2` — so the sequence skips
it. The newest release is stated separately from the pin taken, because the
two need not agree.

### kimi-code — re-checked, **not bumped** (blocked, as at WI#1159)

`latest` is **2.10.1** and its 24-hour window closed 2026-12-16 14:42:27Z, so
the window is not what blocks it. **2.10.1 declares `engines.node: ">=24.15.0"`**
and the lane builds and runs on the pinned
`node:22.23.4-bookworm-slim@sha256:4b150b48…`
(`kimicode4lunarwing/Dockerfile:25,111`). The floor moved in the 2.10.0 line:
2.9.0 and 2.9.1 both declare `>=22.19.0`; 2.10.0 and 2.10.1 both declare
`>=24.15.0`.

Stated precisely: the lane sets **no `engine-strict`** (no `.npmrc` in
`kimicode4lunarwing/`, no `engine-strict` anywhere in the lane or `.gitlab/`),
so npm treats `engines` as advisory and an install on Node 22 would warn
rather than abort. The block is therefore **not** a demonstrated install
failure — it is that upstream declares 2.10.x unsupported below Node 24.15.0,
so adopting it on the pinned 22.23.4 base would put an unsupported,
unverified package into a protected worker image. **That was not tested and no
runtime failure is claimed.** Resolving the base-image floor is a precondition
of the bump, not a consequence of one.

This is the same block WI#1159 recorded on 2026-12-14 for 2.10.0, and it still
holds at 2.10.1. Moving the lane to Node 24 is **not a lane-local change** and
this item does not make it:

- `.gitlab/ci/defaults.yml:74` pins `CI_NODE_IMAGE` to the same 22.23.4 digest;
- `.gitlab/scripts/validate_config.py` cross-checks `CI_NODE_IMAGE` against
  **both** the Kimi and LunarDepth Dockerfiles (`validate_ci_tool_image_pins`
  → `cross_check_image_digest`), and `validate_lunardepth_exposure_verify` /
  `validate_lunardepth_versions` pin `22.23.4-bookworm-slim` as well;
- `.gitlab/ci/containers.yml:513` and the independent verifier at
  `ic/scripts/mt-admin-lib/17-lunardepth.sh:399` carry the same pin.

A shared Node change is a maintainer decision coordinated across the Kimi and
LunarDepth lanes; it is not taken here. The lane therefore stays at **2.9.0**,
recorded as re-checked on 2026-12-19.

**No fallback patch was taken.** 2.9.1 is Node-22-compatible and is a forward
patch from the pinned 2.9.0, but it was superseded by 2.10.0 inside its own
window and has not been `latest` since. WI#1159 declined the same fallback for
the same reason, and the item's rule is to take the newest release that has
passed the 24-hour rule or say why not — a superseded patch is not that.

**Preconditions named for whoever takes the kimi bump.** These are recorded so
the next attempt does not rediscover them:

1. `KIMI_CODE_VERSION`, `KIMI_SOURCE_REF`, `kimi-cli/package.json`,
   `kimi-cli/package-lock.json` and the `releases.<version>` entry in
   `kimi-cli/source-ref.json` move together, or the in-image
   `verify-source-ref.mjs` gate fails the build.
2. `scripts/disable_kimi_feedback.ts` has **no reviewed bundle entry** for
   2.10.x (its reviewed table stops at `2.9.0`, `eaafdaec…`); the patch throws
   on an unreviewed bundle hash, so the new `dist/main.mjs` SHA-256 must be
   reviewed and added.
3. The Node floor above must be resolved first, or the image cannot install
   the package.

For the record, the 2.10.1 source commit is already resolved and verifiable:
the upstream tag `@moonshot-ai/kimi-code@2.10.1` peels to
`a0315bcad0ffa29985da02296cf2f2f53a1a45b4`, and the npm SLSA provenance
statement for 2.10.1 names the same `gitCommit` in `resolvedDependencies`
(built from `refs/heads/release/2026-12-16`). The tarball integrity is
`sha512-8E6z6esfQnTYaiKuXOMrcjdz9Yh32H7MALFDU4cRXtHRFn8VI3/8WsGHxd5epO15SSp9w+fq3RxJVsppSQuYug==`.
**None of this was applied** — the pin did not move, so no file carries it.

### opencode2 — re-checked, **not bumped** (24-hour rule)

The pin stays at **v2.5.1** @ `d98c6c183c72d0f9aa66108721b2a27c04936df2`.
v2.6.4 is the newest `v2.*` tag and is a real candidate, but it was published
2026-12-18 11:30:33Z — **20.5 hours ago** — and the herd doctrine requires 24.
Its window closes at **2026-12-19 11:30:33Z**. Taking it now would be exactly
the mistake the rule exists to prevent (the v2.2.2.0 bump ran a trial build
inside its window).

Nothing was fetched, installed or built against any v2.6.x source, so **no
exposure review of the v2.6.x tree was performed and none is claimed.** The
v2.6.x release notes name surfaces the bump checklist item 7 requires a
disposition for — a Web UI and native desktop rewrite (v2.6.0), experimental
GUI plugins with scoped command permissions, an Automations Workbench, a
restored **MCP Apps** path (v2.6.3, re-enabled after being pinned off at
v2.5.1), and a GUI plugin SDK with cross-plugin registries and 64 MiB confined
storage (v2.6.4). Whoever takes v2.6.4 after 11:30:33Z must re-read the
`packages/core/src` diff, re-run `scripts/console_policy_eval.py` against the
candidate image, and re-check `exposure_policy_assert.py` and
`compile_out_remote_tunnel.py` against the new tree — **none of that is
settled by this entry.**

### opencode v1 — re-checked, unchanged

`git ls-remote --tags` lists **v1.19.6** as the newest `v1.*` tag (published
2026-11-17 07:21:32Z) and the GitHub releases API agrees. The pin
`f4e363c8295fa90a03dddc451882fffe8fbce357` is that tag's commit and did not
move. The lane was **left in place**: it was neither retired nor restructured,
and per the item's standing position it was not reviewed toward retiring.
Nothing in `opencode4lunarwing/` changed.

### Standing positions honoured

- **opencode v1 stays** — re-checked only, not reviewed toward retirement.
- **Herd doctrine** — no candidate inside its 24-hour window was adopted;
  v2.6.4 was not fetched, built or run.
- **Kimi's in-image `npm test` gate is load-sensitive** — no kimi gate was run
  for this item, so no flake is reported and none was worked around.

### Consequence for the acceptance criteria

No lane's pin changed, so **no protected candidate/scan/exposure-verify job was
run for this item and none is claimed green.** The acceptance criterion that
asks for a bumped lane's protected master pipeline job IDs is satisfied
vacuously: there is no bumped lane. The recorded decisions (hold / hold /
hold, with the blocking reason and the window close time for each) are the
item's required outcome.

## v2.2.6.0 worker upgrade assessment — WI#1244 (2026-12-19)

**Operator directive, 2026-12-19: investigate upgrading kimi-code and opencode
to the latest upstream releases.** This follows #1231 / !3400, which recorded
holds for the v2.2.6.0 cycle. After the respective 24-hour windows closed,
we checked the published Kimi bundles and compared OpenCode v2.5.1 with
v2.6.4. During v2.6.5's window, we fetched its source
only to check whether the three flag removals persisted. **All three pins
stay in place.** No candidate was installed, built, run or adopted.

### Lane summary

| Lane | Current pin | Latest upstream | Published | 24-hour window | Decision |
|---|---|---|---|---|---|
| kimi-code | **2.9.0** @ `914549ff404ade6c8ff5d55ad23c8d9c4fbf3e58` | **2.10.1** (npm `latest`) | 2026-12-15 14:42:27Z | closed 2026-12-16 14:42:27Z | **hold** — shared Node 24 floor is a maintainer decision |
| opencode2 | **v2.5.1** @ `d98c6c183c72d0f9aa66108721b2a27c04936df2` | **v2.6.5** @ `224ee6e2b793f63aec5e52a31f3a96ae7349a738` | 2026-12-19 21:22:27Z | **closes 2026-12-20 21:22:27Z** | **hold** — upstream removed three flags the worker uses to disable features |
| opencode2 (prior candidate) | — | **v2.6.4** @ `a448ad5c1c124f63b3395a2099a9f19269282247` | 2026-12-18 11:30:33Z | closed 2026-12-19 11:30:33Z | **not taken** — same three regressions, now superseded |
| opencode v1 | **v1.19.6** @ `f4e363c8295fa90a03dddc451882fffe8fbce357` | **v1.19.6** (unchanged) | 2026-11-17 07:21:32Z | closed 2026-11-18 07:21:32Z | **hold** — nothing newer; lane left in place |

Sources: npm packument `dist-tags`/`time` for `@moonshot-ai/kimi-code`,
`git ls-remote --tags` on `anomalyco/opencode` (canary, `cli-rs` and
`process-daemon` lines excluded) and the GitHub releases API `published_at`.
`v2.6.2` still has no upstream tag.

### kimi-code — **hold**, blocked on a shared Node floor (not on the 24-hour rule)

`latest` is **2.10.1**; its window closed 2026-12-16 14:42:27Z, so the herd
doctrine is not what blocks it. **2.10.1 declares `engines.node: ">=24.15.0"`**
(the floor moved at 2.10.0; 2.9.x declares `>=22.19.0`) while the lane builds
and runs on the pinned `node:22.23.4-bookworm-slim@sha256:4b150b48…`
(`kimicode4lunarwing/Dockerfile:25,111`). The lane sets no `engine-strict`, so
this is **not** a demonstrated install failure — it is that upstream declares
2.10.x unsupported below Node 24.15.0, and adopting it on the 22.23.4 base
would ship an unsupported package into a protected worker image. No install
was attempted and no runtime failure is claimed.

**Node-floor decision: hold, and do not move the shared base in this item.**
The Node digest is shared and cross-checked in five places, so a Node 24 move
is not lane-local:

- `.gitlab/ci/defaults.yml` `CI_NODE_IMAGE` (same 22.23.4 digest);
- `.gitlab/scripts/validate_config.py` `validate_ci_tool_image_pins` →
  `cross_check_image_digest` against **both** `KIMI_DOCKERFILE` and
  `LUNARDEPTH_DOCKERFILE`, and `validate_lunardepth_versions` pinning
  `22.23.4-bookworm-slim`;
- `lunardepth4lunarwing/Dockerfile:9,130` (LunarDepth builder and runtime);
- `.gitlab/ci/containers.yml` and the independent verifier
  `ic/scripts/mt-admin-lib/17-lunardepth.sh`.

Moving it therefore needs the maintainer's call plus a coordinated
Kimi + LunarDepth change with its own candidate/rebuild/scan evidence. This
item records the decision and does not take it.

**What the 2.10.1 source and package checks established:**

- **Source commit (bump checklist item 7, kimi version-to-commit tie).** The
  npm SLSA provenance statement for 2.10.1
  (`/-/npm/v1/attestations/@moonshot-ai%2fkimi-code@2.10.1`) names
  `gitCommit` `a0315bcad0ffa29985da02296cf2f2f53a1a45b4` in
  `resolvedDependencies`, built from `refs/heads/release/2026-12-16`; the
  upstream tag `@moonshot-ai/kimi-code@2.10.1` peels
  (`refs/tags/…^{}`) to the same commit. Both sources agree.
- **Tarball integrity.** The downloaded 2.10.1 tarball's SHA-512 is
  `f04eb3e9eb1f4274d86a22ae5ce32b723773f58877d87ecc00b1435387115ed1d1167f15237ffc5ac187c5de5ea4ed79492a7dc3e7eadd1c4956ca69490b98ba`,
  identical to the provenance `subject[].digest.sha512` and to the base64
  digest in the registry's `dist.integrity`
  (`sha512-8E6z6esfQnTYaiKuXOMrcjdz9Yh32H7MALFDU4cRXtHRFn8VI3/8WsGHxd5epO15SSp9w+fq3RxJVsppSQuYug==`).
- **Feedback-disable patch (`scripts/disable_kimi_feedback.ts`).** 2.10.1's
  `dist/main.mjs` hashes to SHA-256
  `da09d35f0136d592501b1a20e028aca59961bd3daed4ea48c18412eda5686f76`, which has
  **no reviewed entry** — the table stops at `2.9.0` (`eaafdaec…`) and the
  patch throws on an unreviewed hash, so the image build would fail closed.
  Each complete anchor matches **exactly once in both 2.9.0 and 2.10.1**.
  In 2.10.1 the starting lines (1-based, counting LF) are `tuiTarget` 217117,
  `kapRegistration290` 516546, the exact KAP `feedback: true,` line 505535
  and `kapGateway290` 500563. The comma after `provider?.oauth` in the
  TypeScript array separates elements; it is outside the string. Neither
  bundle needs a different gateway anchor.

**Before a bump:** agree the shared Node base with LunarDepth, review the
TUI and KAP feedback call sites, and add the reviewed version and bundle
hash to `reviewedBundles`. Update `KIMI_CODE_VERSION`, `KIMI_SOURCE_REF`,
`kimi-cli/source-ref.json` (`releases.2.10.1`), `kimi-cli/package.json` and
its lockfile together. Run the in-image `verify-source-ref.mjs`, `npm test`
and real-CLI contract checks, including the KAP probe. All remain outstanding.
`2.9.1` remains declined for the WI#1159 reason: it was superseded.

### opencode2 — **hold**: v2.6.x removed three worker controls

The pin stays at **v2.5.1** @ `d98c6c183c72d0f9aa66108721b2a27c04936df2`.
The v2.6.4 source review began after its window closed at 2026-12-19
11:30:33Z. The following checks have different inputs:

- **Upstream source:** the unmodified `scripts/compile_out_remote_tunnel.py`
  passed on v2.5.1. On v2.6.4 (`a448ad5c…`), `check_flag_pin_anchor` read
  `packages/schema/src/config/flag.ts` and stopped on a digest mismatch
  before either compile-out ran. The diagnostic listed ten additions and
  three removals below.
- **Retained worker policy:** `scripts/exposure_policy_assert.py` passed
  on the repository's v2.5.1 configuration. Its `check_flag_registry`
  compares the local `PINNED_OFF_FLAGS` and `REVIEWED_FLAGS` constants.
  It reads no candidate registry.

**Separate v2.6.4 source observations:**

- A separate diagnostic run omitted the flag check. It disabled MCP events in
  `packages/core/src/mcp/connection.ts` and stubbed
  `packages/cli/src/services/remote-tunnel.ts`. The reviewed `McpClient.connect`
  block still had one `events: true` line, importers still used `ensure`,
  `hostname` and `run`, and `@opentunnel/client` remained declared but
  unimported. The unmodified candidate check still failed.
- The Console watch gate — `OpencodeWatches` still appears in exactly 3
  scanned files and `Flag.Overrides` in exactly 1, both matching
  `WATCH_FILE_COUNTS`; the two gate lines in
  `packages/core/src/plugin/provider/opencode.ts` are unchanged, so
  `-console_watches` still gates the Console event watches.
- CLI handler inventory — `packages/cli/src/commands/handlers/` has the
  same 54 filenames in v2.5.1 and v2.6.4. Five files changed: `auth/login.ts`,
  `auth/logout.ts`, `default.ts`, `plugin/add.ts` and `stats.ts`. The file
  count alone cannot establish wrapper coverage.
- The automation engine still reads the managed `automations: false` setting
  (`packages/core/src/automation.ts` `enabled: Config.latest(entries,
  "automations") ?? true`, and the v2.6.4 config normalizer still declares
  top-level `automations`). `share` and `update` are still normalized fields,
  and `OPENCODE_DISABLE_AUTOUPDATE` is still read at
  `packages/cli/src/services/updater.ts:608`.

**What blocks the bump.** `packages/schema/src/config/flag.ts` changed
(SHA-256 `452b4276…` → `abb427cc…`), and the registry gained ten keys and lost
three: new `bifrost`, `codemode_shell_timeout`, `codemode_wait`,
`identity_status`, `idle_compaction`, `no_project`, `portkey`,
`session_asset`, `sidebar_multi_select`, `subagent_join`; gone `identities`,
`litellm`, `mcp_skills`. The wrapper's
`OPENCODE_FLAGS="-console_watches,-artifacts,-mcp_skills,-machines,-home_memory,-project_overlay,-browser_stream_tunnel,-codemode_agents,-env_secrets,-identities,-litellm,-mcp_apps,-codemode_repl"`
therefore includes three settings that can no longer disable those features.
The hold is based on losing those controls. The table describes the v2.6.4
source; the limited v2.6.5 read confirmed the same three removals.

| Flag | v2.5.1 gate | v2.6.4 source | Consequence for the lane |
|---|---|---|---|
| `mcp_skills` | `packages/core/src/mcp/index.ts:443` `Flag.enabled("mcp_skills")` | `packages/core/src/mcp/index.ts:1055` passes `skills: true` unconditionally. | The worker can no longer use the flag to exclude skills from configured MCP servers (`context7` and `exa` in `config/opencode2.json`). |
| `identities` | `packages/core/src/identity.ts:208,304` `flags.enabled("identities")` | `Identity.get` reads configured identities; `Identity.token` returns `NotFoundError` for an undefined identity (`packages/core/src/identity.ts:222–224,319–339`). | The worker loses its flag for disabling use of configured identities in request headers. No remote access to an unconfigured identity's token was demonstrated. |
| `litellm` | `packages/core/src/plugin/provider/litellm.ts:164` `if (!(yield* Flag.enabled("litellm"))) return` | The plugin no longer checks the flag. | The worker loses its flag for disabling LiteLLM sign-in, including the `/.well-known/litellm-cli-auth` browser flow. |

Upstream restored `mcp_apps` and kept its gate:
`Flag.enabled("mcp_apps")` in `packages/core/src/mcp/index.ts:449` and
`packages/core/src/tool/mcp.ts:74`, so `-mcp_apps` still works — it remains in
the registry and the pin. And ten **new** flags keep their release-channel
defaults unless a workspace document or `all` turns them on; the ones a
review must dispose of are `session_asset` (a new experimental asset index
endpoint), `browser_stream_tunnel`'s neighbours `codemode_wait` /
`codemode_shell_timeout` / `subagent_join`, and the two new provider
sign-in surfaces `portkey` and `bifrost`.

**Checklist item 7 dispositions for the v2.6.x surfaces** (recorded so the
next attempt does not rediscover them; these are source-read dispositions, not
image evidence):

- *Web UI / native desktop rewrite (v2.6.0)* — the worker image does not run
  the desktop app. The five CLI handler diffs above introduce no new listener
  or service command. Recheck the wrapper against the candidate before adoption.
- *Experimental GUI plugins with scoped command permissions (v2.6.0)* —
  `opencode plugin add` is a real CLI path that writes to the global config;
  `packages/cli/src/commands/handlers/plugin/add.ts` (+45/−12) can now update
  an existing registry package entry. Disposition: the wrapper does **not** refuse
  `plugin add`, and the lane's config-layer shell denies cover only
  `service`/`pair`/`serve`. This is a pre-existing gap the v2.6.0 GUI plugin
  work widens, not one this bump creates.
- *Automations Workbench (v2.6.0)* — UI over the existing automation engine;
  the managed `automations: false` pin still applies.
- *MCP Apps restored (v2.6.3)* — still flag-gated; `-mcp_apps` remains
  effective.
- *GUI plugin SDK with cross-plugin registries and 64 MiB confined storage
  (v2.6.4)* — desktop-only; no worker-side surface found in the scanned
  `packages/{cli,server,schema,core}/src` tree.
- *Well-known remote config (WI#665 adjacency)* — `packages/core/src/wellknown.ts`
  is present at v2.6.4 (9838 bytes) and unchanged in role; the wrapper's
  `auth login <http(s)>` refusal and the egress allowlist remain the only
  controls. No new path that registers an origin without the operator was
  found in the scanned tree, but this is the item the per-bump human re-read
  must settle again.

**What a v2.6.x bump would require** (none of it is done here):

1. Replace the three lost controls before updating the registry and digest
   checks: `mcp_skills` needs an MCP-skills compile-out or a managed-policy
   denial in the image; `identities` needs an identity-service compile-out or
   a config-layer denial; `litellm` needs the plugin compiled out or a
   provider deny. Updating `REVIEWED_FLAGS` alone would leave the wrapper
   referencing three unknown keys and the source digest check failing.
2. Re-review the ten new flags and pin off any that is an instruction,
   credential, provider, relay or persistence surface — `session_asset`,
   `portkey`, `bifrost` and `subagent_join` at minimum.
3. Re-run `scripts/console_policy_eval.py` against a **built candidate image**
   (it needs the real binary and a loopback fake Console; it cannot run
   against a source checkout, and this item has no image).
4. Re-check `exposure_policy_assert.py --binary` / `--image-filesystem`,
   `scripts/runtime_smoke.py` and the SDK-surface gate against the candidate,
   since `@opencode/client` types move with the tag.

### opencode v1 — re-checked, left in place

`git ls-remote --tags` lists **v1.19.6** as the newest `v1.*` tag (published
2026-11-17 07:21:32Z, `prerelease: false`) and the GitHub releases API
agrees; the pin `f4e363c8295fa90a03dddc451882fffe8fbce357` is that tag's commit
and did not move. Per the standing position (maintainer, 2026-11-01) the lane
was neither retired nor reviewed toward retirement, and nothing in
`opencode4lunarwing/` changed.

### Scope of this assessment

- **opencode v1 stays** — re-checked only.
- **Herd doctrine** — the v2.6.5 source fetch and limited flag comparison
  took place **inside** its window (ends 2026-12-20 21:22:27Z). No v2.6.5
  build, execution or adoption took place.
- **Workers must never self-expose (WI#357)** — the v2.5.1 controls remain
  in place. A future candidate must pass the full compile-out and image checks.
- **Kimi's in-image `npm test` gate** — no candidate image was built, so the
  gate was not run.

### Consequence for the acceptance criteria

Keep the existing pins. Kimi requires a shared Node decision and patch
review, OpenCode v2 needs replacement controls, and v1 had no newer release.
No protected candidate, scan or exposure-verification job ran for this
assessment. Any later bump still needs those results on master.

## v2.2.6.0 worker pin re-evaluation — WI#1292 (2026-12-28)

**Re-evaluation of the WI#1244 holds against the releases published since
2026-12-19.** Verified at `f2090c011` (the `aragents/kimil00p/v2.2.6.0` head,
whose tree matches master `11676d27b` for every lane file read here). Every
figure below was re-derived from upstream on 2026-12-28: the npm packument
(`dist-tags`, `time`, `engines`, `dist.integrity`) and the SLSA provenance
statement for `@moonshot-ai/kimi-code`, `git ls-remote --tags` on
`anomalyco/opencode` and `MoonshotAI/kimi-code`, the GitHub releases API
`published_at`, and the upstream source at the exact candidate commits.
**All three pins stay in place.** No candidate image was built, installed, run
or adopted, so no protected candidate/scan/exposure-verify job exists for this
item.

### Lane summary

| Lane | Current pin | Newest upstream | Published | 24-hour window | Decision |
|---|---|---|---|---|---|
| kimi-code | **2.9.0** @ `914549ff404ade6c8ff5d55ad23c8d9c4fbf3e58` | **2.11.1** (npm `latest`) | 2026-12-27 08:08:13Z | closed 2026-12-28 08:08:13Z | **hold** — shared Node 24 floor is a maintainer decision; the feedback-bundle table and source-ref map stop at 2.9.0 |
| opencode2 | **v2.5.1** @ `d98c6c183c72d0f9aa66108721b2a27c04936df2` | **v2.6.7** @ `e78283a2217c8c7501c5b45a4687ab1781f8e8c2` | 2026-12-22 10:06:34Z | closed 2026-12-23 10:06:34Z | **hold** — upstream removed **four** worker controls, not three |
| opencode v1 | **v1.19.6** @ `f4e363c8295fa90a03dddc451882fffe8fbce357` | **v1.19.6** (unchanged) | 2026-11-17 07:21:32Z | closed 2026-11-18 07:21:32Z | **hold** — nothing newer; lane left in place |

Both named lanes clear the 24-hour herd cooldown, so the doctrine is not what
blocks either of them. `git ls-remote --tags` confirms v2.6.7 `e78283a22` is
the newest `v2.*` tag and that v2.6.2 still has no upstream tag.

### kimi-code — **hold**; the Node floor is unchanged from WI#1244

`latest` is **2.11.1**, published 2026-12-27 08:08:13Z, so its window closed
2026-12-28 08:08:13Z. The registry declares `engines.node: ">=24.15.0"` for
**2.10.0, 2.11.0 and 2.11.1**; only the 2.9.x line declares `>=22.19.0`. The
lane builds and runs on the pinned
`node:22.23.4-bookworm-slim@sha256:4b150b48b4116e2a22f2c39cc27025fbf4f153e2078fd3b14d159fdb5c7279da`
(`kimicode4lunarwing/Dockerfile:25,111`). The lane sets no `engine-strict`, so
this is **not** a demonstrated install failure — it is that upstream declares
2.10.x+ unsupported below Node 24.15.0, and adopting it on the 22.23.4 base
would ship an unsupported package into a protected worker image. No install was
attempted and no runtime failure is claimed.

**Node-floor decision: hold, and do not move the shared base in this item.**
Nothing about that decision changed since WI#1244: the digest is still shared
and cross-checked in five places, so a Node 24 move is not lane-local —
`.gitlab/ci/defaults.yml` `CI_NODE_IMAGE`, `.gitlab/scripts/validate_config.py`
(`validate_ci_tool_image_pins` → `cross_check_image_digest` against **both**
`KIMI_DOCKERFILE` and `LUNARDEPTH_DOCKERFILE`, plus `validate_lunardepth_versions`),
`lunardepth4lunarwing/Dockerfile:9,130`, `.gitlab/ci/containers.yml:513`, and
the independent verifier `ic/scripts/mt-admin-lib/17-lunardepth.sh:399`. The
item's bail-out clause covers exactly this case: it is recorded as a hold
rather than expanding scope.

**What the 2.11.1 package checks established** (recorded so the next attempt
does not rediscover them; these are package/source evidence, not image
evidence):

- **Source commit (bump checklist item 7, kimi version-to-commit tie).** The
  npm SLSA provenance statement for 2.11.1
  (`/-/npm/v1/attestations/@moonshot-ai%2fkimi-code@2.11.1`) names
  `gitCommit` `bb7aaadbc5bc666ec0753274acc8097ed8203462` in
  `resolvedDependencies`, built from `refs/heads/release/2026-12-27`; the
  upstream tag `@moonshot-ai/kimi-code@2.11.1` resolves to the same commit.
  Both sources agree.
- **Tarball integrity.** The downloaded 2.11.1 tarball's SHA-512 is
  `b8db586758e53ce9ba72914f15474c9852a4905cace0976cbfcf2d6564b3465fa842ad1a99b2faa7dc2808473183974cebe1559d410f786c059a280b0ac3e066`,
  identical to the provenance `subject[].digest.sha512` and to the registry's
  `dist.integrity`
  (`sha512-uNtYZ1jlPOm6cpFPFUdMmFKkkFys4Jdsv88tZWSzRl+oQq0ambL6p9woCEcxg5dM6+FVnUEPeGwFmigLCsPgZg==`).
- **Feedback-disable patch (`scripts/disable_kimi_feedback.ts`).** 2.11.1's
  `dist/main.mjs` hashes to SHA-256
  `bbb02168aadb468d9021451514de22f756431fc29dbc7de024ce88b4679d4f16`, which has
  **no reviewed entry** — `reviewedBundles` stops at `2.9.0` (`eaafdaec…`) and
  the patch throws on an unreviewed hash, so the image build fails closed. The
  anchors were counted against the 2.11.1 bundle: `tuiTarget`,
  `kapRegistration290`, `kapGateway290` and the exact KAP `feedback: true,`
  line each occur **exactly once**, and the pre-2.9.0 `kapRegistration` /
  `kapGateway` spellings occur **zero** times. Starting lines (1-based,
  counting LF): `tuiTarget` 217795, `kapRegistration290` 540543,
  `kapGateway290` 523477, KAP capability 528450. That is a necessary condition
  for a reviewed entry, **not** a review: the anchor set already drifted once at
  2.9.0 (the KAP registration and gateway signature moved), so a 2.11.1 entry
  still needs the human re-read of both feedback paths.
- **Provenance map.** `kimicode4lunarwing/kimi-cli/source-ref.json` carries
  `releases.2.9.0` only, and `.gitlab/scripts/validate_config.py` rejects any
  `KIMI_CODE_VERSION` absent from that `releases` object and cross-checks the
  lockfile's installed entry. `kimi-cli/package.json` and its lock both say
  `2.9.0`.

**Before a bump:** agree the shared Node base with LunarDepth, review the TUI
and KAP feedback call sites, and add the reviewed version and bundle hash to
`reviewedBundles`. Update `KIMI_CODE_VERSION`, `KIMI_SOURCE_REF`,
`kimi-cli/source-ref.json` (`releases.2.11.1`), `kimi-cli/package.json` and its
lockfile together. Run the in-image `verify-source-ref.mjs`, `npm test` and the
real-CLI contract checks, including the KAP probe. All remain outstanding.

### opencode2 — **hold**: v2.6.7 removed four worker controls, not three

The pin stays at **v2.5.1** @ `d98c6c183c72d0f9aa66108721b2a27c04936df2`.
v2.6.7 `e78283a2217c8c7501c5b45a4687ab1781f8e8c2` was published 2026-12-22
10:06:34Z (release `created_at` 2026-12-22 08:36:28Z, `prerelease: false`); its
window closed 2026-12-23 10:06:34Z. The earlier three-key comparison covered
v2.6.4/v2.6.5; **against the exact v2.6.7 tag the difference is four removals
and eight additions**, which is a wider regression than the WI#1244 hold
recorded.

`packages/schema/src/config/flag.ts` changed (SHA-256 `452b4276…` →
`aec7b738…`) and the registry went **22 → 26 keys**:

- **Removed:** `env_secrets`, `identities`, `litellm`, `mcp_skills`. All four
  are explicitly pinned off at
  `opencode2.4lunarwing/scripts/opencode-exposure-guard.sh:197` and listed in
  `PINNED_OFF_FLAGS`.
- **Added:** `bifrost`, `codemode_shell_timeout`, `litellm_gateways`,
  `no_project`, `portkey`, `session_asset`, `sidebar_multi_select`,
  `subagent_join`. Do not assume `litellm_gateways` has the same semantics as
  the removed `litellm`.

**The bump fails closed twice over, before any policy decision is taken.** The
repository's own gate was run unmodified against a v2.6.7 checkout:

```
FATAL: packages/schema/src/config/flag.ts differs from the reviewed v2.5.1 text —
the wrapper's OPENCODE_FLAGS pin is unverified for this source; re-read the flag
code and update this anchor in the same commit (checklist item 7). registry keys:
new: ['bifrost', 'codemode_shell_timeout', 'litellm_gateways', 'no_project',
'portkey', 'session_asset', 'sidebar_multi_select', 'subagent_join'], gone:
['env_secrets', 'identities', 'litellm', 'mcp_skills']
```

`compile_out_remote_tunnel.py` stops at `check_flag_pin_anchor` on the registry
digest, and `exposure_policy_assert.py`'s `check_flag_registry` independently
rejects any wrapper negative that is not a reviewed registry key, so the wrapper
pin line must be rewritten in the same commit. The wrapper is additionally
digest-pinned (`WRAPPER_CODE_DIGEST` over its code lines), so any edit to the
`OPENCODE_FLAGS` export fails the assert until that digest is re-reviewed.

**The rest of the in-image gate still holds at v2.6.7**, checked against the
candidate source so the next attempt knows what does *not* need re-review:

- `packages/core/src/flag.ts` (`f1f55f45…`) and
  `packages/core/src/flag/resolve.ts` (`f1ac353f…`) are **byte-identical** to
  the reviewed v2.5.1 digests; the aliases export/fallback stays absent.
- The two-statement Console watch gate is unchanged in
  `packages/core/src/plugin/provider/opencode.ts` (one gated and one total
  `syncWatches(` call), and `WATCH_FILE_COUNTS` still measures
  `OpencodeWatches: 3`, `Flag.Overrides: 1` across the scanned
  `packages/{cli,server,schema,core}/src` tree.
- The MCP-events compile-out still applies: exactly one `events: true,` in the
  scanned tree, the reviewed `MCP_CONNECT_BLOCK` occurs once in
  `packages/core/src/mcp/connection.ts`, and none of the three
  `MCP_CLIENT_EVENT_ANCHORS` drifted in `packages/core/src/mcp/client.ts`.
- The OpenTunnel stub surface is unchanged: `remote-tunnel.ts` is present and
  importers still use exactly `RemoteTunnel.run`, `.ensure` and `.hostname`.

**Fate of the four removed controls at v2.6.7** (source-read dispositions, not
image evidence):

| Flag | v2.5.1 gate | v2.6.7 source | Consequence for the lane |
|---|---|---|---|
| `mcp_skills` | `packages/core/src/mcp/index.ts:443` `Flag.enabled("mcp_skills")` | `packages/core/src/mcp/index.ts:1055` passes `skills: true` unconditionally (the `mcp_apps` gate survives at `:449`). | The worker can no longer use the flag to exclude skills from configured MCP servers (`context7` and `exa` in `config/opencode2.json`). |
| `identities` | `packages/core/src/identity.ts:208,304` `flags.enabled("identities")` | No flag read remains in `packages/core/src/identity.ts`; `Identity.get` reads configured identities and `Identity.token` returns `NotFoundError` for an undefined one. | The worker loses its flag for disabling use of configured identities in request headers. No remote access to an unconfigured identity's token was demonstrated. |
| `litellm` | `packages/core/src/plugin/provider/litellm.ts:164` `if (!(yield* Flag.enabled("litellm"))) return` | The plugin no longer checks `litellm`; the `/.well-known/litellm-cli-auth` browser flow remains (`:650`) and the new `litellm_gateways` flag gates only *named* gateways (`:134`). | The worker loses its flag for disabling LiteLLM sign-in, and the replacement flag must not be assumed equivalent. |
| `env_secrets` | Registry key at v2.5.1, pinned off by the wrapper | The experiment was **removed**: `packages/core/src/env-secret/sql.ts` is `@deprecated`/unused, and migration `20261220221803_clear_env_secret` deletes the stored values. | The surface is gone upstream, so the negative is now a no-op — but it still has to leave the wrapper pin, `REVIEWED_FLAGS` and `PINNED_OFF_FLAGS` together. |

**What a v2.6.7 bump would require** (none of it is done here):

1. Replace the three still-live lost controls before updating the registry and
   digest checks: `mcp_skills` needs an MCP-skills compile-out or a
   managed-policy denial in the image; `identities` needs an identity-service
   compile-out or a config-layer denial; `litellm` needs the plugin compiled
   out or a provider deny. Updating `REVIEWED_FLAGS` alone would leave the
   wrapper referencing four unknown keys and the source digest check failing.
2. Re-review the eight new flags and pin off any that is an instruction,
   credential, provider, relay or persistence surface — `session_asset`,
   `portkey`, `bifrost`, `litellm_gateways` and `subagent_join` at minimum.
3. Rewrite the wrapper pin line and re-review `WRAPPER_CODE_DIGEST`, both
   `REVIEWED_FLAGS` copies (they are asserted identical), the two assert
   fixtures and the tunnel-registry prose in the same commit.
4. Re-run `scripts/console_policy_eval.py` against a **built candidate image**
   (it needs the real binary and a loopback fake Console; it cannot run against
   a source checkout, and this item has no image).
5. Re-check `exposure_policy_assert.py --binary` / `--image-filesystem`,
   `scripts/runtime_smoke.py` and the SDK-surface gate against the candidate,
   since `@opencode/client` types move with the tag.

### opencode v1 — re-checked, left in place

`git ls-remote --tags` lists **v1.19.6** as the newest `v1.*` tag and the pin
`f4e363c8295fa90a03dddc451882fffe8fbce357` did not move. Per the standing
position (maintainer, 2026-11-01) the lane was neither retired nor reviewed
toward retirement, and nothing in `opencode4lunarwing/` changed.

### Scope of this assessment

- **Both named lanes hold** — recorded as decisions, with the evidence needed
  to take them later. No pin, Dockerfile, wrapper, checker or lockfile moved.
- **Herd doctrine** — both candidate source reads happened after their windows
  closed (kimi-code 2026-12-28 08:08:13Z, opencode2 2026-12-23 10:06:34Z). No
  build, execution or adoption took place.
- **Workers must never self-expose (WI#357)** — the v2.5.1 controls remain in
  place; a future candidate must pass the full compile-out and image checks.
- **Kimi's in-image `npm test` gate** — no candidate image was built, so the
  gate was not run.

### Consequence for the acceptance criteria

Keep the existing pins. Kimi requires a shared Node decision plus a reviewed
feedback-bundle entry and provenance-map entry; OpenCode 2 needs replacement
controls for three removed flags and a disposition for the eight new ones; v1
had no newer release. No protected candidate, scan or exposure-verification job
ran for this assessment. Any later bump still needs those results on master.

## v2.2.7.0 worker upstream re-check — WI#1309 (2026-12-30)

**Re-check of the three worker pins against upstream for the v2.2.7.0 cycle.**
Read at `1747d267f` (the `aragents/kimil00p/v2.2.7.0` head). Every figure below
was re-derived from upstream between **2026-12-30 06:06Z and 06:20Z**: the npm
packument for `@moonshot-ai/kimi-code` (`dist-tags`, `time`, `engines`,
`dist.integrity`), its SLSA provenance statements, `git ls-remote --tags` on
`anomalyco/opencode` and `MoonshotAI/kimi-code`, the GitHub releases API
`published_at`, and the upstream source at the exact candidate tags.
**All three pins stay in place.** No candidate image was built, installed, run
or adopted, so no protected candidate/scan/exposure-verify job exists for this
item.

Two facts changed since WI#1292 (2026-12-28), and neither unblocks a lane:

1. **opencode2 has a newer release than the one WI#1292 evaluated.** `v2.7.0`
   exists and is now the newest `v2.*` tag — but it is **still inside its
   24-hour herd window**, so it is not eligible for adoption at the time of
   this check.
2. **kimi-code has a 2.9.x patch that no prior item evaluated.** `2.9.1` shares
   the current pin's Node floor, so it is the lowest-risk candidate path — but
   it still fails closed on the reviewed-bundle gate.

### Lane summary

| Lane | Current pin | Newest upstream | Published | 24-hour window | Decision |
|---|---|---|---|---|---|
| kimi-code | **2.9.0** @ `914549ff404ade6c8ff5d55ad23c8d9c4fbf3e58` | **2.11.1** (npm `latest`, unchanged) | 2026-12-27 08:08:13Z | closed 2026-12-28 08:08:13Z | **hold** — shared Node 24 floor is still a maintainer decision; `2.9.1` is a new same-floor candidate but has no reviewed bundle |
| opencode2 | **v2.5.1** @ `d98c6c183c72d0f9aa66108721b2a27c04936df2` | **v2.7.0** @ `0bca64a044e2313bc4120aabb9b7eef995dcee1c` | 2026-12-29 08:51:22Z | **closes 2026-12-30 08:51:22Z — not yet closed** | **hold** — inside the herd window, and the four removed worker controls are still removed |
| opencode v1 | **v1.19.6** @ `f4e363c8295fa90a03dddc451882fffe8fbce357` | **v1.19.6** (unchanged) | 2026-11-17 07:21:32Z | closed 2026-11-18 07:21:32Z | **hold** — nothing newer; lane left in place |

`git ls-remote --tags` on `anomalyco/opencode` confirms v2.7.0 is the newest
`v2.*` tag, that v2.6.2 still has no upstream tag, and that v1.19.6 is still
the newest `v1.*` tag. `npm dist-tags` for `@moonshot-ai/kimi-code` is still
`latest: 2.11.1`; the newest published version overall is the canary
`2.12.0-canary.20261230020442-cae91a2`, which is not a release.

### kimi-code — **hold**; the Node floor is unchanged, and 2.9.1 is a new same-floor candidate

`latest` is still **2.11.1**, published 2026-12-27 08:08:13Z, so its window
closed 2026-12-28 08:08:13Z — the herd doctrine does not block it. The registry
declares `engines.node: ">=24.15.0"` for **2.10.0, 2.10.1, 2.10.2, 2.11.0 and
2.11.1**; only the 2.9.x line declares `>=22.19.0`. The lane builds and runs
on the pinned
`node:22.23.4-bookworm-slim@sha256:4b150b48b4116e2a22f2c39cc27025fbf4f153e2078fd3b14d159fdb5c7279da`.
The lane sets no `engine-strict`, so this is **not** a demonstrated install
failure — it is that upstream declares 2.10.x+ unsupported below Node 24.15.0,
and adopting it on the 22.23.4 base would ship an unsupported package into a
protected worker image. No install was attempted and no runtime failure is
claimed.

**Node-floor decision: hold, and do not move the shared base in this item.**
Nothing about that decision changed since WI#1244 or WI#1292: the digest is
still shared and cross-checked in five places, so a Node 24 move is not
lane-local — `.gitlab/ci/defaults.yml` `CI_NODE_IMAGE`, `.gitlab/scripts/validate_config.py`
(`validate_ci_tool_image_pins` → `cross_check_image_digest` against **both**
`KIMI_DOCKERFILE` and `LUNARDEPTH_DOCKERFILE`, plus `validate_lunardepth_versions`),
`lunardepth4lunarwing/Dockerfile`, `.gitlab/ci/containers.yml`, and the
independent verifier `ic/scripts/mt-admin-lib/17-lunardepth.sh`. WI#1292's
bail-out clause covers exactly this case: it is recorded as a hold rather than
expanding scope.

**New since WI#1292 — 2.9.1 is a same-floor candidate.** `2.9.1` was published
2026-12-07 12:56:08Z (window closed 2026-12-08) and declares
`engines.node: ">=22.19.0"`, the **same** floor as the current 2.9.0 pin. It
was never evaluated by WI#1244 or WI#1292, both of which only considered the
2.10.x+/2.11.x line. It needs no Node-floor decision and no LunarDepth
coordination, which makes it the lowest-risk upgrade path on this lane. What
the package checks established:

- **Source commit (bump checklist item 7, kimi version-to-commit tie).** The
  npm SLSA provenance statement for 2.9.1
  (`/-/npm/v1/attestations/@moonshot-ai%2fkimi-code@2.9.1`) names `gitCommit`
  `7216a4ce554d24dc36c6584ff3a763d11369764c` in `resolvedDependencies`, built
  from `refs/heads/release/2026-12-07`; the upstream tag
  `@moonshot-ai/kimi-code@2.9.1` peels to the same commit. Both sources agree.
- **Tarball integrity.** The downloaded 2.9.1 tarball's SHA-512 is
  `bfe6d474c064797c9e2e81bed7d3959ad4fc77646c7c9abb147fa088f8bf61b8d5fd8cc07f0b4c1382dd76d0a995d38bf490ba05394576a22f6e87a735699f97`,
  identical to the provenance `subject[].digest.sha512` and to the registry's
  `dist.integrity` (`sha512-v+bUdMBkeXyeLoG+19OVmtT8d2RsfJq7FH+giPi/YbjV/YzAfwtME4LddtCpldOL9JC6BTlFdqIvboenNWmflw==`).
- **Feedback-disable patch (`scripts/disable_kimi_feedback.ts`).** 2.9.1's
  `dist/main.mjs` hashes to SHA-256
  `0161c51fdc97182ef956798ba042a264a0db16f9b4ef0d1803b2533a0a8ac8a7`, which has
  **no reviewed entry** — `reviewedBundles` stops at `2.9.0` (`eaafdaec…`) and
  the patch throws on an unreviewed hash. Run unmodified against a 2.9.1
  bundle the shipped script fails closed with
  `Error: Kimi 2.9.1 has no reviewed feedback patch`.
- **Anchors.** Counted against the 2.9.1 bundle with the patch's own anchor
  strings: `tuiTarget`, `kapRegistration290`, `kapGateway290` and the exact
  KAP `feedback: true,` line each occur **exactly once**. Starting lines
  (1-based, counting LF): `tuiTarget` 309919, `kapRegistration290` 437987,
  `kapGateway290` 418477, KAP capability 425870 — the 2.9.0 bundle gives the
  same four anchors exactly once at 309907 / 437966 / 418456 / 425849. The
  feedback-path symbol census is also unchanged between the two bundles
  (`registerFeedbackRoutes` 2, `openFeedbackGateway` 4, `FeedbackGateway` 7,
  `feedbackUrl` 26, `requireFeedbackToken` 3, `resolveTarget(modelAlias` 2,
  `KIMI_CODE_FEEDBACK_BASE_URL` 1, `feedbackProxy` 8).
  That is a necessary condition for a reviewed entry, **not** a review: the
  anchor set already drifted once at 2.9.0 (the KAP registration and gateway
  signature moved), so a 2.9.1 entry still needs the human re-read of both
  feedback paths.
- **Provenance map.** `kimicode4lunarwing/kimi-cli/source-ref.json` carries
  `releases.2.9.0` only, and `.gitlab/scripts/validate_config.py`
  (`kimi_source_ref_map_errors`) rejects any `KIMI_CODE_VERSION` absent from
  that `releases` object and cross-checks the lockfile's installed entry.
  `kimi-cli/package.json` and its lock both say `2.9.0`.

**Before a 2.9.1 bump (none of it done here):** re-read the TUI and KAP
feedback call sites at the 2.9.1 bundle, then add the reviewed version and
bundle hash to `reviewedBundles` and a `releases.2.9.1` entry to
`source-ref.json`. Update `KIMI_CODE_VERSION`, `KIMI_SOURCE_REF`,
`kimi-cli/package.json` and its lockfile together. Run the in-image
`verify-source-ref.mjs`, `npm test` and the real-CLI contract checks, including
the KAP probe. No Node-floor decision and no LunarDepth change is required for
this path — which is why it is recorded as the recommended next attempt.

**Before a 2.11.1 bump:** everything above, plus the shared Node base decision
with LunarDepth. All of it remains outstanding.

### opencode2 — **hold**: v2.7.0 is newer than the evaluated v2.6.7, still inside its window, and the removed controls are still removed

The pin stays at **v2.5.1** @ `d98c6c183c72d0f9aa66108721b2a27c04936df2`.

**v2.7.0 is not yet eligible.** `v2.7.0` `0bca64a044e2313bc4120aabb9b7eef995dcee1c`
was published 2026-12-29 08:51:22Z (release `created_at` 2026-12-29 06:59:19Z,
`prerelease: false`), so its 24-hour herd window closes **2026-12-30
08:51:22Z** — after this check at 06:06Z. Under the standing doctrine it cannot
be adopted yet regardless of its technical merits. v2.6.7
`e78283a2217c8c7501c5b45a4687ab1781f8e8c2` (published 2026-12-22 10:06:34Z)
remains the newest window-eligible release, and the WI#1292 hold on it stands.

**The registry moved twice.** `packages/schema/src/config/flag.ts` at v2.7.0
hashes to `721936173eac153e8fd1dc70db474700bc80890fc1d7f3ced62f790432654f0d`
(reviewed v2.5.1 text: `452b4276…`) and the registry is back to **22 keys** —
the same *count* as v2.5.1 but a different *set*:

- **Removed since v2.5.1 (six):** `compaction_jobs`, `env_secrets`,
  `identities`, `litellm`, `mcp_skills`, `opencode_api`.
- **Added since v2.5.1 (six):** `bifrost`, `portkey`, `session_asset`,
  `side_threads`, `sidebar_multi_select`, `tool_updates`.
- **Relative to v2.6.7:** `side_threads` and `tool_updates` are new;
  `codemode_shell_timeout`, `compaction_jobs`, `litellm_gateways`,
  `no_project`, `opencode_api` and `subagent_join` are gone. The v2.6.7
  replacement flag `litellm_gateways` did **not** survive to v2.7.0, so it must
  not be treated as a durable substitute for the removed `litellm`.

**The four controls WI#1292 flagged are all still removed at v2.7.0**, and two
more joined them. Zero `Flag.enabled("<key>")` read sites remain in
`packages/{cli,server,schema,core}/src` for `mcp_skills`, `identities`,
`litellm` or `env_secrets`.

**The bump fails closed before any policy decision is taken.** The
repository's own gate was run unmodified against a v2.7.0 checkout:

```
FATAL: packages/core/src/flag/resolve.ts differs from the reviewed v2.5.1 text —
the wrapper's OPENCODE_FLAGS pin is unverified for this source; re-read the flag
code and update this anchor in the same commit (checklist item 7). registry keys:
new: ['bifrost', 'portkey', 'session_asset', 'side_threads',
'sidebar_multi_select', 'tool_updates'], gone: ['compaction_jobs', 'env_secrets',
'identities', 'litellm', 'mcp_skills', 'opencode_api']
```

The same script run unmodified against a v2.5.1 checkout passes clean, so the
failure is source drift and not a broken harness. `compile_out_remote_tunnel.py`
stops at `check_flag_pin_anchor` on the first drifted digest, and
`exposure_policy_assert.py`'s `check_flag_registry` independently rejects any
wrapper negative that is not a reviewed registry key — so the wrapper pin line,
both `REVIEWED_FLAGS` copies (asserted identical) and `WRAPPER_CODE_DIGEST` must
be rewritten in the same commit.

**What still holds at v2.7.0**, checked against the candidate source so the next
attempt knows what does *not* need re-review:

- `packages/core/src/flag.ts` (`f1f55f45…`) is **byte-identical** to the
  reviewed v2.5.1 digest.
- `packages/core/src/flag/resolve.ts` **did** move:
  `f1ac353f…` → `9c960d9930e663721c10044a2c5836df8e874ca41ed0dfa3fae7eefeca63bd46`.
  The resolver now reads each `experimental.<key>` from the highest-priority
  document that sets *that key*, through a `latest(key)` helper, instead of
  taking one whole `experimental` block. `ConfigFlag.aliases` and the removed
  aliases export/fallback are still absent (0 occurrences in all three files).
- `packages/core/src/plugin/provider/opencode.ts` moved
  (`da506a29…` → `888cbc70…`), but the two-statement Console watch gate is
  unchanged: both `WATCH_GATE_LINES` are present and there is still exactly one
  gated and one total `syncWatches(` call.
- `WATCH_FILE_COUNTS` still measures `OpencodeWatches: 3`,
  `Flag.Overrides: 1` across the scanned
  `packages/{cli,server,schema,core}/src` tree — reproduced with the gate's own
  `scan_sources`, which reports the same counts at v2.5.1 and v2.7.0.
- The MCP-events compile-out still applies: exactly one `events: true,` in the
  scanned tree, the reviewed `MCP_CONNECT_BLOCK` occurs once in
  `packages/core/src/mcp/connection.ts`, and all four
  `MCP_CLIENT_EVENT_ANCHORS` occur exactly once in
  `packages/core/src/mcp/client.ts`. Run in isolation against v2.7.0 the stage
  reports `disabled MCP events in packages/core/src/mcp/connection.ts`.
- The OpenTunnel stub surface is unchanged: `packages/cli/src/services/remote-tunnel.ts`
  is present, importers still use exactly `RemoteTunnel.ensure`, `.hostname`
  and `.run` (nothing beyond `STUB_EXPORTS`), `@opentunnel/client` is still
  declared, and no file imports an `@opentunnel/*` specifier once stubbed.

**Fate of the six removed controls at v2.7.0** (source-read dispositions, not
image evidence):

| Flag | v2.5.1 gate | v2.7.0 source | Consequence for the lane |
|---|---|---|---|
| `mcp_skills` | `packages/core/src/mcp/index.ts:443` `Flag.enabled("mcp_skills")` | No read remains; `packages/core/src/mcp/index.ts:1057` and `:1218` pass `skills: true` unconditionally (the `mcp_apps` gate survives at `:451`). | The worker can no longer use the flag to exclude skills from configured MCP servers (`context7` and `exa` in `config/opencode2.json`). |
| `identities` | `packages/core/src/identity.ts:208,304` `flags.enabled("identities")` | No flag read remains in `packages/core/src/identity.ts`; the module still reads configured identities. | The worker loses its flag for disabling use of configured identities in request headers. No remote access to an unconfigured identity's token was demonstrated. |
| `litellm` | `packages/core/src/plugin/provider/litellm.ts:164` `if (!(yield* Flag.enabled("litellm"))) return` | No flag read remains in the plugin; the `/.well-known/litellm-cli-auth` browser flow remains (`:588`) and the v2.6.7 replacement `litellm_gateways` is itself gone. | The worker loses its flag for disabling LiteLLM sign-in, and no v2.7.0 flag replaces it. |
| `env_secrets` | Registry key at v2.5.1, pinned off by the wrapper | The experiment was **removed**: `packages/core/src/env-secret/sql.ts:6` is `@deprecated`/unused. | The surface is gone upstream, so the negative is now a no-op — but it still has to leave the wrapper pin, `REVIEWED_FLAGS` and `PINNED_OFF_FLAGS` together. |
| `opencode_api` | `packages/core/src/session/context.ts:184`, `packages/core/src/plugin/skill.ts:34` `Flag.enabled("opencode_api")` | No flag read remains; the gate became a **permission action** — `PermissionPolicy.isActionDenied(policy, "opencode_api")` in `packages/core/src/plugin/skill.ts:46`, with a deny pushed at `packages/core/src/plugin/plan.ts:36` and checks in `packages/core/src/codemode/{fetch,api}.ts`. | A managed-config `permissions` deny is a plausible replacement for the lost flag — **new since WI#1292** and worth evaluating. The lane's `config/opencode2.json` `permissions` array currently carries only three `shell` denies. |
| `compaction_jobs` | `packages/core/src/session/compaction.ts:519,966` `flags.enabled("compaction_jobs")` | The key is entirely absent from the scanned tree. | The feature is unconditional upstream; there is no flag left to pin off. |

**New flags at v2.7.0** (read sites in the scanned tree; UI-only flags have none):

| Flag | Read sites | Surface |
|---|---|---|
| `bifrost` | `packages/core/src/plugin/provider/bifrost.ts:97` | Provider/gateway connect surface — candidate for pinning off. |
| `portkey` | `packages/core/src/plugin/provider/portkey.ts:73` | Provider/gateway connect surface — candidate for pinning off. |
| `session_asset` | `packages/server/src/handlers/session.ts:62` | Server-side session asset index — persistence surface, candidate for pinning off. |
| `tool_updates` | `packages/core/src/session/model-request.ts:552`, `packages/core/src/model-resolver.ts:676` | Mid-conversation tool replacement; not an exposure surface. |
| `side_threads` | none | Session forking; no read site in the scanned tree. |
| `sidebar_multi_select` | none | Desktop/web sidebar UI; no read site in the scanned tree. |

**What a v2.7.0 bump would require** (none of it is done here):

1. Wait for the herd window to close at 2026-12-30 08:51:22Z, then re-run
   this source read — v2.7.1 or later may already be out.
2. Replace the still-live lost controls before updating the registry and digest
   checks: `mcp_skills` needs an MCP-skills compile-out or a managed-policy
   denial in the image; `identities` needs an identity-service compile-out or a
   config-layer denial; `litellm` needs the plugin compiled out or a provider
   deny; `opencode_api` is the one with a candidate replacement, since upstream
   moved it to a permission action that the lane's managed `permissions` array
   could deny. Updating `REVIEWED_FLAGS` alone would leave the wrapper
   referencing four unknown keys and the source digest check failing.
3. Re-review the six new flags and pin off any that is an instruction,
   credential, provider, relay or persistence surface — `session_asset`,
   `portkey` and `bifrost` at minimum.
4. Rewrite the wrapper pin line and re-review `WRAPPER_CODE_DIGEST`, both
   `REVIEWED_FLAGS` copies, the two assert fixtures, the
   `FLAG_FILE_DIGESTS` anchor for the drifted resolver and registry, and the
   tunnel-registry prose in the same commit.
5. Re-run `scripts/console_policy_eval.py` against a **built candidate image**
   (it needs the real binary and a loopback fake Console; it cannot run against
   a source checkout, and this item has no image).
6. Re-check `exposure_policy_assert.py --binary` / `--image-filesystem`,
   `scripts/runtime_smoke.py` and the SDK-surface gate against the candidate,
   since `@opencode/client` types move with the tag.

### opencode v1 — re-checked, left in place

`git ls-remote --tags` lists **v1.19.6** as the newest `v1.*` tag (published
2026-11-17 07:21:32Z) and the pin
`f4e363c8295fa90a03dddc451882fffe8fbce357` did not move. Per the standing
position (maintainer, 2026-11-01) the lane was neither retired nor reviewed
toward retirement, and nothing in `opencode4lunarwing/` changed.

### Applicable protected jobs for a future bump

No image changed in this item, so no job ran. Recorded so the next bump knows
which gates apply to which lane (from `.gitlab/ci/containers.yml` and
`.gitlab/ci/security.yml`, with the promotion `needs` enforced by
`.gitlab/scripts/validate_config.py`):

| Lane | Candidate | Scan | SSH probe | SSH negative control | Exposure verify |
|---|---|---|---|---|---|
| opencode2 | `worker-opencode2-candidate` | `worker-opencode2-scan` | `worker-opencode2-ssh-probe` | `worker-opencode2-ssh-negative-control` | `worker-opencode2-exposure-verify` + `worker-buildkit-parser-policy-guard` |
| kimi | `worker-kimi-candidate` | `worker-kimi-scan` | `worker-kimi-ssh-probe` | none — kimi is excluded from the socket (WI#1128) | none lane-specific; `worker-exposure-policy-guard` covers the shell lane |
| opencode v1 | `worker-opencode-candidate` | `worker-opencode-scan` | `worker-opencode-ssh-probe` | `worker-opencode-ssh-negative-control` | none lane-specific |

Image promotion and tenant operations stay separate: a bump must not run
`worker-*-promote` and a tenant build/upgrade in the same change.

### Scope of this assessment

- **All three lanes hold** — recorded as decisions, with the evidence needed to
  take them later. No pin, Dockerfile, wrapper, checker or lockfile moved.
- **Herd doctrine** — the opencode2 candidate read happened *inside* its window
  (v2.7.0 closes 2026-12-30 08:51:22Z); the kimi candidates were both read
  after theirs closed. No build, execution or adoption took place.
- **Workers must never self-expose (WI#357)** — the v2.5.1 controls remain in
  place; a future candidate must pass the full compile-out and image checks.
- **Kimi's in-image `npm test` gate** — no candidate image was built, so the
  gate was not run.

### Consequence for the acceptance criteria

Keep the existing pins. Kimi has two distinct paths: `2.9.1` needs only a
reviewed feedback-bundle entry and a `source-ref.json` entry (no Node-floor
decision, no LunarDepth coordination) and is the recommended next attempt;
`2.11.1` additionally needs the shared Node decision. OpenCode 2 needs
replacement controls for the removed flags — with `opencode_api` now a
permission action rather than a flag — plus dispositions for the six new flags,
and v2.7.0 is not window-eligible until 2026-12-30 08:51:22Z. v1 had no newer
release. No protected candidate, scan or exposure-verification job ran for this
assessment; any later bump still needs those results on master.

## WI#1312 implementation (2026-12-30)

[!3605](https://git.lunarwing.org/lunarwing/lunarwing2/-/merge_requests/3605)
covers Kimi Code 2.11.1 and the shared Node.js 24 runtime. WI#1312 remains open
for the OpenCode v2 upgrade and protected image verification. The source checks
below ran on 2026-12-30 18:00–18:35 UTC.

### Shared Node.js 24 runtime

| Lane | Was | Now |
|---|---|---|
| Kimi builder + runtime | `node:22.23.4-bookworm-slim@sha256:4b150b48…` | `node:24.24.0-bookworm-slim@sha256:57701ab7c5e907b8a28c043c4ae5dad66156fc2016bc05602f07d688cf2c0202` |
| LunarDepth builder + runtime | same `22.23.4` pin | same `24.24.0` pin |
| `CI_NODE_IMAGE` | same `22.23.4` pin | same `24.24.0` pin |
| `worker-lunardepth-exposure-verify` job image | same `22.23.4` pin | same `24.24.0` pin |
| mt-admin's independent verifier (`17-lunardepth.sh`) | same `22.23.4` pin | same `24.24.0` pin |

The digest is the OCI **index** digest returned by `registry-1.docker.io` for the
`24.24.0-bookworm-slim` tag on 2026-12-30 (amd64, arm64 and ppc64le children
present). `nodejs.org` lists `v24.24.0` as LTS Krypton, released 2026-12-07, so
it is well past the 24-hour window and satisfies Kimi 2.11.1's `>=24.15.0` floor
and LunarDepth's `^22.19 || >=24` toolchain range. The cross-checks in
`.gitlab/scripts/validate_config.py` (both Dockerfiles tied to `CI_NODE_IMAGE`,
plus the LunarDepth exposure-verify job image and the Node/pnpm drift literal)
still reject divergent pins, and `.gitlab/go/dockerfile-parse/lunardepth_test.go`
carries the new literal. `validate_config.py` passes; the Go parser suite passes;
LunarDepth's `exposure_policy_assert.py --source` passes and both its Python
policy suites pass (10 + 5 tests).

**LunarDepth's npm removal is unchanged but re-reasoned.** `node:22.23.4`
bundled npm 10.9.9, whose `node_modules/cross-spawn` was 7.0.6
(CVE-2026-137199); `node:24.24.0` bundles npm 11.21.3, which carries **no**
`cross-spawn` at all (checked against the published npm-11.21.3 tarball). The
`rm -rf …/npm …/npx` step and the `assert_cross_spawn_fixed.py` floor therefore
stay as defense in depth rather than as a CVE workaround.

### Kimi Code 2.9.0 → 2.11.1

| Field | Value |
|---|---|
| Version | `2.11.1`, published 2026-12-27T08:08:13Z |
| Source ref | `bb7aaadbc5bc666ec0753274acc8097ed8203462` |
| Tarball | `https://registry.npmjs.org/@moonshot-ai/kimi-code/-/kimi-code-2.11.1.tgz` |
| Integrity | `sha512-uNtYZ1jlPOm6cpFPFUdMmFKkkFys4Jdsv88tZWSzRl+oQq0ambL6p9woCEcxg5dM6+FVnUEPeGwFmigLCsPgZg==` |
| Engine | `node >=24.15.0` |
| Feedback bundle | `dist/main.mjs` sha256 `bbb02168aadb468d9021451514de22f756431fc29dbc7de024ce88b4679d4f16` |

The source ref agrees between the upstream tag
`@moonshot-ai/kimi-code@2.11.1` and the npm SLSA provenance statement
(`resolvedDependencies` `gitCommit`, built from `refs/heads/release/2026-12-27`).
The integrity value was recomputed from the downloaded tarball and matches the
committed lock; the committed lock is byte-identical to one `npm` generated from
the same manifest. `2.12.0` (published 2026-12-30T11:10:30Z, 6h50m old) is
inside its waiting period and was not adopted; the superseded `2.9.1` fallback is
skipped per the item.

**Feedback paths re-reviewed.** All four anchors (TUI `resolveTarget`, KAP route
registration, KAP capability, KAP gateway) are byte-identical to the 2.9.0
shapes and each occurs exactly once in the 2.11.1 bundle, so the reviewed entry
reuses them. Verified against the real patched bundle with the lane's own probe
shape (`kimi web --host 127.0.0.1 --port 0 --json`): `/api/v1/meta` capabilities
carry **no** `feedback` key, and `POST /feedback`, `PATCH /feedback/1`,
`POST /feedback/1/attachments`, `POST /feedback/1/attachments/session` and
`POST /feedback/session-archives` all return **404**. Feedback stays disabled and
unknown or tampered bundles still fail the build.

**Checks run.** Both in-image source checks pass (`verify-source-ref.mjs`, and
the negative controls: a mismatched commit, an unreviewed version and a tampered
bundle each fail). `validate_config.py` passes. `tsc` is clean.
`kimi_task_executor_test` 35 pass / 1 skip, `entrypoint_config_test` 24 pass,
guard words suite 38 pass, contract lane 1 pass / 4 skip on a host with no CLI.
Re-run by hand against the patched 2.11.1 bundle with the lane's seeded config:
stream-json mode engages, six `turn.step.retrying` events show the provider
layer was reached, no usage rejection and no `No model configured`; `--yolo`
alongside `--prompt` still fails naming `--yolo`; the MCP handshake still spawns
the `mcp.json` server with the parent env and completes
`initialize` → `tools/list`.

### Image verification and rollback

**Before promotion**, run `worker-kimi-candidate` and `worker-lunardepth-candidate`
on the integrated commit. For both images, require a matching clean rebuild
digest and passing scans, SSH probes and any applicable negative controls.
LunarDepth must also pass its split-role smoke test and the independent
`worker-lunardepth-exposure-verify` check. Record versions, verified digests and
job links in [WI#1307](https://git.lunarwing.org/lunarwing/lunarwing2/-/work_items/1307).
Record the promoted digests before any separate tenant operation.

**Image rollback.** Use deployment records to confirm the previous image digest
for each worker on the affected tenant before restoring it.
[WI#1311 note 38576](https://git.lunarwing.org/lunarwing/lunarwing2/-/work_items/1311#note_38576)
records these verified Node `22.23.4` **candidates** from pipeline `10845`;
that run did not promote or deploy them.

| Worker | Verified candidate digest |
|---|---|
| Kimi Code `2.9.0` | `sha256:1caf43f66590bef54dedbc175aa8699aef2134f879385be6485767bd0bfaa398` |
| LunarDepth | `sha256:2da18f71161a875cf3796636fea42b84da9f2214770a6a57c26c9c6a1ca2534e` |

**Source rollback.** Revert !3605 in full, including the Kimi executor,
entrypoint, guard and tests. Before rebuilding both images and repeating the
checks above, verify that these pins moved back together:

- `KIMI_CODE_VERSION=2.9.0` and `KIMI_SOURCE_REF=914549ff404ade6c8ff5d55ad23c8d9c4fbf3e58`
  in the Kimi Dockerfile and `.gitlab/scripts/build-worker-image.sh` (including
  `source_ref`). Check the matching `kimi-cli/` manifest, lock, `source-ref.json`
  and reviewed feedback bundle in `disable_kimi_feedback.ts`.
- The Node `22.23.4` digest in both stages of both Dockerfiles, `CI_NODE_IMAGE`,
  the `worker-lunardepth-exposure-verify` job and mt-admin's `17-lunardepth.sh`.
  Restore the matching `validate_config.py`, LunarDepth source policy and
  Python and Go test fixtures.

### OpenCode v2 shipped at v2.7.0 (WI#1312, 2026-12-31)

`v2.7.0` at `0bca64a044e2313bc4120aabb9b7eef995dcee1c` is window-eligible
(published 2026-12-29T08:51:22Z, checked 2026-12-30 18:30 UTC and again
2026-12-31 03:20 UTC; still the newest stable v2 tag). It replaces `v2.5.1` at
`d98c6c183` in the Dockerfile, in `.gitlab/scripts/build-worker-image.sh` and in
the reviewed registry, source digests and watch counts. This supersedes the
[2026-12-30 assessment that blocked the bump](https://git.lunarwing.org/lunarwing/lunarwing2/-/blob/490677abd35fd2688bc048fd44c21f2c8a8885b0/docs/ops/WORKER-CONTAINERS.md#L8152-8199).

Upstream removed the `env_secrets` experiment. Three other features remain but
lost the switches the worker used to disable them: MCP skills, configured
identities and LiteLLM sign-in. A wrapper negative for a flag that no longer
exists is a silent no-op, so each control was moved to a build-time compile-out
at its own decision point, restoring v2.5.1's flag-off behaviour.

| Registry key | v2.5.1 | v2.7.0 | Wrapper pinned it off | Control now |
|---|---|---|---|---|
| `mcp_skills` | flag | **removed** | yes | compiled out — both `skills: true` connection sites in `packages/core/src/mcp/index.ts` become `skills: false`, a saved listing restores no skills, and no `skills: true` may remain in the scanned tree |
| `identities` | flag | **removed** | yes | compiled out — `Identity.configured` resolves nothing, `Identity.referenced` finds no placeholder, the folded provider config and the remote-MCP `identityOf` carry no identity, the provider plugin records none, and `config/plugin/identity.ts` is replaced by a no-op plugin |
| `litellm` | flag | **removed** | yes | compiled out — `plugin/provider/litellm.ts` is replaced by a no-op plugin, so LiteLLM is not offered in /connect, no proxy sign-in is registered and no model list is loaded |
| `env_secrets` | flag | **removed** | yes | n/a — the experiment was removed upstream; `env-secret/sql.ts` is `@deprecated` and nothing reads it |
| `opencode_api` | flag | **removed** | no (not a wrapper negative) | v2.5.1 kept it a local-only flag, so a release build never reached the server's own API from a Code Mode script. It is a permission action now: denied for every task session and in `config/opencode2.json`, which also withholds the skill section that documents `opencode://` fetch |
| `compaction_jobs` | flag | **removed** | no | none — the checkpoint now always lists subagents and background jobs; no new channel, and the worker's subagent action stays denied |
| `portkey`, `bifrost` | — | **added** | **yes** (WI#1312) | pinned off: both offer a new provider sign-in and load the models a key allows, the same class as the LiteLLM sign-in the lane already refused |
| `session_asset` | — | **added** | **yes** (WI#1312) | pinned off: listing a session's assets starts following that session and syncing its index to SQLite |
| `tool_updates`, `side_threads`, `sidebar_multi_select` | — | **added** | no | release-channel default — in-place tool updates on supporting models, `/btw` threads and sidebar selection |

The wrapper pins twelve flags off:
`OPENCODE_FLAGS=-console_watches,-artifacts,-machines,-home_memory,-project_overlay,-browser_stream_tunnel,-codemode_agents,-portkey,-bifrost,-mcp_apps,-codemode_repl,-session_asset`.
`exposure_policy_assert.py` rejects negatives absent from the reviewed
v2.7.0 registry (22 keys). `compile_out_remote_tunnel.py` verifies the registry
against upstream. The parity test compares both copies.

**Session asset storage.** The handler reads the server's base configuration
(`packages/server/src/handlers/session.ts:61–65,624–632`). Normal bridge
dispatch does not list assets. When enabled, a listing starts a subscription
for that session and the indexer can insert, update and delete SQLite rows
(`packages/core/src/session/asset.ts:215–248,266–268,574–595`).
During the isolated candidate build, `scripts/session_asset_smoke.py` sets
`experimental.session_asset: true` and `experimental.all_flags: true` separately
in the disposable global `opencode.json`. For each case it reloads the server,
verifies the document at the base location via `/api/config`, then requires
`GET /api/experimental/session/:sessionID/asset` to return HTTP 503 with
`service: "session_asset"` before session lookup. A generic startup 503
cannot satisfy the asset check. Live tenant smoke checks leave the global
configuration alone.

The local entrypoint smoke passed both cases with the upstream v2.7.0
release binary in a private network namespace. With the earlier wrapper,
both requests reached session lookup and returned 404 for the synthetic ID.
The protected build must repeat the check with the patched worker binary.

**Per-key inheritance (checked on the candidate source, 2026-12-31).** In
v2.5.1 the resolver used one document's whole `experimental` block. In v2.7.0
`packages/core/src/flag/resolve.ts:45–49` looks up each key in the
highest-priority document that sets **that key**, so an unrelated project flag
no longer suppresses an inherited global one. The v2.7.0 resolver kept each
of the twelve pinned flags off in all 81 combinations of the individual key
and `all_flags` (absent, true or false in each of two documents). Adding
`-session_asset` left the other 21 registry keys unchanged in all 972 cases.
The wrapper replaces the inherited value, so an operator's own positive entry
cannot survive it either.

**Checked against the candidate.** The v2.7.0 flag registry and the three
flag-file digests match the reviewed anchors. The compile-out runs against the
real checkout and the patched `packages/core` typechecks clean
(`tsc -b tsconfig.json`, `noUnusedLocals` on). With the controls compiled out,
`Identity.configured` returns no identity, `Identity.referenced` finds no
placeholder, the folded provider config carries no identity, both plugin stubs
complete without touching their context, and no `skills: true` remains. The
`exposure_policy_assert.py`, `compile_out_remote_tunnel_test.py` (42 tests,
including seven new methods with parameterized cases), `console_policy_eval_test.py`,
`config_integrity_test.py`, `entrypoint_config_test.py`, `runtime_smoke_test.py`
and the lane's TypeScript suites pass, and the WI#369 `tsc --noEmit` gate and
`sdk_surface_assert.ts` pass against the pinned v2.7.0 client. The Console policy
paths were re-read at v2.7.0 (`config.ts:271–285,373–441`, `integration.ts:72–84`,
`opencode.ts:284–290,380`, `discovery.ts:40,107`) and the citations in the lane
checkers moved with the pin.

**Other v2.7.0 surfaces reviewed.** `opencode.session.create` and
`opencode.session.prompt` (new cross-session tools) and
`opencode.session.interrupt` (new permission action) are denied for every task
session. The direct `webfetch` tool is gone; HTTP fetch now lives inside Code
Mode's `fetch` and is still gated by the `webfetch` action the lane allows. Kong
and the generic gateway-discovery plugin are new provider paths without a flag;
they need a provider entry in config and egress to a host the tenant allowlist
must name, exactly like the unflagged gateway providers the lane already accepted
at v2.5.1, so they carry no compile-out. The `opencode api` CLI command is
unchanged and reaches only a server the wrapper already restricts to loopback.
The well-known remote-config path (`wellknown.ts:182`) is unchanged: it needs an
origin registered in worker state with a saved credential and egress, so its
boundary stays the tenant egress allowlist.

**Not yet done.** Protected CI on the integrated commit (candidate build, scan,
SSH probes, negative controls, exposure verification, and the new v2 image
digest) and the daemon-dispatch and SDK runtime checks against the built image
are separate records; no image is promoted and no tenant is changed by this
branch. Rebuild and digest-based rollback instructions for the v2 image go to
WI#1307 with the verified digests.

**Local candidate-binary attempt (2026-12-31, not a substitute for the above).**
A local build of the patched v2.7.0 tree was started to exercise the candidate
binary end to end and did not finish: this host has bun 1.4.2 while upstream
requires `bun@^1.4.4`, and after installing bun 1.4.4 the build's own
`bun add` step hit the host's `/tmp` disk quota. The behaviour checks above were
therefore run against the real v2.7.0 modules and the pinned generated client
instead: the patched `packages/core` typechecks, the compiled-out helpers return
no identity, no placeholder and no folded identity, both plugin stubs complete
without touching their context, no `skills: true` remains, and the lane's
TypeScript suites, the WI#369 `tsc --noEmit` gate and `sdk_surface_assert.ts`
pass against that client. The image build itself must still be exercised by the
protected pipeline.

OpenCode v1 was re-checked: `v1.19.6` at `f4e363c82` is still the newest stable
v1 tag, so that pin is retained unchanged.
