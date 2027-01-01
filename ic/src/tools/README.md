# Tool System

## Adding a New Tool

### Built-in Tools (Rust)

1. Create `src/tools/builtin/my_tool.rs`
2. Implement the `Tool` trait
3. Add `mod my_tool;` and `pub use` in `src/tools/builtin/mod.rs`
4. Register in `ToolRegistry::register_builtin_tools()` in `registry.rs`
5. Add tests

### WASM Tools (Recommended)

WASM tools are the preferred way to add new capabilities. They run in a sandboxed environment with explicit capabilities.

1. Create a new crate in `tools-src/<name>/`
2. Implement the WIT interface (`wit/tool.wit`)
3. Create `<name>.capabilities.json` declaring required permissions
4. Build with `cargo build --target wasm32-wasip2 --release`
5. Install with `lunarwing tool install path/to/tool.wasm`

See `tools-src/` for examples.

## Tool Architecture Principles

### Advisory runtime estimates (WI191)

Tool execution in chat, Engine V2, local jobs, routines, containers and scheduler
subtasks records completed-call elapsed time in the owning registry's bounded,
per-user EMA cache. Recording defaults to observation-only; opt in to approval
hints with `LUNARWING_TOOL_ESTIMATES=1`. After five valid samples an approval
description may include a typical runtime and confidence label. This is execution time, not approval
wait or a deadline. Failed/timed-out/canceled calls do not train the cache.
`Tool::estimated_duration` must describe a typical unadjusted runtime, **not** a
timeout; return `None` when unknown. Costs remain unknown unless reported by
the tool. Restart resets learned statistics; `LUNARWING_TOOL_ESTIMATES=0`
disables new recording/display. `LUNARWING_TOOL_ESTIMATES_CATEGORIES` gates
display per tool category while recording continues. `GET /api/estimates`
exposes the caller's learned models; registry-wide counts are available only
to the owner at `GET /api/estimates/counters`. Details and staged scope:
[runtime estimation](../estimation/README.md).

### Local `create_job` dispatch and retries (WI#1330)

Without a Docker sandbox, omit `mode` to request local execution, including
when named external workers are available. The local tool ceiling is 660
seconds, extended if a configured external worker requires a longer tool
timeout. Admission, saving the job, checking an uncertain write and starting
the worker share that budget, leaving one second for the acknowledgement.
The worker has its own execution deadline and can be stopped with `cancel_job`.

To retry a lost acknowledgement, supply a nonblank `dispatch_key` (up to 128
characters) on the first call and reuse it with the same title, description
and iteration budget. Replay is scoped to the owner and the current daemon
process. An interrupt while queued withdraws the request. Once a slot is
reserved, the scheduler finishes dispatch or releases it on failure or expiry.
If the scheduler was unavailable, the tool returns a `pending` record. For
a keyed submission, retry with the same key when the scheduler is available
to start that ID using its existing slot. Concurrent retries start at most
one worker.

If dispatch fails after saving a job, the scheduler releases its slot before
updating history. It makes up to three background attempts to cancel the
original pending row. A newer status is preserved. If storage stays unavailable
through all attempts, history can still show `pending` for a job that never ran.

A dispatch can also expire while the save is still in flight, so the first
guarded update can run before the insert commits and match no row (WI#1332).
That result is not final: each attempt re-reads the original job ID, and the
next attempt cancels a row that became visible in the meantime. Recovery stops
as soon as the row it finds is one the guard would refuse anyway — a newer
state, or a start or completion timestamp — so a replacement job that reused the
slot and the replay key is never touched. A row that never appears costs the
whole three-attempt budget and nothing more.

### Sandbox cancellation and deferred results (WI#1262, WI#1268)

`cancel_job`, `/cancel`, and the web cancel route share `JobCanceller` for
sandbox outcomes. Whichever path claims the container handle first owns the
terminal result: a worker completion is preserved with a conflict; a claimed
stop wins over a later callback. The sequencer performs one runtime stop,
synchronizes the owner context, and attempts one guarded terminal write with
status, success, and completion time. A failed preflight read, context
conflict, or persistence failure is not a successful-cancellation response.

Deferred and inline waiters honor a claimed stop even at their deadlines: they
report the cancellation rather than stale `InProgress`/`Stuck` state or a new
timeout failure. The deferred waiter may backfill the same guarded cancelled
row; an ordinary observation timeout without a claimed stop never writes a
terminal row. A callback whose handle disappeared after its owner lookup is
refused, so it cannot add a late status, event, or context transition. These
rules preserve owner checks and finalization refusal and do not change
unrelated scheduler or external-worker cancellation behavior.

When a worker or harness exits without `/complete`, the exit watcher allows
five seconds for an in-flight report. If the watcher claims the job, it saves
`failed`, `success=false`, the completion time and a short reason, including
the exit code when available. This also applies to `wait=false` jobs without
an event subscriber or workspace resolver. A late dispatch or restart update
cannot change that row back to `running` (WI#1270).

### Workload process isolation (WI#671, WI#679)

Direct tool and sandbox workloads use process groups on every Unix host and
systemd user transient services when a real `systemd-run --user --wait --pipe`
probe succeeds. A successful probe, configured isolation disable, a missing
user bus, or a missing `systemd-run` executable is cached as a final answer.
Timeouts and other transient probe errors use process-group isolation and retry
with exponential backoff: 30 seconds initially, doubling to a five-minute cap.
The first failure and each changed failure reason warn; an unchanged failure
does not warn on every retry. One slow first probe therefore does not disable
services for the daemon lifetime or cause a fixed-interval warning storm.

The probe runs on a blocking thread with a five-second wall-clock deadline and
kills and reaps its child on timeout. Its detached reader thread can outlive a
timed-out probe if a stuck user manager keeps the pipe's write end open; it
exits once every writer closes the pipe. Authenticated
`GET /api/gateway/status` reports `workload_isolation` as `"systemd-service"`,
a settled `"process-group"` fallback, `"process-group-retrying"` between and
during transient retries, `"probing"` during the first probe, or `"unprobed"`
before the first workload. Reading status neither starts nor waits for a probe.

### Container runtime PATH (WI#663)

Service-mode workloads receive only the variables their caller set; every other
variable of the user manager is unset, including its `PATH`. `PATH` is where
rootless Podman finds its helpers, and sbin is where Gentoo installs `pasta`,
so a run unit without those directories fails every command with "could not
find pasta, the network namespace can't be configured". `sandbox::runtime_path`
owns that single policy: it adds `/usr/local/sbin`, `/usr/sbin`, and `/sbin`
after the daemon's own `PATH` entries and is applied to every site that resolves
the runtime — the `which` lookup that selects it, the podman version and docker
rootless probes, the sandbox runner's run/status/output/detached spawns, and the
reaper's sweep. A runtime installed only under sbin is therefore selectable as
well as executable.

The module adds the sbin directories after the entries it inherits, on purpose:
a name the daemon already resolves must keep resolving to the same file. On a
host where `/usr/sbin` is a link to `/usr/bin`, sbin in front would put
`/usr/bin` ahead of `/usr/local/bin`. The tenant unit's own `PATH`
(`mt-admin-lib/07-units-systemd.sh`) keeps the bin directories first for the
same reason and lists sbin before the tenant-writable `~/.cargo/bin`, so on a
re-rendered unit every system directory precedes the tenant's own in the `PATH`
the runtime commands inherit. On OpenRC (`mt-admin-lib/08-units-openrc.sh`) the
rendered init script applies the same append-only rule to the `PATH` OpenRC
supplies at start: the missing sbin directories are appended, and directories
already named keep their place and are never repeated. That `PATH` is OpenRC's,
not the caller's: measured on OpenRC 0.62.6 (Alpine 3.22) and 0.63.3
(Gentoo 2.18), a service receives a fixed list beginning with OpenRC's own
entries that already carries `/usr/local/sbin`, `/usr/sbin` and `/sbin`. The
caller's `PATH` is dropped unless `rc_env_allow="PATH"` names it, and then lands
behind those entries; `/etc/profile.env` always supplies a `PATH` when the
caller's is gone, which is how a host-specific directory such as Gentoo's
`/opt/bin` reaches the service. The loop added nothing on both builds, so it is
a safeguard for an OpenRC that leaves a directory out, not something the
measured releases need. The systemd unit states the full list because a user
unit's inherited `PATH` is minimal.

**CRITICAL: Keep tool-specific logic out of the main agent codebase.**

The main agent provides generic infrastructure; tools are self-contained units that declare their requirements through capabilities files.

### Shell output completeness (WI#162)

The built-in `shell` result includes `output`, `exit_code`, `success`,
`sandboxed`, **`truncated`**, and **`warning`**. `success` describes the command's
exit status (`exit_code == 0`); it does **not** promise complete captured output.
When either stream or the combined display is clipped, `truncated` is `true`,
`warning` explains recovery, and `output` starts with `[output truncated]`.
The prefix remains visible in bounded tool-history previews. Complete captures
have `truncated: false` and `warning: null`.

Current capture limits are bytes, not characters:

- Sandbox-manager execution (including explicitly allowed `full_access`):
  32,768 bytes per stream, from a 65,536-byte budget split between stdout/stderr.
- Direct developer shell: 65,536 bytes per stream, then a 65,536-byte
  combined head/tail display limit. Display markers add a small amount of text.
- Exactly filling a stream's limit is not truncation; additional output is.

These are internal limits, not a `SANDBOX_MAX_OUTPUT_BYTES` environment setting.
For large file contents/base64 payloads, write to a file and use an input path
supported by the consuming tool, or collect verified bounded chunks. Never
forward marked output (including its marker) as a complete payload. Both direct
pipes continue draining after the capture limit, and pipe read errors fail the
invocation rather than reporting a complete capture.

For container execution, a file intended for later calls must be in an approved
persistent workspace (`workspace_write` permits writes there); the ephemeral
container's `/tmp` does not survive the command.

Sandboxed runs may also carry a read-only `/tenant-logs` (WI#287): the
daemon's own secret-scrubbed log, `daemon.log` plus the previous rotation
`daemon.log.1`. It is present only when `SANDBOX_TENANT_LOGS` is not `off` and
the runtime maps the sandbox user onto the daemon's uid (docker; podman 5+;
podman 4.3+ when the daemon uid is 1000); the tool description therefore says
"if /tenant-logs exists". At the default `info` it holds INFO and above, so
per-tool-call lines (DEBUG) need `SANDBOX_TENANT_LOGS=debug` plus a raised
runtime level.

Fresh-tenant acceptance steps: [WI#162 verification](../../../docs/ops/history/v2.1.2.0_GOAL33_WI162_SHELL_TRUNCATION.md).

### tool_list pagination and completeness (WI#245)

`tool_list` is paginated and self-limiting; it never relies on the safety
layer's byte truncation to bound its size (a clipped JSON prefix is
indistinguishable from a complete list — the "19 of 31 MCP servers" failure).

The result always includes:

- `extensions` — entries ordered by kind (`mcp_server`, `wasm_tool`,
  `wasm_channel`), then case-insensitive name, then original name as a
  tie-breaker (distinct names that differ only by case still get a stable
  total order). Ordering is deterministic, so the same offset always
  addresses the same entries.
- `count` / `total` — entries on this page vs. entries matching the filter.
- `offset` / `next_offset` — `next_offset` is `null` on the last page.
- `truncated` — `true` whenever more pages exist. Consumers must not infer
  absence from a single page.

Pagination parameters: `offset` (default 0), `limit` (1–100, default 50).
Keep `kind`/`include_available` identical across pages of one enumeration.
An `offset` past the end is a caller error, not an empty page.

Per entry, `tools` lists a window of exposed tool names — at most
`tools_limit` (1–100, default 25) starting at `tools_offset` (echoed as
`tools_offset` on the entry when nonzero). When a server exposes more tools
than the window carries — including when worst-case JSON escaping (control
characters serialize to six bytes each) makes fewer names fit — the entry
carries `tools_truncated: true`, `tools_total`, and `tools_next_offset`; a
follow-up call with that `tools_offset` retrieves the remaining names. No
tool name is unreachable.

Identifiers are never elided: `name` and every `tools[]` entry pass through
verbatim, so two long names sharing a prefix stay distinguishable and each
remains retrievable through its window. Descriptive and free-text fields
(`description`, `display_name`, `version`, `activation_error`, `transport`,
`url`, `command`) are bounded to 200 characters with an explicit `…` elision
marker. Each entry is kept under a 32 KiB serialized bound (the tool-name
window shrinks to enforce it), and the pretty-printed page — the exact string
the safety layer clips — is kept under a 60 KiB budget by dropping trailing
entries and re-deriving `count`/`next_offset`/`truncated`. A page can
therefore never claim completeness while silently clipped; if an upstream
value ever defeats the per-entry bound, the tool errors instead of returning
a clipped page.

Entries carry the MCP status/config fields the pre-pagination output
exposed: `enabled` (a deliberately disabled server is distinguishable from
an inactive or failing one), `placement` (`host` / `job_worker` /
`external_worker`), and when applicable `transport`, `url`, and `command`.
WASM entries omit placement/enabled (they are `None` for those kinds).

Identifier length is bounded at ingress, not by elision: an MCP `tools/list`
tool name longer than 256 characters is rejected when the response is
deserialized (failing that tools/list, like the existing byte/count/page
caps), and extension names are capped at 200 bytes at validation (they are
filename components as well as listing identifiers). The 200-byte cap is an
*install-time* bound only: names of any length were installable before it
existed, so operations that address an already-installed extension (activate,
deactivate, toggle, remove, upgrade, info, configure, update) accept
grandfathered longer names — traversal-shaped names (`/`, `\`, `..`, NUL)
stay rejected everywhere, and only new installs and renames are bounded. A
genuinely empty
result — fresh tenant, `kind` filter with no matches, or `offset == total`
— returns `{"extensions":[],"count":0}`, never an error; only a nonempty
page that cannot fit the byte budget errors.

`ExtensionManager::list()` (used by the web gateway and other internal
consumers) still returns full structs; only the agent-facing `tool_list`
output is bounded. The same pagination contract is the model for fixing
`mission_list` and `list_issues`, which share the truncation family.

### Stale WASM extension builds at startup (WI#1077)

WIT compatibility is deliberately decoupled from the runtime version. A
release can upgrade Wasmtime or ship channel/tool-side fixes without moving
`WIT_CHANNEL_VERSION`/`WIT_TOOL_VERSION`. When the WIT version still matches,
`check_wit_version_compat()` passes, `needs_upgrade` stays false, and nothing
forces an installed channel or tool to be rebuilt — so a tenant can keep
running a stale guest while the release's registry pins a newer one. That
gap made channel-side fixes ship silently inert on 2.2.3 tenants.

At startup the extension manager therefore compares each installed WASM
extension's capabilities `version` against the registry entry's `version`
for the same name and kind (`ExtensionManager::stale_extension_builds()`).
When the installed semver is strictly older, it emits one `warn!` per
extension naming both versions and a summarizing warning with the affected
names; the operator response is to reinstall the extension so the release
build replaces the stale guest. The check is advisory only: it does not
block startup, auto-upgrade, or change install state, so it runs as a
background task rather than on the boot path. A locally newer build is not
reported.

The audit reports its own coverage instead of treating an empty result as a
clean bill: `StaleBuildReport` carries `compared`, `unverifiable`,
`absent_from_registry` and `scan_failures` alongside the stale entries.

- A directory that cannot be scanned, or a capabilities file that cannot be
  read or parsed, emits its own `warn!` and is counted; it is never silently
  skipped.
- A missing or non-semver version is counted as unverifiable, because the
  audit cannot prove that build stale.
- An installed extension whose name the bundled registry does not pin is
  counted as absent, not flagged: it may be a custom/local build just as
  easily as an extension removed from this release, and no registry version
  exists to compare against. It is logged at `info!` per entry.
- Tools resolve through a `-tool` stem: tenant tooling installs
  `<name>-tool.wasm`, so the audit tries the exact on-disk stem first (some
  entries are pinned suffixed, e.g. `cavepony-tool`) and then the bare name
  with `-tool` stripped. The fallback applies to WASM tools only; channels are
  looked up by their exact stem.
- The summary line always states the counts, so "no stale builds" is
  distinguishable from "could not look".

The audit proves the build half of a stale-channel symptom only. A wrong
stored credential or a setup error is invisible to a version comparison and
is not reported here; the 2.2.3 WeeChat 401 evidence needed both a rebuild
and a corrected password/setup.

#### Build-identity source of truth

An installed extension's reported version is not derived from its `.wasm`
bytes: the install path copies the source capabilities sidecar
(`<source.dir>/<source.capabilities>` from the registry manifest) verbatim
next to the guest, and the audit reads it from there. A source capabilities
file whose `version` lags the registry pin therefore makes every rebuild
report the old identity, so `needs_upgrade` stays false and the audit warning
can never be cleared by reinstalling.

That is what the 2.2.3 tenant evidence showed: installed weechat declared
0.2.0 against a 0.2.20 pin, and all four channel sidecars in the tree still
carried their original 0.1.0/0.2.0 versions while every tool sidecar matched
its pin. The channel source versions were aligned to their registry pins
(darkirc 0.1.20, multica 0.1.26, weechat 0.2.21, xmpp 0.1.29), and
`ic/scripts/check-version-bumps.sh` now asserts the agreement for every
registry entry unconditionally. Aligning a sidecar to an unchanged pin is
exempt from the script's "bump the registry version" rule; a real source
change still requires a bump.

The registry's `wit_version` is the companion half of that pin.
`ExtensionManifest` models it, the gate asserts it against the source
capabilities sidecar for every entry (so a release cannot claim a contract
the sidecar does not declare), and it checks shipped declarations against
the current host even when the WIT files are unchanged. Shipped declarations
use stable numeric versions with the same major, the same minor for `0.x`,
and a version no newer than the host. Without that check a green pipeline could land a `0.x`
WIT bump and every channel and tool would then fail to start with
`WitVersionMismatch`, the same silent-inert/loud-brick swap one layer up.
Adding a missing `wit_version` to an unchanged pin counts as metadata
alignment, so it does not demand a release bump. Gotify and multica-bridge
were the last two bundled sidecars that omitted the key; both now declare
`0.3.0`.

### Tool-result images (multimodal tool output)

A tool can return validated images next to its text result
(`ToolOutput::with_images`, type `crate::tools::ToolImage`). Images never go
into `ToolOutput.result`, are never serialized (`#[serde(skip)]`) and print
only their type and size in `Debug`, so truncation, leak detection,
previews, transcripts and every persistence sink keep seeing text only.

- **Validation** (`tools/images.rs`): the type comes from magic bytes (PNG,
  JPEG, GIF, WebP), never from the declared MIME type, plus a cheap
  structural check (PNG IHDR/IEND and dimensions, JPEG end marker, GIF
  trailer, WebP RIFF size) so a truncated image cannot fail every later
  request. Per tool result: at most 4 images and 3,096,576 decoded bytes
  (about 2.95 MiB), both per image and in total. Both byte budgets derive
  from the 4 MiB JSON-RPC line cap (`mcp/transport.rs`) after reserving
  64 KiB for framing, content metadata and accompanying text, so accepted
  image payloads fit on stdio and unix MCP transports. HTTP MCP servers use
  the same limits even though their transport has no such line cap. The
  base64 length is checked before decoding.
- **MCP** (`mcp/client.rs`): results are read with the specification's
  field names (`isError`, `mimeType`, `structuredContent`); the legacy
  snake_case spellings are still accepted. `image` blocks become
  `ToolImage`s. Embedded text resources are included as text, resource
  links are listed by URI, and audio, binary resources, unknown block types
  and images over the limits are replaced by a note, so one unexpected
  block no longer fails the whole result. `isError: true` is a tool
  failure and never forwards images.
- **Delivery**: `execute_tool_with_safety_rich` returns text plus images.
  The v1 chat loop (`agent/tool_images.rs`) and Engine V2
  (`bridge/action_images.rs`, `lunarwing_engine::executor::action_images`)
  put a step's (batch's) images on one user-role message after that step's
  tool results, in call order and labelled with tool name and call id,
  because no backend the daemon talks to accepts images in a tool-role
  message. A step shows at most 8 images and 8 MiB (the rest get a note);
  only the newest 3 image-bearing steps, within 8 MiB, are resent within a
  turn or run. Nothing is persisted. Smart routing never classifies a
  request by this message and keeps image-bearing requests on the primary
  model.
- **Shared conversations** (group chats, rooms): tool-result images are
  never shown there (a note replaces them), because the model's
  description would reach everyone in the room.
- **Text-only paths** (`execute_tool_with_safety`: v1 approval resumes,
  jobs, routines, container and scheduler paths) add a note such as
  `[1 image returned by this tool not shown to the model: ...]`, so the
  model knows it is missing content.
- **Engine V2 approvals** are different: images of an action that ran after
  an approval, and images a step left before pausing for one, are discarded
  when the run resumes, with no note (the text result is unchanged; see
  `docs/architecture/ENGINE-V2.md`, "Tool-result images").
- **Switch**: `TOOL_RESULT_IMAGES=false` (or `0`/`off`) stops forwarding
  for models without vision; the note is added instead. Default: on.

### Memory and knowledge tools in shared conversations (WI#975, WI#1000, WI#1001, WI#1003, WI#1004)

`memory_read`, `memory_search`, `memory_tree`, and `memory_write` return `false`
from `allows_shared_conversation()`, and so does `attachment_store` (WI#1000:
the attachment store is channel-independent, so a room could otherwise list and
read the owner's DM attachments from every other channel). The v1 preflight and
Engine V2 effect adapter therefore refuse every such call in a group chat or
room before the tool resolves its user's workspace. This prevents tool reads
from bypassing the group-prompt document gates and prevents room-originated
writes from reaching files that later direct prompts load. Direct conversations
keep the complete memory-tool and attachment-store surface.

The seven `knowledge_*` tools take the same contract (WI#1001):
`knowledge_search`, `knowledge_get_topic`, `knowledge_submit_note`,
`knowledge_list_stale`, `knowledge_stats`, `knowledge_list_topics`, and
`knowledge_update_status` all return `false` from
`allows_shared_conversation()`. They resolve the same `WorkspaceResolver` and
serve the same workspace as the memory tools, and their `scope` defaults are
the hazard: reads default to `all` (private + herd) and writes default to
`private` (the owner's own scope). Without the gate a room turn could read the
owner's private study notes, overwrite or retire them through
`knowledge_submit_note`/`knowledge_update_status`, and plant content that a
later direct prompt loads as trusted.

This closes the herd scope to room turns as well as the private scope. That is
deliberate: the per-scope alternative (deny only `private`, keep `shared`
readable) cannot be expressed as an `allows_shared_conversation` override —
the hook is parameterless — and would need a shared-conversation flag on
`JobContext` threaded through every dispatcher and worker construction site,
where a single missed site would fail open. Direct conversations keep the full
knowledge-tool surface.

`message` is the outbound instance of the same boundary (WI#1003). It sends
caller-chosen content and file attachments to a caller-chosen channel target,
so it returns `false` from `allows_shared_conversation()`, and the v1 preflight
and Engine V2 effect adapter refuse it in a group chat or room before the
attachment roots are resolved. A room turn replies in place through the normal
channel response path; proactive cross-channel sends are an owner capability
(direct conversations and autonomous runs). The one indirect room path that
remained — a room turn creating a lightweight routine that later calls
`message` — is closed by WI#1010: the routine lifecycle tools are private-only
too (below).

The gate is not the whole fix, because a direct conversation or autonomous run
can be steered by injected content too. `MessageTool::base_dir` is
`LUNARWING_BASE_DIR`, which multi-tenant deployments set to the tenant state
directory, and that directory holds `config.toml` (gateway bearer token, LLM
API keys, external-worker `auth_token`s), `.env` (`SECRETS_MASTER_KEY`,
`DATABASE_URL`), the libSQL database and `pending-gates.json`. Attachments are
therefore accepted only from an allow-list of roots:

- `<base_dir>/workspace`
- `<base_dir>/projects`
- the daemon temp dir (`TMPDIR`; a managed tenant's private scratch dir)

Everything else directly in the state dir is refused by construction, so
`config.toml`, a `config.toml.*` rollback copy, `.env`, `*.db` and
`pending-gates.json` are all out without a name list. The check is
`path_utils::validate_attachment_path`, it canonicalizes the path first (so a
symlink in `workspace/` cannot point at state), and it is shared with the WASM
channel's `read_attachments`, which re-checks every path before reading bytes.
`message` forwards the canonical path it validated, so the channel re-reads the
same file instead of resolving the caller's relative string under `TMPDIR`.

The cost, accepted by the maintainer: an owner can no longer attach other
files directly in the base dir.

The job and routine query tools take the same contract for content **produced
by other turns** rather than stored documents (WI#1004). `job_events`,
`job_status`, `list_jobs` and `routine_history` return `false` from
`allows_shared_conversation()`. `job_events` returns the worker's
`tool_result` output text verbatim, `job_status` returns `partial_output`,
`fallback_deliverable` and `failure_reason`, and `routine_history` returns each
run's `result_summary`. `list_jobs` is metadata-shaped, but job titles quote
owner DM content. The job ownership checks separate users, not rooms, and a
room turn runs under the owner's `user_id`, so without the gate a
guest-steered turn reads "another user's job" that is in fact the owner's.
Direct conversations keep the complete job and routine query surface.

The routine lifecycle tools are private-only for the same reason, on the write
side (WI#1002, WI#1010). `routine_create`, `routine_list`, `routine_update` and
`routine_delete` return `false` from `allows_shared_conversation()`.
`routine_create` also returns `UnlessAutoApproved` from `requires_approval()`
for **every** invocation, not only `execution.mode == "full_job"`: the mode
defaults to `lightweight`, which runs tools autonomously on the routine
owner's `user_id` (`routine_engine.rs` builds the lightweight job context from
`routine.user_id`), with the autonomous allow-list in place of an approval
prompt. A room guest omitting `execution` could therefore plant a routine that
later runs `shell` — which is not on `AUTONOMOUS_TOOL_DENYLIST` — as the owner,
and choose the delivery target. The shared-conversation gate closes that path
outright; the delivery-target, webhook-trigger and `context_paths` validation
legs noted on WI#1010 remain defense-in-depth for direct-conversation turns.
Direct conversations keep the full routine lifecycle surface.

The gate is a census, not a hand-kept list: `src/tools/gate_census.rs`
registers the same tool families the daemon does — builtin, tool_info, dev,
image, vision, job, memory, knowledge, routine, secrets, extension, skill,
SSH, builder, sandboxed shell and message — classifies every registered tool
as gated (private only), approval-gated, or
ungated, and fails when an ungated tool has no entry in its
`SHARED_CONVERSATION_ALLOWLIST`. Each entry states what that tool can reach
and why a room may use it; after WI#1002 the allowlist is only `echo`,
`time`, `json` and `tool_info`, none of which touch owner state, so a newly
registered tool cannot inherit the permissive defaults unnoticed. The test
also carries the negative controls (`memory_read` must classify as gated,
`shell` as approval-gated), fails on a stale allowlist entry, and pins both
the family coverage and the registered-tool count so dropping a registration
entrypoint (the WI#1013 gap) fails instead of silently shrinking the census.
WI#1013 gated the secrets, extension and skill inspection tools
(`secret_list`, `tool_list`, `tool_search`, `tool_activate`,
`extension_info`, `skill_list`, `skill_search`). WI#1024 closed the runtime
lane: the census now also registers a representative WASM tool and MCP server,
so a regression in either wrapper's room gate fails the count assertion.
`WasmToolWrapper` is private-only unless its capabilities file declares
`"shared_conversation": true`, and an unknown capability key (a misspelled
room knob) is a load error. `McpToolWrapper` is private-only unless the
operator opted the server in with `--allow-shared-conversation`;
`--interactive-only` still wins.

Capability actions are not `Tool` impls and cannot appear in the census. The
Engine V2 `mission_*` verbs dispatch from `handle_mission_call` *before* the
registry gate stack, so WI#1002 put the room refusal in `gate_mission_call`
itself, before the permission read and the supervision pause: every verb —
including `mission_list` and `mission_history` — is refused in a shared
conversation, no approval prompt is raised, and no stored `always_allow` row
can grant it. `bridge::effect_adapter`'s
`mission_verbs_are_refused_in_shared_conversations` enumerates the advertised
`missions` action defs, so a new verb cannot skip the refusal. Direct
conversations keep the full mission surface.

The remaining host-reach tools take the same contract (WI#1002). `list_dir`
enumerates any directory the daemon can read and is registered with no base
dir; `http` is wired with the credential registry and secrets store, so a room
turn could drive the owner's injected credentials at allowlisted hosts (and,
with `ALLOW_PRIVATE_IPS`, the private network) and read the responses back;
`image_generate` spends the owner's image-API credits even though a room never
hands tool-result images to the engine. All three return `false` from
`allows_shared_conversation()`.

### Image tools: host-file reads and shared conversations (WI#1002, WI#1005)

`image_edit` and `image_analyze` (and, for consistency, every later file-read
tool that sends bytes off-host) return `false` from
`allows_shared_conversation()`. Both take a model-supplied path, read the
file, and send the bytes to the LLM provider; in a room that is an
exfiltration channel from any participant to the owner's filesystem, and the
provider's response (including error text) comes back to the room.

`image_generate` is private-only for a different reason (WI#1002): it reads no
host file, but a shared conversation never hands tool-result images to the
engine (the dispatcher replaces them with an omitted-images note), so the only
effect of a room call is spending the owner's image-API credits.

The gate is not the whole fix. Both tools are registered with
`Some(lunarwing_workspace_dir())` (`<base_dir>/workspace`) as their
`base_dir` (`app.rs`), and their reads go through
`path_utils::read_file_within_base`, which:

- refuses every path when `base_dir` is `None` — a tool built without a root
  fails closed instead of reading the host;
- rejects absolute paths outside the base, relative escapes, symlinks out of
  the base, null bytes and encoded traversal via `validate_path`;
- requires a regular file (no directories or devices) and enforces
  `MAX_IMAGE_SOURCE_BYTES` (20 MiB) on the opened handle, so a swap between
  the stat and the read cannot exceed the cap.

`<base_dir>/workspace` is deliberately narrower than the base dir itself:
`config.toml`, `.env`, the database and key material live beside it, not in
it. The path tests for the tools live in `image_edit.rs`, `image_analyze.rs`
and `path_utils.rs`, including the `base_dir = None` case with null-byte and
out-of-base negative controls.

Downloaded images reach these tools through `http`'s `save_to` (WI#1012).
`save_to` accepts absolute paths under `<base_dir>/workspace/downloads`
(`bootstrap::lunarwing_downloads_dir`, created on demand before the path is
validated, so a base directory reached through a symlink still accepts
downloads) as well as under the
daemon's temporary directory (`TMPDIR`, `/tmp` when unset). It returns the
resolved path as `saved_to`; for the download directory that value is already
inside the image tools' root, so it is passed unchanged as `image_path`. A
`save_to` path under `TMPDIR` stays accepted — existing prompts and the
`message` tool's attachment roots still name TMPDIR — but the image tools
refuse it. `save_to` containment matches the image tools': absolute and
relative escapes, symlink escapes, null bytes and encoded traversal are
refused, and the 50 MB `MAX_SAVE_TO_SIZE` cap applies.

### MCP servers that act on the user's desktop

`lunarwing mcp add` takes two operator safety flags (persisted in
`McpServerConfig`):

- `--interactive-only` (`interactive_only`): the server's tools never run
  in autonomous contexts (routines, background jobs, missions, Engine V2
  background threads) or in shared conversations.
  `McpToolWrapper::allows_autonomous_execution` and
  `Tool::allows_shared_conversation` return `false`; every autonomous path
  already checks the first, and the v1 preflight and the Engine V2 effect
  adapter refuse the second in shared conversations before approval is
  considered. `lunarwing mcp update --interactive-only true|false` changes
  the setting; updates and extension reinstalls that omit it keep the stored
  value, while `lunarwing mcp add` for an existing name replaces the whole
  entry, so repeat the flag there.
- `--require-approval <TOOL>` (repeatable, `always_require_approval`): the
  raw MCP tool must be approved on every call in interactive turns, even
  when the session auto-approves tools. Autonomous runs have nobody to
  approve, and their allow-list ignores the approval tier, so
  `McpToolWrapper::allows_autonomous_execution` returns `false` for a
  pinned tool: it never runs in routines, background jobs, missions or
  Engine V2 background threads. This also applies to the managed Study
  Notes writer, whose write tools are pinned.
- `--allow-shared-conversation` (`allow_shared_conversation`): explicit
  operator opt-in for group chats and rooms. Every server is private-only by
  default (WI#1024): a third-party server's silence is not consent, so
  `McpToolWrapper::allows_shared_conversation` returns `false` unless this is
  set, and `--interactive-only` still wins. The v1 preflight and the Engine V2
  effect adapter refuse the tool before execution. `lunarwing mcp update
  --allow-shared-conversation true|false` changes the setting; omission keeps
  the stored value.
- `--allow-always-approval <TOOL>` (repeatable, `allow_always_approval`):
  separate operator opt-in that lets a tool already pinned by
  `--require-approval` offer the explicit **Always** approval option.
  Without it a pin offers one-time approval only — that is what keeps the
  managed Study Notes writer at approval-on-every-call. The opt-in is
  keyed by raw tool name and has no effect unless the same name is pinned,
  so a pin added without the opt-in ignores an `always_allow` row written
  earlier. Once the opt-in is added, that row *is* honoured: it satisfies
  the `Always` tier the pin created, so the first call after opting in can
  run without a prompt. To force a fresh approval, delete the row first
  (`DELETE /api/settings/<key>`) or set it back to `ask_each_time`.

  Granting Always writes the ordinary per-user setting row under the
  tool's prefixed action name:
  `tool_permissions.<server>_<tool> = always_allow` (the `computer`
  server's `desktop_key` is `tool_permissions.computer_desktop_key`, not
  `tool_permissions.desktop_key`). That setting row is the record; it is
  explicit and persists across chat sessions and daemon restarts. Revoke
  it by deleting the row or setting it back to `ask_each_time`. Global
  `auto_approve_tools` still prompts for `Always`, and the autonomous and
  shared-conversation refusals above are unchanged.

`lunarwing mcp update` accepts the same approval flags and changes the stored
policy without a re-add. `--require-approval` and `--allow-always-approval`
replace their list when given (repeat the flag for each tool); pass the flag
with no values to clear that list. `--interactive-only` takes an explicit
`true` or `false` so it can also be lifted. Omitting a flag keeps the stored
value. Approval-policy changes are persisted immediately, but a running server
keeps its previous policy until LunarWing restarts or the server is toggled
off and on; `mcp update` says so when it detects a policy change. Opt-ins still
honour an existing `always_allow` row, so clear
`tool_permissions.<server>_<tool>` first for a forced fresh approval.

The Wayland computer-use connector in `projects/computer-use/` is the
intended user of all three; its README has the full registration commands.
Its recommended set opts in the keyboard tools and `desktop_click`, not the
pointer-drag/scroll pair: a click grant means the model can activate anything
under the pointer without a prompt, so it is worth revoking after a
supervised session, while drag and scroll stay one-time because they are
usually interior steps of a larger confirmed action. Each raw tool name is a
separate grant, so opting in one pointer tool does not widen another.

### What Goes in Tools (capabilities.json)

- API endpoints the tool needs (HTTP allowlist)
- Credentials required (secret names, injection locations)
- Rate limits and timeouts
- Auth setup instructions (see below)
- Workspace paths the tool can read
- Approval policy: `never` (default), `unless_auto_approved`, or `always`

`always` cannot be bypassed by global auto-approval. It also rejects user
`Always` grants unless tool explicitly opts in; built-in `ssh` is narrow
exception. WASM tools with SSH capability always use non-bypassable `always`,
regardless of declared policy.

`secret_delete` also uses non-bypassable `always` (WI#307): each deletion
requires approval, even with global/session auto-approve or an old persisted
grant. A persisted `always_allow` row for `secret_delete`, however created,
is ignored by every approval path. Generic settings writes/imports can still
create the row; this is an execution-time gate, not a settings-write lock.
Migration V28 removes legacy `tool_permissions.secret_delete = always_allow`
rows for all users in PostgreSQL and libSQL; disabled/ask rows are retained.
libSQL guards JSON extraction so malformed legacy TEXT values are retained
without aborting startup.
Downgrading does not restore deleted grants. Both `secret_list` and
`secret_delete` opt out of autonomous execution, in addition to the name
denylist. The shared autonomous catalog filters these opt-outs for routines;
Engine V2 checks them again at execution, including approval resumes.

### What Does NOT Go in Main Agent

- Service-specific auth flows (OAuth for Notion, GitHub, etc.)
- Service-specific CLI commands (`auth notion`, `auth github`)
- Service-specific configuration handling
- Hardcoded API URLs or token formats

### Tool Authentication

Tools declare their auth requirements in `<tool>.capabilities.json` under the `auth` section. Two methods are supported:

#### OAuth (Browser-based login)

For services that support OAuth, users just click through browser login:

```json
{
  "auth": {
    "secret_name": "notion_api_token",
    "display_name": "Notion",
    "oauth": {
      "authorization_url": "https://api.notion.com/v1/oauth/authorize",
      "token_url": "https://api.notion.com/v1/oauth/token",
      "client_id_env": "NOTION_OAUTH_CLIENT_ID",
      "client_secret_env": "NOTION_OAUTH_CLIENT_SECRET",
      "scopes": [],
      "use_pkce": false,
      "extra_params": { "owner": "user" }
    },
    "env_var": "NOTION_TOKEN"
  }
}
```

To enable OAuth for a tool:
1. Register a public OAuth app with the service (e.g., notion.so/my-integrations)
2. Configure redirect URIs: `http://localhost:9876/callback` through `http://localhost:9886/callback`
3. Set environment variables for client_id and client_secret

#### Manual Token Entry (Fallback)

For services without OAuth or when OAuth isn't configured:

```json
{
  "auth": {
    "secret_name": "openai_api_key",
    "display_name": "OpenAI",
    "instructions": "Get your API key from platform.openai.com/api-keys",
    "setup_url": "https://platform.openai.com/api-keys",
    "token_hint": "Starts with 'sk-'",
    "env_var": "OPENAI_API_KEY"
  }
}
```

#### Auth Flow Priority

When running `lunarwing tool auth <tool>`:

1. Check `env_var` - if set in environment, use it directly
2. Check `oauth` - if configured, open browser for OAuth flow
3. Fall back to `instructions` + manual token entry

The agent reads auth config from the tool's capabilities file and provides the appropriate flow. No service-specific code in the main agent.

### WASM Tools vs MCP Servers: When to Use Which

Both are first-class in the extension system (`lunarwing tool install` handles both), but they have different strengths.

**WASM Tools (LunarWing native)**

- Sandboxed: fuel metering, memory limits, no access except what's allowlisted
- Credentials injected by host runtime, tool code never sees the actual token
- Output scanned for secret leakage before returning to the LLM
- Auth (OAuth/manual) declared in `capabilities.json`, agent handles the flow
- Single binary, no process management, works offline
- Cost: must build yourself in Rust, no ecosystem, synchronous only

The credential-injection and error/response scrub contract for `http_request`
(placeholder substitution, `[REDACTED:…]` markers, encoded-body refusal) is
documented in
[`docs/reference/CREDENTIAL-REDACTION.md`](../../../docs/reference/CREDENTIAL-REDACTION.md).

**MCP Servers (Model Context Protocol)**

- Growing ecosystem of pre-built servers (GitHub, Notion, Postgres, etc.)
- Any language (TypeScript/Python most common)
- LunarWing transports: HTTP/HTTPS, stdio, Unix domain sockets, persistent WASM
  components, and dedicated/shared gateways
- The agent registry exposes MCP tools. MCP-over-WASM is a synchronous
  client-to-server actor; LunarWing does not expose unsolicited server events,
  server-to-client requests, resources, prompts, or subscriptions through it.
  WebSocket transport is not implemented
- Cost: host-local stdio is an external process with LunarWing service-account
  privileges; an opt-in per-server OS sandbox (below) can limit its filesystem,
  network, process, and resource reach, but raw credentials given to that
  process can still be read or leaked by it

#### Current MCP support

| Area | Current behavior |
|------|------------------|
| Install | `lunarwing mcp add`, conversational `tool_install`, and the authenticated web API accept validated HTTP, stdio, WASM, and gateway config; CLI/web also retain Unix support. Registry manifests retain their existing schema; the browser form currently exposes HTTP and stdio. Install persists config but does not activate it. |
| Activate/deactivate | `ExtensionManager` initializes clients through the internal closed built-in runtime registry, discovers tools, tracks exact ownership, and tears down runtime/session/process state. This registry is not a production plugin API. Desired `enabled` state persists. CLI toggle uses the authenticated LunarWing web gateway when available and accepts `--offline` for persisted-only behavior. |
| Update | CLI `lunarwing mcp update` changes persisted config only and preserves existing WASM/gateway runtime-specific fields. Conversational and authenticated API updates attempt to restart an active server. Browser MCP panel has no update editor. |
| Remove | Web and conversational removal use `ExtensionManager`. CLI removal uses the authenticated LunarWing web gateway by default. Persisted removal happens before active cleanup; `--offline` is explicit persisted-only cleanup. |
| Diagnostics | `lunarwing doctor` validates config and reports transport, enabled state, stdio command availability, WASM component canonicality/availability, and sandbox policy enforceability. |
| Host sandboxing | Stdio supports an opt-in OS policy. MCP-over-WASM exposes no WASI or host imports and bounds artifact/message sizes, memory, replenished fuel, and epoch deadlines. |
| Protocol surface | Client capabilities are empty; inbound envelopes are strictly classified; negotiation accepts exactly `2024-11-05`; `tools/list` pagination is bounded. Negotiated `tools.listChanged` signals trigger generation-safe atomic wrapper refresh through streams and persistent HTTP GET/SSE, including gateways. Later-revision annotations deserialize canonically but remain untrusted hints, not `2024-11-05` claims. LunarWing exposes tools only. WebSocket transport is not implemented. |
| Runtime placement | Host-local process, in-daemon WASM actor, remote HTTP, Unix, external dedicated/shared gateway, and core Docker job-worker placement are implemented. A bundled gateway control-plane service is not implemented. |
| Reliability | Explicit lifecycle cleanup and whole-runtime stdio/WASM crash recovery are implemented. WASM traps stop and discard the actor before manager reconstruction; per-message deadlines and shutdown bounds are enforced. General configurable startup/request timeouts remain open. |

Non-blank `initialize.instructions` are appended once per server under an explicit untrusted-server-data, tool-usage-guidance-only label. This keeps server-level guidance on the existing model-facing tool-description paths without repeating it in every tool definition. Missing or blank instructions leave descriptions unchanged. The propagated text counts toward the discovery and worker-descriptor byte budgets, including on cached discovery and tools-list refreshes.

Discovery attaches the copy to the server's lexicographically first tool. Every model-facing tool set a context actually sends is then passed through `ToolRegistry::attach_server_instructions`, which moves the text to the lexicographically first tool of that server that survived the context's filters and skips a list that already carries it — so the model still sees exactly one copy when a filter drops the discovery carrier:

- interactive chat turns, after skill attenuation (`ic/src/agent/dispatcher.rs`);
- routines and other autonomous runs, after the `autonomous_allowed_tool_names` filter (`ic/src/agent/routine_engine.rs`) — the case a `--require-approval` pinned carrier creates;
- embedded and container job workers (`ic/src/worker/job.rs`, `ic/src/worker/container.rs`);
- the code-builder tool set is a fixed built-in list, so no MCP tool is exposed there.

Engine V2 does not re-select tools per thread type: `registered_action_defs` publishes every registry tool as a `Stateful` action, so `LeasePlanner` grants MCP actions in foreground, research and mission threads alike and the discovery carrier survives in `available_actions`. A `--require-approval` pin there is an execution-time `LeaseDenied` in autonomous threads, not a list-time removal, so the instructions stay visible.

External worker grants carry no MCP descriptions: `tool_allowlist` entries are filtered by the phase-1 proxy capability set (`PROXY_TOOL_ALLOWLIST` in `ic/src/orchestrator/external_worker.rs`), which contains only built-in `memory_*`, `knowledge_*` and `gitlab_tool` names, so no MCP tool is reachable through the proxied catalog. MCP tools a worker container discovers for itself go through its own registry, covered by the worker attach calls above.

#### MCP-over-WASM servers

An MCP component exports `lunarwing:mcp/server@0.1.0` from
`wit/mcp-server.wit`. LunarWing keeps one component instance for the active
server and sends complete JSON-RPC envelopes to its `handle` export. The
component receives no inherited environment, filesystem, network, standard
streams, or credentials. Its synchronous ABI carries client requests and notifications
only; no server event/outbox exists.

The component path must be absolute and its final entry cannot be a symlink.
Activation uses one bounded file handle and requires a regular file no larger than
64 MiB. Defaults are 64 MiB memory,
500 million fuel per message, a 60-second message deadline, and 4 MiB request
and response envelopes:

```bash
lunarwing mcp add portable --transport wasm \
  --component /opt/lunarwing/mcp/portable.wasm \
  --wasm-memory-mb 96 \
  --wasm-fuel 500000000 \
  --wasm-timeout-seconds 30
```

Committed source WAT coverage validates initialize/initialized envelopes, persistent
actor state, paginated discovery, calls, memory and fuel enforcement, timeout, terminal
traps, and manager replacement of registry-resolved wrappers.

The authenticated web install API accepts equivalent `component`, `memory_mb`,
`fuel`, and `timeout_seconds` fields. A guest-reported MCP error preserves the
actor; a Wasmtime trap discards it, removes dead wrappers, and triggers bounded
manager recovery from current persisted intent. Use the
native invocation-scoped WASM tool ABI instead when an extension only needs one
narrow tool.

#### Dedicated and shared MCP gateways

Gateway placement expects a separately deployed Streamable HTTP MCP gateway.
Dedicated mode maps one endpoint to one server:

```bash
lunarwing mcp add hosted-tools https://gateway.example.com/mcp \
  --transport gateway --gateway-mode dedicated
```

Shared mode requires a route selected by the gateway:

```bash
lunarwing mcp add project-tools https://gateway.example.com/mcp \
  --transport gateway --gateway-mode shared \
  --gateway-route project-tools
```

LunarWing owns `X-LunarWing-MCP-Gateway-Mode` and
`X-LunarWing-MCP-Route`; configured headers cannot override them. OAuth,
custom authorization headers, Streamable HTTP session IDs, retries, and session
termination otherwise follow direct HTTP behavior. LunarWing supplies this
routing contract but does not bundle the gateway service or its cross-daemon HA,
tenant policy, and credential store.

#### Host-local stdio MCP servers

LunarWing can persist and launch an MCP server as a host-local child process. The
command and each argument are stored separately and executed without a shell.

```bash
lunarwing mcp add local-files \
  --transport stdio \
  --command local-files-mcp \
  --arg /srv/data \
  --env LOG_LEVEL=warn \
  --secret-env API_TOKEN=local_files_token
```

The same structured fields are available in the web MCP settings form and the
conversational `tool_install` tool:

```json
{
  "name": "local-files",
  "kind": "mcp_server",
  "transport": "stdio",
  "command": "local-files-mcp",
  "args": ["/srv/data"],
  "env": {"LOG_LEVEL": "warn"},
  "env_secrets": {"API_TOKEN": "local_files_token"}
}
```

Installation persists configuration only. Activation starts the child process,
negotiates MCP, and registers its tools. Treat the executable as installed code:
stdio servers run unsandboxed unless a per-server sandbox policy is configured
(see "Host sandboxing for stdio MCP servers" below). Values in `env` are plain configuration.
`env_secrets` maps environment variable names to owner-scoped LunarWing secret
names. Only names are persisted; values are decrypted at activation, zeroized from
resolver-owned memory after spawn, and exposed to the child process. No resolved
value is retained as restart configuration. Missing or wrong-owner secrets fail
activation without starting the server. Conversational installs containing secret
references and all conversational MCP updates require explicit approval.

Managed stdio children do not inherit LunarWing's full service environment. They
receive a small compatibility allowlist (`PATH`, home/user, locale, temporary and
XDG paths, TLS certificate paths) plus explicitly configured `env` and
`env_secrets`. Add other required non-secret variables explicitly. Raw secret
values remain visible to the trusted child and potentially to other processes with
the same OS privileges; use WASM tools when host-side credential injection is
required. When `env_secrets` is non-empty, LunarWing suppresses raw MCP child
stderr content to avoid copying an accidentally printed secret into daemon logs.
For servers without injected credentials the stdio transport retains the last
2 KiB of child stderr; a failed request — including activation's `initialize` —
carries those lines in the returned error and logs them at WARN, so a child that
dies at startup reports its own fatal line instead of only `closed connection`.

If an active managed stdio child exits or an MCP-over-WASM actor traps,
`ExtensionManager` removes its dead wrappers, re-reads the owner's enabled config,
starts and initializes a fresh client, rediscovers tools, and atomically registers the
replacement wrappers. Stdio secret references resolve again. Each server recovers in
its own cancellable task. Five unstable
restart attempts use jittered exponential backoff; 30 healthy seconds reset the
attempt window. Further failure opens a visible circuit and requires explicit
activation instead of restart-storming. Disable, update, remove, and application
shutdown cancel and serialize with recovery so they cannot resurrect the old runtime.
Daemon shutdown drains every active MCP client/actor and managed child. Recovery and
runtime cleanup have internal deadlines. This supervision does not install
missing commands or packages; initial activation still fails explicitly when the
configured executable or required secret is unavailable.

MCP servers can be deactivated without uninstalling them. Deactivation unloads
only that server's registered tools, closes its transport and session, stops a
managed stdio child, and persists `enabled = false`; configuration and credentials
remain available for later reactivation. Use `tool_deactivate`, the web MCP panel,
or the CLI against a running gateway:

```bash
lunarwing mcp toggle local-files --disable
lunarwing mcp toggle local-files --enable
```

The CLI uses the configured gateway and bearer token for a live transition. If the
gateway or token is unavailable, it reports the fallback and saves the state for
the next startup. Pass `--offline` to request that behavior explicitly. A custom
`--url` also requires an explicit `--token`, so a stored gateway credential is
never forwarded to an overridden origin.

Removal also uses the authenticated gateway by default so `ExtensionManager` can
stop the transport, unregister owned tools, and delete persisted configuration as
one lifecycle operation:

```bash
lunarwing mcp remove local-files
```

Removal does not fall back to offline deletion if the gateway cannot be reached.
Because a connection can fail after request delivery, inspect status before retrying.
After stopping LunarWing, `lunarwing mcp remove local-files --offline` performs an
explicit persisted-only removal. As with toggle, custom `--url` requires explicit
`--token`.

#### Host sandboxing for stdio MCP servers

A host-local stdio server can carry an opt-in OS sandbox policy, persisted on
the server configuration and enforced on every spawn — startup, manual
activation, and crash recovery share one factory path, so the policy is always
re-applied. A policy that cannot be honored fails activation before any process
starts; a configured policy never silently runs unsandboxed.

```bash
lunarwing mcp add local-files \
  --transport stdio --command local-files-mcp \
  --sandbox --sandbox-max-memory-mb 512 \
  --sandbox-read-only-root --sandbox-writable-path /var/lib/local-files
```

`--sandbox` enables the baseline: the child leads its own process group (so
shutdown kills the whole group, including grandchildren), `no_new_privileges`
blocks setuid and file-capability escalation, and a seccomp filter denies the
`ptrace`, `process_vm_readv`, and `process_vm_writev` syscalls. Granular flags
used without `--sandbox` apply only themselves: resource caps
(`--sandbox-max-memory-mb`, `--sandbox-max-cpu-seconds`, `--sandbox-max-fds`,
`--sandbox-max-processes`, `--sandbox-max-file-size-mb`). Core dumps are
disabled whenever a policy is present unless `--sandbox-allow-core-dumps` is
given.

Two stronger isolations are available on Linux:

- `--sandbox-read-only-root` uses Landlock (kernel >= 5.13) to make the entire
  filesystem read/execute-only except `--sandbox-writable-path` directories.
- `--sandbox-network-isolated` moves the child into a fresh user and network
  namespace whose only interface is a down loopback, removing all network
  access. It needs unprivileged user namespaces (`unshare -Urn true` succeeds).

Limits above the daemon's own hard ulimits are rejected at activation instead of
being silently clamped. `mcp list --verbose` shows the policy and `lunarwing
doctor` warns when a configured policy cannot be honored on this host.
`mcp update` retains the policy for stdio servers and drops it on a transport
switch; web and conversational updates reset it, like provenance.

Scope notes: resource limits, process-group isolation, and core-dump control
work on any unix; the remaining options are Linux-only and fail closed
elsewhere. The seccomp filter blocks the memory-inspection syscalls but cannot
filter same-UID `/proc/<pid>/mem` reads, which the kernel authorizes by
credential checks rather than syscalls — treat raw secrets handed to a child as
visible to the daemon account regardless. The sandbox does not virtualize
devices and does not replace package provenance: provenance answers what code
runs, sandboxing answers what it can damage.

#### Automatic npm/pip installation, provenance, and sandboxing

Automatic npm/pip MCP installation is **not implemented**. LunarWing runs the
configured stdio command directly and assumes an operator already installed it.
The MCP registry records command, arguments, and environment configuration; it
does not download, sign, upgrade, or roll back Node/Python packages.

Package provenance **is implemented** for host-local stdio and WASM servers as an
operator-driven pinning flow:

```bash
lunarwing mcp pin local-files \
  --package @example/local-files-mcp --ecosystem npm \
  --version 1.4.0 --publisher example
lunarwing mcp list --verbose     # shows trust state and digest
lunarwing mcp revoke local-files # block activation + disable
lunarwing mcp unpin local-files  # back to unverified legacy behavior
```

`mcp pin` resolves the configured command (explicit path or `PATH` search) or WASM
component, records its SHA-256 digest plus the optional package
identity (canonical id, ecosystem, immutable version, source, publisher), and
marks the server `pinned`. Every later activation — startup, manual activation,
and crash recovery alike — verifies the selected artifact and **fails closed** on
mismatch, so silently replaced or upgraded code cannot start
until the operator re-pins. `mcp revoke` records `revoked` trust (blocking
activation for any transport) and disables the server; a revoked server stays
blocked until it is re-pinned or unpinned. Servers without a provenance record
keep the legacy unverified behavior. `mcp update` retains the matching record for
stdio and WASM servers; switching runtime types drops the digest. Web and conversational update
requests do not carry provenance and reset the record — re-pin after using
them.

Atomic stdio pinning is Linux-only and accepts native executables up to 128 MiB, enforced
by metadata precheck and streaming limit. Activation executes the same verified sealed
bytes through `memfd` plus `execveat`; stored resolved path is informational only.
Shebang scripts are rejected because authenticating script bytes alone does not
authenticate their interpreter or dependency closure. Use a pinned native
launcher that owns those dependencies, or leave the script command unpinned. Pinning
on non-Linux fails before persistence; unpinned legacy stdio remains available.

What this does not yet cover: publisher signatures and trusted signing keys,
locked dependency graphs, upgrade diffs, marketplace trust roots, and
compromised-publisher revocation distribution.

Safe automatic installation would improve usability: one-command installs, exact
version selection, reproducible tenants, and managed upgrades/rollback. It also
creates a package-supply-chain execution path. npm/pip packages and dependencies can
run install/build hooks; package names can be typosquatted; publishers or registry
entries can be compromised; and unpinned dependency resolution can drift between
tenants.

Before automatic installation, package provenance must cover:

- Canonical package identity, source registry, and immutable version.
- Artifact digest, publisher signature, and trusted signing key.
- Locked dependency graph or equivalent reproducible package bundle.
- Publisher/package trust state, revocation, and compromised-version handling.
- Requested capabilities and placement, with upgrade diffs before grants expand.
- Transactional install, health check, rollback, and auditable install history.

Provenance answers **what code is this and who supplied it**. It does not prove code
is safe. Installation and runtime still need containment: non-root execution,
isolated writable paths, controlled network egress, bounded CPU/memory/processes,
no implicit host devices or daemon credentials, and reliable teardown. The opt-in
host sandbox above covers the resource, filesystem, network, and process subsets
for stdio servers; device isolation and mandatory default sandbox profiles remain
open. Sandboxing
answers **what can this code damage if it is malicious or compromised**. Neither
control replaces the other.

Automatic install is optional, not required for MCP support. Operators can keep
using manually installed pinned commands, verified extension bundles, or prebuilt
worker images. Preinstalled or verified packages are the safer prerequisite for a
worker-local prototype; arbitrary network package installation during a job should
not be the default.

#### Worker-local MCP

Core Docker job workers support explicit `job_worker` placement for stdio MCP
servers. Existing configs remain `host` by default. Configure a preinstalled command:

```bash
lunarwing mcp add project-tools \
  --transport stdio --placement job-worker \
  --command project-tools-mcp \
  --arg /workspace \
  --secret-env API_TOKEN=project_tools_token
```

Activation marks this server eligible for future core Docker jobs; it does not
start a host process. `create_job` grants none by default. Pass exact enabled
worker server names through `mcp_servers`, for example
`{"mcp_servers":["project-tools"]}`. Each job snapshots only that ordered
selection for its owner. Duplicate, missing, disabled, host-placed, or
circuit-open selections fail closed. The snapshot is immutable for that job,
requires a mounted `/workspace`, and is limited to eight servers and 32 secret
grants. Persistent external workers do not receive this placement.

Restart metadata persists selected server names, not secret values or mutable
server descriptors. Restart reloads owner configuration and re-resolves those
same names; removed, disabled, or moved servers reject restart with a conflict
instead of silently broadening or dropping capability. Legacy jobs stored before
explicit selection restart with no worker MCP access.

Only stdio is accepted. Command and arguments execute without a shell, and the
command must already exist in the worker image. Pinned provenance is checked against
the executable visible inside that image before spawn. Automatic npm/pip installation
does not occur. Host-only OAuth, request headers, Unix/WASM/gateway transports, and
host sandbox policy are rejected for worker placement.

Secret names are removed from the descriptor and retained as separate job-scoped
grants. The worker fetches values through a dedicated job-token-authenticated route;
descriptor and value coverage must match exactly. MCP credentials do not enter the
normal worker shell environment, but the MCP child receives its explicit values and
can read or leak them. Resolved values are retained as `SecretString` in trusted
worker memory for the job lifetime so post-start restart supervision can re-spawn a
crashed child without re-fetching grants; they are zeroized when the runtime drops
at job end.

Worker startup initializes every client and discovers every tool before atomically
registering wrappers in the per-job registry. Paginated discovery is bounded across
all pages. Any startup error, tool-name conflict,
approval requirement, autonomous-execution denial, or partial failure rejects the
whole MCP snapshot and cleans up started runtimes. Stdio JSON-RPC frames are capped
at 4 MiB; the full job snapshot may expose at most 256 tools and 2 MiB of serialized
tool descriptors. Older worker images receive
`--require-worker-mcp` and fail rather than silently ignoring requested placement.

MCP children receive a scrubbed environment without the worker bearer token. On
Linux, the trusted worker parent marks itself non-dumpable before any untrusted child
starts. Worker MCP activation additionally requires Yama
`kernel.yama.ptrace_scope >= 1`, blocking same-UID sibling MCP and shell processes
from reading each other's environments or memory after `execve`. Failure to install
parent protection or verify sibling isolation prevents worker startup.

After activation, one supervisor task per server watches its managed stdio
child. An unexpected exit, closed stdio, or missing runtime restarts the server
from the job's immutable snapshot: the dead runtime is cleaned up with bounded
waits, a fresh client is initialized, tools are rediscovered and revalidated
against the same autonomous-execution and aggregate limits, and replacement
wrappers are atomically swapped into the registry. Old wrappers remain registered
until replacement is ready, so calls during recovery fail against the dead client
rather than exposing a partial registry. Discovery captures exact notification generation,
so a concurrent `tools.listChanged` remains pending instead of being lost. Five unstable
restart attempts use jittered exponential backoff (1s base, 30s cap); 30 healthy seconds reset the attempt
window. Further failure persists terminal circuit state, removes dead wrappers, and
stops supervision for that server. Supervision never reloads owner configuration or re-fetches grants; the
job snapshot stays immutable.

Before job completion, the worker cancels supervision first so a restart cannot
resurrect a runtime mid-teardown, then unregisters exact wrappers, closes
clients and sessions, and stops child processes with bounded waits. Cleanup
failure makes the job fail. Job/container termination provides the final
cleanup boundary.

Benefits:

- Direct access to that job's `/workspace` and installed language toolchains.
- Isolation of arbitrary server code from the LunarWing daemon and host filesystem.
- Job-scoped files, credentials, package versions, limits, and teardown.
- Safe coexistence of jobs requiring conflicting dependencies or server versions.
- MCP child failures remain isolated from the host daemon and can be reported
  separately from worker failure.
- Strong fit for repository inspection, code generation, testing, and project-local
  native tools.

Worker-local MCP is useful when a server must operate on the current project, needs
native dependencies, or should not be trusted with LunarWing service-account host
privileges.
It is unnecessary for a trusted operator-installed host process, an existing hosted
HTTP MCP endpoint, or a durable heavyweight service better placed in a dedicated
worker or gateway.

Costs include per-job startup, image/package availability, descriptor and grant
delivery, credential exposure inside the MCP child, and resolved secret values
retained in worker memory for the job lifetime to support restart supervision.
Worker isolation limits blast radius but does not remove package
provenance needs. Add automatic package installation only after provenance,
capability review, sandbox, audit, revocation, upgrade, and rollback contracts exist.

#### LunarWing Study Notes

> **v2.0.6.0+:** the native `knowledge_*` built-in tools
> (`knowledge_search`, `knowledge_get_topic`, `knowledge_list_topics`,
> `knowledge_submit_note`, `knowledge_update_status`, `knowledge_list_stale`,
> `knowledge_stats` — see
> `src/workspace/README.md` § Study-Notes Knowledge Store) are the primary
> study-notes path and need no external server. The bundled `study-notes`
> skill (v3) uses them directly. The external lw2studymcp setup below remains
> for backward compatibility with existing deployments. As of v2.0.8.0 the
> native tool surface and metadata model (per-note `stale_after_days`,
> `status_reason`, `min_confidence`, every-listed-tag matching) match the
> canonical lw2studymcp store.

LunarWing can seed the shared [lw2studymcp](https://git.lunarwing.org/cmc/lw2studymcp)
checkout as a managed stdio server. Read-only mode is default. Clone it at an
absolute, stable path, verify its database, then set `LW2STUDYMCP_HOME`:

```bash
git clone https://git.lunarwing.org/cmc/lw2studymcp.git /srv/lunarwing/lw2studymcp
python3 /srv/lunarwing/lw2studymcp/memorydb.py stats
export LW2STUDYMCP_HOME=/srv/lunarwing/lw2studymcp
```

Startup validates the canonical layout and creates or refreshes its managed
`study_notes` config. Refresh preserves a disabled managed config. A user-owned
config with the same name wins. (Before v2.0.6.0 the bundled skill was gated on
`LW2STUDYMCP_HOME`; the v3 skill uses the native tools and is always available.)

Write mode requires mutable state separate from executable code and skill content:

```bash
install -d /srv/lunarwing/study-notes-state
cp -p /srv/lunarwing/lw2studymcp/agent-notes.sqlite3 \
  /srv/lunarwing/study-notes-state/
cp -a /srv/lunarwing/lw2studymcp/agent-notes-by-agent \
  /srv/lunarwing/study-notes-state/
export LW2STUDYMCP_STATE_HOME=/srv/lunarwing/study-notes-state
export LW2STUDYMCP_ALLOW_WRITE=1
```

This adds `knowledge_submit_note` and `knowledge_update_status`. LunarWing marks
both as `Always` approval tools. Code remains outside mutable state, preventing a
note-writing agent from replacing MCP code or trusted skill instructions.

Multi-tenant hosts should configure the same readable checkout through mt-admin:

```bash
sudo scripts/lunarwing-mt-admin.sh configure-study-mcp TENANT \
  --home /srv/lunarwing/lw2studymcp
sudo scripts/lunarwing-mt-admin.sh restart-tenant TENANT
```

Add `--allow-write` to create and seed isolated state at
`<tenant-state-dir>/study-notes`. Use `--state-home <absolute-path>`
for operator-managed state. Existing shared state must already grant tenant read
and write access. Sharing one state path across tenants makes every participant a
trusted writer whose notes become prompt input for all other participants.

```bash
sudo scripts/lunarwing-mt-admin.sh configure-study-mcp TENANT \
  --home /srv/lunarwing/lw2studymcp --allow-write
sudo scripts/lunarwing-mt-admin.sh restart-tenant TENANT
```

Write tools are exposed only to core LunarWing agents, where every mutation gets
per-call approval. Podman workers always receive code and current state read-only
at `/opt/lw2studymcp` and `/var/lib/lw2studymcp`. This prevents OpenCode's broad
shell/edit permissions from bypassing MCP validation. Workers see core writes on
later reads. On SELinux hosts, mt-admin applies `container_file_t` to both mounts.

Rerun `configure-study-mcp` without `--allow-write` to disable mutation tools while
retaining latest state for reads. Back up both state database and notes directory
while tenant is stopped, or use one filesystem snapshot. State is not automatically
committed back to the code checkout. Default per-tenant state is included in tenant
state exports; custom external state must be backed up separately. Database updates
become visible per request; restart LunarWing/OpenCode only after server or skill
code changes.

**Decision guide:**

| Scenario | Use |
|----------|-----|
| Good MCP server already exists | **MCP** |
| Handles sensitive credentials (email send, banking) | **WASM** |
| Quick prototype or one-off integration | **MCP** |
| Core capability you'll maintain long-term | **WASM** |
| Needs background connections (websockets, polling) | **MCP** |
| Multiple tools share one OAuth token (e.g., Google suite) | **WASM** |

The LLM-facing interface is identical for both (tool name, schema, execute), so swapping between them is transparent to the agent.

## Autonomous Job Iterations

Local and Docker `create_job` workers default to 200 agent-loop iterations.
Callers may set `max_iterations` from 1 through 500; large multi-fix write jobs
should usually request 300 or more. Named external workers such as OpenCode,
OpenCode, Kimi Code, and Pebble control their own iteration policy and reject this option.

This budget is separate from interactive chat's `AGENT_MAX_TOOL_ITERATIONS`.

Worker tool failures log the tool name, elapsed time and status at DEBUG.
Result processing logs the tool name, job ID and failure status at WARN.
Both omit the upstream error body because it can contain private data even
when the log scrubber recognizes no credential pattern (WI#1203).
