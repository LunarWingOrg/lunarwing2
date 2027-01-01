# Agent Rules — opencode2.4lunarwing

## What This Is

Persistent container worker for upstream OpenCode **2** (the `v2` line, pinned
v2.7.0). This is a separate worker lane from `opencode4lunarwing/` (the proven
v1 worker, pinned v1.19.6) per
`docs/plans/history/OPENCODE2_EXTERNAL_WORKER_PLAN.md`. Tenants opt in explicitly; v1
stays the default until v2 earns trust. The WebSocket bridge is
TypeScript/Bun and uses `@opencode/client/promise` to communicate with the
internal opencode headless server.

## Key Files

- `scripts/lunarwing_bridge.ts` — The WebSocket server/client. Changes here affect protocol behavior. Starts/stops the WI#324 per-task tool-proxy relay around each task and routes hub `tool_result`/`tool_catalog` frames to it.
- `scripts/lunarwing_tool_proxy.ts` — WI#324 bridge-side relay: per-task unix socket the serve-side plugin connects to, translating its NDJSON IPC into `tool_list`/`tool_call` hub frames (256 KiB frame cap, `[A-Za-z0-9_-]{1,128}` identifiers, never-throw task lifecycle).
- `scripts/lunarwing_tool_plugin/index.ts` — WI#324 v2 serve-process plugin (directory plugin registered by absolute path in `config/opencode2.json`'s `plugins` array; v2 drops configured plugin *file* paths). Statically registers the phase-1 `lunarwing_*` tools via the v2 promise API (`{id, setup}` default export, `ctx.tool.transform`, `codemode: false`, plain JSON Schema inputs) and relays each call over the session's task socket. Dependency-free on purpose — the runtime image ships no `@opencode/plugin`/`effect` for it to import.
- `scripts/opencode_task_executor.ts` — Task execution via the v2 client SDK. Controls session creation, permissions, event streaming.
- `scripts/sdk_surface.ts` — Canonical list of the `@opencode/client` method paths the bridge calls and the event `type` literals it matches (WI#329). It drives the image-build gate (`scripts/sdk_surface_assert.ts`, run from the Dockerfile — asserts the method paths against the real pinned client and the event names against the pinned generated V2Event union, WI#369) and the executor self-test, which binds it to the injected mock, to the call sites/event literals extracted from every non-test `scripts/*.ts` source, and — via a recording Proxy over the mock — to every client leaf path the suite actually touches. ADD to this list whenever the bridge calls a new client method or matches a new event; never shrink it to force an assertion to pass.
- `scripts/tsconfig.sdk-surface.json` — WI#369 compile-time gate: the Dockerfile builder stage runs `tsc --noEmit` (via the monorepo's pinned `@typescript/native` devDependency, `npm:typescript@7.1.0-beta` at the v2.7.0 pin — 7.0.2 at v2.1.2; v2.0.32's `@typescript/native-preview` shipped it as `tsgo`) over the SDK-facing scripts against the pinned generated client types, covering call argument and event payload shapes. The version comes from upstream's committed lock, never a separate fetch, and the binary path (`bin/tsc`) is what the Dockerfile invokes — re-check both on every bump (checklist item 7). Keep its `include` list covering every non-test script that imports `@opencode/client`. `scripts/gate-env.d.ts` carries the minimal runtime declarations the gate needs (the monorepo's bun install does not expose @types at a stable path); extend it when a gated script uses a new runtime API.
- `scripts/lunarwing_runtime.ts` — Shared types and envelope helpers. Keep in sync with `agent_comm_protocol.json`.
- `entrypoint-split.sh` — WI#454 bridge uid 10103:10003, private token home `/home/opencode2-bridge`; task role stays in `entrypoint.sh` as uid 10003:10003 and owns loopback serve. Both use no-new-privileges and no capabilities, with role-owned sticky `-ipc-v2` IPC. Rootful starts pin the workspace device/inode before setup.
- `scripts/task_runner.ts` / `scripts/task_runner_client.ts` — Bounded Unix task dispatch, cancellation and ping health. The task runner creates cron directories. Reject grants before delegation; jobs sharing this task container share authority. Keep the parser, image config and exported-source fixtures in sync with split identity ENV and boot files.
- `entrypoint.sh` — Three modes: websocket, cli, acp. Split images require an explicit websocket role; managed split-task runs setup, serve and the runner, split-bridge dispatches to the private launcher. Host legacy paths remain for build/config fixtures. The v2.2.6 CLI `run` path is bounded by `OPENCODE_RUN_TIMEOUT_MS` (default one hour) with SIGTERM cancellation preserved for background jobs; the WebSocket bridge does not receive CLI `background_wait` events. Full lifecycle and migration contract: `docs/ops/WORKER-CONTAINERS.md`.
- `config/opencode2.json` — Mounted into container; controls LLM provider, MCP servers.
  The agent can rewrite the runtime copy and plant a workspace project document
  that outranks it, so the endpoint is a lever, not a boundary (WI#1039). The
  entrypoint records the rendered `OPENCODE2_BASE_URL` and `GET /config` on the
  health server re-reads and compares it per request; `exposure_policy_assert.py`
  and `runtime_smoke.py` pin both. Detection, not enforcement. v2 config shape (`providers`, `settings.baseURL`, `package`).
  WI#1046: the comparison accepts both endpoint spellings (`settings.baseURL`
  and the v1 `options.baseURL` upstream migrates, which wins on disagreement)
  and fails closed — an unresolvable provider, an empty/absent provider set, an
  unparseable config, a non-object `providers` and a `model` naming an unknown
  provider are all 409; a session rooted in a workspace subdirectory is walked
  from there too. It does not see a per-model `baseURL` override, URL
  variables (compared unexpanded), a package that builds its own URL, documents
  above the workspace, or a coordinated record rewrite. Full list:
  `docs/ops/WORKER-CONTAINERS.md` § "Runtime LLM endpoint is an agent-writable
  lever". WI#1071: a discovered project document that exists but cannot be
  scored (0600 against the bridge uid, a planted FIFO, one bad byte) is itself
  a failure; `Reader.exists` is the `stat`-only answer that keeps a present
  document distinct from an absent one. WI#1080: documents are parsed in
  upstream's dialect (`jsonc-parser` with `allowTrailingComma`,
  `packages/core/src/config.ts` at the pinned ref), so a comment or trailing
  comma is an override, not an unreadable document, while a genuine syntax
  error still fails. WI#1084: the allowances are a subset of upstream's and
  reject what `jsonc-parser` rejects (an unterminated block comment, bare
  `NaN`/`Infinity`, the degenerate `{,}`), so a document upstream ignores
  cannot repair a drift and answer 200 here. WI#1088: discovery and merge
  order match upstream — the session chain alone (no workspace child, which
  `fs.up` never reads) and all direct files before every `.opencode` document,
  so a `.opencode` document outranks a nearer direct one instead of the
  depth-only sort's false 200.
- `config/managed/opencode.json` — WI#665/WI#947: installed by the Dockerfile to `/etc/opencode/opencode.json` (root:root 0444). Managed settings outrank every other config layer, so it carries only `policies` and `automations: false`: managed wildcard allows for all eight enforced actions followed, for `integration.use`, by the `opencode*` deny (WI#745). It withholds the Console Library (instructions, skills) and the Console config merge's providers, MCP servers and web-search selection, and its managed allows outrank every Console policy statement. The automation off switch outranks project and task config; no other ordinary managed key is allowed. It does not stop the plugin's requests. `/etc/opencode` must hold this one file and nothing else: upstream also loads a sibling `opencode.jsonc` from the managed directory, above `opencode.json`. Evaluation: `scripts/console_policy_eval.py`; assertions: `scripts/exposure_policy_assert.py` (`check_managed_policy`, `check_installed_managed_policy`) and the out-of-band verifier's member check. WI#996: the Console library (instructions, skills) is per-Location plugin state, not config — `packages/core/src/config/integration.ts:32-38` allow-lists only providers, mcp, policies and websearch; the plugin adds the instruction files at `packages/core/src/plugin/provider/opencode.ts:513` and the skills at `:514-517`. That path already existed at v2.4.2; the reason the session Location stays silent after the credential is created at v2.4.3 is not identified (by source the global `Credential.Event.Switched` should refresh it, `opencode.ts:585`). The evaluator therefore reloads the Locations (`POST /api/location/reload`) after creating the credential as a workaround, re-checked at every bump, then reads the Console skill from `/api/skill` and the Console instruction from the `session.instructions.updated` events on `GET /api/event`. WI#1192: since the Console plugin fetches `/api/v2/instructions` exactly once at credential connection, the evaluator creates the credential (with its eight-second settle) only inside the healthy-baseline guard, after the instruction marker is enabled and before the reload (WI#1164); installed earlier, the sole fetch burns the empty list and no reload re-fetches it. A PASS needs every control to observe both and the instruction baseline, and every guarded run to observe neither; a control missing either, a run missing the baseline, or run 7 lacking the Console document with both deny statements is INCONCLUSIVE (exit 2), and a guarded run showing either is a FAIL.


## Console instruction evaluation (WI#1164)

The fixture serves no instruction marker until the initial instruction event
has been observed, the baseline turn interrupted, and the event reader is
still open; a baseline that never arrived cannot prove the marker was absent
from the committed state, so the marker stays withheld and the observation is
reported as unproven rather than measured from an unknown base. It then enables
the instruction and reloads the Location. All event texts survive warm-up and
probe turns; a single committed delta need not be replayed. Evidence already
seen before the timed probe is reported as `instruction_observed:before-probe`,
not as a probe latency. Remaining probes use bounded 10 s and 30 s windows. A
notice that arrives during the final settle or subsequent HTTP calls is timed
at receipt. Snapshot the notices and reader health together before shutdown.

The runner reports why its event reader stopped (`observerStopped`,
`instructionObserverHealthy`) and the driver refuses to read a dead observer
as a quiet stream: a stream that ended or failed after the baseline is
INCONCLUSIVE, and an observed guarded leak still fails. The driver also
requires the observations the full-set claim names — both Console catalog
halves positively observed in the control, `automations=true` in every control
and `automations=false` in every guarded run, including against the project document's
`true` — so an unproven observation is inconclusive and an observed violation
fails, rather than either passing silently.

The driver reports instruction observation separately from overall acceptance:
`PASS` requires exit 0; `OBSERVED` means every control saw the instruction but
another condition failed or is unproven. Every verdict path gets the class.
A guarded notice fails even when a control or baseline is missing. Silence
alone proves nothing. WI#1164 closed on 2026-12-14. WI#1192 tracks the
remaining verification. Run 746 showed the ordering the marker fix left broken: the
Console plugin fetches the instruction list once at credential connection, so
the credential install (with its eight-second settle) now sits inside the
healthy-baseline guard between `instructionEnabled = true` and the reload —
installed earlier, the sole fetch burned the empty list and 0/5 controls
observed the marker. Run 748 verified the proposed runner on both pinned
images (WI#1157 note 32366). WI#1192 still requires the reviewed, integrated
evaluator and protected candidate; keep the release wording on WI#1157 qualified.

## Protocol Compatibility

The `lunarwing-agent-v1` WebSocket subprotocol is shared with Pebble, Kimi
Code, and the v1 OpenCode workers. Changes to `agent_comm_protocol.json` or
envelope format must stay backward-compatible or be coordinated across all
workers.

## v2-Specific Notes

- The v2 client SDK is `@opencode/client` (promise API:
  `OpenCode.make({ baseUrl, headers })`), sourced from the same build as the
  CLI binary. The v1 SDK import path (`@opencode-ai/sdk/v2/client`) does not
  exist in v2.
- Prompt completion settles via `session.execution.{succeeded,failed,
  interrupted}` / `session.idle` events; canonical assistant output is read
  from the top-level `message.list` (`GET /api/session/:sessionID/message`,
  paginated `{ data, cursor }`). The promise client has NO
  `session.message.list` — `session.message` only exposes `get`.
- Cancellation uses `session.interrupt` (v2 dropped `session.abort`).
- The v2 config file is `opencode2.json`, kept deliberately separate from the
  v1 worker's `opencode.json`. opencode v2 only auto-discovers
  `opencode.json`/`opencode.jsonc`, so `entrypoint.sh` exports
  `OPENCODE_CONFIG` pointing at the materialized
  `$WORKSPACE_ROOT/.opencode/opencode2.json`; without it the server silently
  ignores the lane config. Provider `package` is the plain npm name
  (`@ai-sdk/openai-compatible`, mapped to v2's bundled provider) — an `ai:`
  prefix fails with `Unsupported URL Type "ai:"`.
- v1 plugins do not load on v2 — the v1 file-plugin shape (`{id, server}`)
  does not exist there. The WI#324 tool proxy is the one deliberate
  exception, re-implemented on the v2 promise plugin API as
  `scripts/lunarwing_tool_plugin/` (a directory plugin; see the design doc
  `docs/proposals/EXTERNAL-WORKER-TOOL-PROXY.md`). Re-add anything else
  deliberately after the lane proves itself.

## Build Notes

The Dockerfile fetches anomalyco/opencode at the full SHA in `OPENCODE_REF`
and requires its committed Bun lock. Update the release-to-commit mapping
deliberately and treat each v2 bump like the v1.18.29 incident until proven.
Base images, Debian package indexes, rustup, and Go archives are pinned;
refresh their recorded digests/checksums rather than restoring tag-only or
fallback installs.

The builder stage builds the CLI headless:
`bun run build -- --single --skip-web-ui` (WI#1331). At v2.7.0
`packages/cli/script/app-assets.ts` requires a built Rune Web bundle
(`packages/desktop/target/web`) unless `build.ts` is told to skip it, so a
`--single`-only build dies with `Rune Web bundle not found` before a binary
exists — that is what broke the first protected master build after !3617.
The worker only ever talks to the headless server over the SDK, so the empty
app archive is correct; keep `--single` for the native target and never drop
`--skip-web-ui` to "restore" the UI. `.gitlab/go/dockerfile-parse` pins the
exact command and refuses any other `bun run build -- --…` RUN; re-check this
on every `OPENCODE_REF` bump, because upstream may rename the flag.

The CI publication gate requires the whole image to be byte-reproducible
(candidate vs uncached clean rebuild; both must report the same digest).
The candidate also exports `opencode2-rootfs.tar`; promotion requires the
out-of-band tar/config verifier. Do not replace that archive with BuildKit's
ownership-losing local directory export.
OpenCode 2 appends a timestamped, randomly-IDed log line to
`$HOME/.local/share/opencode/log/opencode.log` on EVERY start — including
`opencode --version` — so any build-time `RUN` that executes the binary must
run under the throwaway HOME/XDG environment rooted in the trap-cleaned
`/tmp/opencode2-build-tests` tree (see the self-test `RUN`s), and the
`/root/.bun` / `/root/.local` / `/root/.cache` / `/root/.config` leak
tripwires must stay. The started-entrypoint smoke must also put `WS_STATE_FILE`
under its trap-cleaned `/tmp/opencode2-runtime-smoke-entrypoint` tree; the bridge
writes a timestamped state file, and leaving it at `/tmp/lunarwing_ws_state.json`
changes the image layer digest between candidate and clean rebuild. Before the
smoke exits, `check_external_writes` fails closed if anything outside that tree
under `/tmp` or `/var/log/lunarwing` is newer than its marker. Every Dockerfile
`RUN` must leave no per-build residue and consume deterministic, pinned inputs;
the candidate/clean-rebuild digest gate remains mandatory. Never invoke bun or
the opencode binary in the image build with the default root HOME.

Keep `ARG SOURCE_DATE_EPOCH=0` in the runtime stage before `useradd` and keep
the same-layer shadow-day assertion. Shadow-utils records the epoch day in
`/etc/shadow`; without the ARG a candidate and rebuild spanning UTC midnight
have different file contents, which BuildKit's timestamp rewrite cannot fix
(WI#510). All five workers, the `ic/docker/sandbox.Dockerfile` sixth pin and
`CI_DEBIAN_SNAPSHOT` use `20261230T083227Z` (WI#1311; the earlier
`20261105T082236Z` carried the Bookworm/Trixie Brotli security fixes); bump them
together.
Snapshot sources stay HTTPS and every APT call sets `Acquire::https::Timeout=60`
(WI#561). The old client's update and apt-only bootstrap install use
`Acquire::Retries=0`; after the `dpkg --compare-versions` `3.0.4` floor passes,
the fixed client installs the remaining packages with `Acquire::Retries=3`,
including the toolchain layer. Every update uses `--error-on=any`. Keep both
direct CA-bundle copies from the digest-pinned Python image before APT and run
`update-ca-certificates` after package installation; slim bases may have no trust store.

The Bun 1.4.4 photon-node hunk-10 repair that this lane used to apply at the
v2.1.2 pin is retired: v2.2.6 and later carry the `61845b0` whitespace repair as a
content-equivalent backport (the tag does not contain that commit), so
`fix_photon_patch_context.py` would fail as redundant. The two fixer files,
their Dockerfile `COPY`/`RUN` and self-test invocation, and this lane's two
`input_files` entries in `.gitlab/scripts/build-worker-image.sh` were removed
together in the WI#531 bump; do not weaken the drift guard or downgrade Bun.
See checklist item 7 in `docs/ops/WORKER-CONTAINERS.md`.

## Do Not

- Break the `lunarwing-agent-v1` envelope format
- Expose the internal opencode serve port (4096) externally
- Store secrets in config files (use env vars with `{env:VAR}` syntax)
- Remove the health server — orchestration depends on it
- Configure opencode and opencode2 on the same tenant during the transition
  (agent routing confusion; see plan §5)
- Enable v2.2.6's new opt-in surfaces in the worker: no MCP `pool: true`,
  `OPENCODE_FLAGS=all`, `experimental.all_flags`, `experimental.codemode_vm`,
  or `websearch.use` policy entries. `background_wait` is a noninteractive-run
  JSON event, not a serve `V2Event`; never treat it as task completion, and
  keep the executor deadline/interrupt regression for a wait that never ends.
- Turn on the Console event watches (flag `console_watches`, WI#609): they let
  OpenCode Console, a hosted third party, steer a session, which is a second
  instruction channel into the worker (WI#609, decision on !2398 AAV-1). At
  v2.7.0 the wrapper forces twelve negatives on every start:
  `OPENCODE_FLAGS=-console_watches,-artifacts,-machines,-home_memory,-project_overlay,-browser_stream_tunnel,-codemode_agents,-portkey,-bifrost,-mcp_apps,-codemode_repl,-session_asset`
  (WI#947, WI#984, WI#1159, WI#1312). The machine, home-memory and
  project-overlay negatives close paths that a workspace's
  `experimental.all_flags` could otherwise open; those negatives keep the
  browser-stream relay and Code Mode agent fan-out off. The WI#1159 additions
  that still have a flag close MCP Apps calling a server's tools and Code Mode
  declarations persisted across execute calls; the WI#1312 additions close the
  two v2.7.0 provider sign-ins (Portkey and Bifrost) and prevent asset
  listings from syncing session data to SQLite. Keep the `session_asset`
  and `all_flags` opt-in tests in `scripts/session_asset_smoke.py` limited
  to the candidate's disposable server base config. The asset handler reads
  that location even for sessions in a project.
  v2.7.0 removed the `mcp_skills`, `identities`, `litellm` and `env_secrets`
  flags, so a negative for them would be a silent no-op. MCP-provided skills,
  configured identities and LiteLLM sign-in are compiled out at their own
  decision points instead (`scripts/compile_out_remote_tunnel.py`, WI#1312);
  `env_secrets` was removed upstream and nothing reads its table. `opencode_api`
  is a permission action now, denied in `sessionPermissions()` and in
  `config/opencode2.json` (WI#1312). Upstream resolves the variable before every config
  document, a project's own `opencode.json` included. Never remove or weaken
  that line, never add a second way for the wrapper to start the binary, and
  never set a pinned flag or `experimental.all_flags` in the lane config. The
  assert fails a negative absent from the reviewed registry, so a deleted flag
  cannot pass silently. `mcp_events` and `automations` are not flags at this
  pin: the builder compiles the sole MCP connection to `events: false`, while
  managed config pins `automations: false` above project config. The builder
  stage checks the exact registry, resolver, watch and MCP anchors and fails on
  any drift (`compile_out_remote_tunnel.py`). Re-read every new or removed
  surface on each bump before touching `REVIEWED_FLAGS` or the digests.
- Give the worker an OpenCode Console credential (`OPENCODE_API_KEY` or a
  Console sign-in) without the maintainer's decision: with one, the worker
  takes Console-authored instructions and skills, and the Console's config
  document merge hands it providers, remote MCP servers, policies and the
  web-search selection; the flag pin does not cover any of that (WI#665).
  The image's managed policy at `/etc/opencode/opencode.json` denies the
  `opencode` integration, which withholds the instructions, skills, providers,
  MCP servers and web-search selection it supplies. The denied integration's
  policies-only document remains loaded. Since WI#745 the managed file
  also carries managed wildcard allows for every action upstream enforces
  (`integration.use`, `integration.connect`, `provider.use`, `tool.use`,
  `mcp.use`, `skill.use`, `websearch.use`, `plugin.use`), so a Console policy
  statement no longer changes what the worker has or can connect to. All eight
  actions use the same last-match policy rule, so the managed allow wins and an
  `ask` is preserved rather than granted. These allows outrank every lower
  layer's deny for their action by design, so
  keep the managed file at exactly the reviewed nine statements plus the sole
  ordinary key `automations: false`, install it root:root 0444, put nothing
  else in `/etc/opencode` (a sibling `opencode.jsonc` outranks it; both checks
  refuse any other entry),
  and re-run `scripts/console_policy_eval.py` on every bump.
  The `integration.use` wildcard allow MUST precede its `opencode*` deny:
  the last match wins, so reversing them admits Console content. Ordinary
  permission denies remain denied; a policy allow never grants a permission.
  The managed policy does not stop the plugin's requests to the Console, so it
  is not an egress control; the tenant egress allowlist remains the boundary.
  The earlier WI#665 record of Console policies as a known residual is closed
  by WI#745 in `docs/ops/WORKER-CONTAINERS.md`.
- Let the worker self-expose (WI#357): never start service mode
  (`opencode service …`, `serve --service`), pairing (`opencode pair …`),
  or a non-loopback `serve`; never register a well-known remote-config
  origin (`opencode auth login <http(s) url>`, refused by the wrapper since
  WI#750); never enable session sharing (`share` stays
  `"disabled"`) or self-update. The `update` pin in the lane config is *not*
  the guard (the updater reads only the global config dir, never
  `OPENCODE_CONFIG`); the live controls are the image env
  `OPENCODE_DISABLE_AUTOUPDATE=1` and the wrapper's `upgrade`/`update`
  refusal. Keep both. Keep the
  guards in place: the every-token wrapper at `/usr/local/bin/opencode`,
  the boot-time `service.json` reset (`disabled: true`, resolved via
  `OPENCODE_CONFIG_DIR` or `${XDG_CONFIG_HOME:-~/.config}/opencode` like
  upstream, removing any agent plant at the path first, so server-backed
  commands default to private servers), the session/config permission denies,
  the root-owned read-only `entrypoint.sh`, `health_server.py`,
  `agent_comm_protocol.json`, `scripts/`+`config/`, the image build assertions, and
  `compile_out_remote_tunnel.py` fail-closed when bumping the pinned ref.
  These are naive-use guards, not a boundary — the real binary stays
  executable; only the egress allowlist (WI#424 control 1, enforced by
  mt-admin's `worker-egress` on every worker start) holds against a
  compromised agent. The wrapper rejects explicit service commands;
  implicit startup is controlled by the agent-writable live `service.json`,
  which the entrypoint resets at each boot. The same class covers the LLM
  endpoint: the workspace lane config the server reads is agent-writable, so
  `GET /config` (409 on drift) and the smoke `base_url` check report it rather
  than prevent it (WI#1039).

## Exposure Policy (WI#357)

Workers must never self-expose; LunarWing owns every public path through the
daemon's tunnel. See `docs/ops/WORKER-CONTAINERS.md` → "Worker exposure
policy" for the full control set, the !1490 gate record, and the bump
checklist. This lane pins v2.7.0 (the v2.0.26 boundary was crossed at
v2.0.32 under the maintainer-approved WI#427):
v2.0.26 introduced OpenTunnel remote access (hosted relay, no self-host
option). The compile-out guard stubs `remote-tunnel.ts` and disables MCP event
negotiation at build time, re-verified against v2.7.0; CI and the build
assertions fail if either control drifts. Future bumps remain deliberate-only. WI#369's SDK-gate blind spots remain
open; WI#424's egress allowlist is implemented (mt-admin `worker-egress`) and
`scripts/runtime_smoke_entrypoint.sh` starts the real entrypoint for the
candidate smoke; `scripts/runtime_smoke.py` also runs against a live container.

## Key Files (this policy)

- `scripts/config_integrity.py` — WI#1039: resolves each provider's effective
  `baseURL` from the lane config plus every project document discovered walking
  up from the session directory (`OPENCODE_SESSION_DIR` when set; no workspace
  children, WI#1088), and compares it to
  the boot-recorded render. WI#1046: both endpoint spellings (`settings.baseURL`,
  v1 `options.baseURL`, the latter winning), and fail closed — unresolved
  endpoint, empty provider set, unparseable config and an unknown selected
  provider are mismatches. WI#1072: an explicit `"baseURL": null` clears the
  endpoint (upstream `mergeRecord`, `packages/core/src/aisdk-native.ts:41-44`,
  writes the null over the inherited value; `Endpoint.merge`,
  `packages/ai/src/route/endpoint.ts:44`, then falls back only over a missing
  default), so it scores `unresolved` and is named in `cleared`; an omitted key
  still inherits. Serves
  `/config` on the health server and backs the smoke's `base_url` check; the
  comparison point is `$WORKSPACE_ROOT/.opencode/expected-base-url`, written at
  boot (both ends agent-writable, so a coordinated rewrite still passes). Both
  launchers `rm -rf` the record before writing it and `LocalReader` only opens
  regular files, so an agent plant at the record path (FIFO/dir/symlink) cannot
  crash-loop the boot or wedge `/config`; an unreadable config or record is a
  hard 409, never a pass (WI#1047). WI#1080: documents are parsed in upstream's
  `jsonc-parser` dialect (`allowTrailingComma`), so a comment or trailing
  comma is read, not rejected. WI#1084: the dialect is a subset of upstream's —
  an unterminated block comment, bare `NaN`/`Infinity`, and the degenerate
  `{,}` are syntax errors like any other, so a repairing document upstream
  drops cannot mask a live drift. WI#1088: documents merge in upstream's order
  — every direct `opencode.json`/`.jsonc` first, then every `.opencode`
  document, depth only within a class — so a `.opencode` document outranks a
  deeper direct file instead of the depth-only sort's false 200, and a
  document in an untracked workspace child is not read at all. The lane config path is `OPENCODE_CONFIG` or, absent that,
  `$WORKSPACE_ROOT/.opencode/opencode2.json` (the entrypoint's default; the
  build-time started-entrypoint smoke exports `WORKSPACE_ROOT` but not
  `OPENCODE_CONFIG`, WI#1042).
- `scripts/opencode-exposure-guard.sh` — installed as `/usr/local/bin/opencode`; scans every argv token for `service`/`pair`/`upgrade`/`update`/`--service`/non-loopback `--hostname` and for `auth login` with an `http:`/`https:` target (the well-known remote-config registration, WI#750; control characters and spaces are skipped while the scheme is read, which covers what upstream's URL parser ignores, so a leading space, tab or control character and a tab/LF/CR inside the scheme are refused too, and the check uses shell built-ins only, so it does not depend on `PATH`, WI#754; `auth list`, `auth logout` and `auth login <integration-id|name>` still pass) (naive-use guard).
- `scripts/exposure_policy_assert.py` — shared static policy checker (image build + CI guard); `--image-filesystem` checks installed ownership/modes, all three wrapper execute bits, real-binary metadata, and bounded parent directories. `--image-root` uses explicit tar-header metadata and image-environment JSON rather than host ownership or the CI job environment.
- `scripts/image_config_policy.py` — checkout-owned allowlist for the complete image `Env` (PATH order included), `Entrypoint`, `Cmd`, `User`, `WorkingDir`, `Healthcheck`, `ExposedPorts`, and `StopSignal`, with `OnBuild`, `Volumes`, and `Shell` required empty; shared by the protected tar verifier and mt-admin. The verifier normalizes Docker's `Config.Healthcheck` and Podman's top-level `Healthcheck` before applying this policy.
- `../.gitlab/go/dockerfile-parse` — required BuildKit-parser Dockerfile policy; the old bash grammar is retired. Keep its Go tests and divergence fixtures current, and preserve the pinned Go CI job.
- `scripts/entrypoint_config_test.py` — non-root startup configuration regression tests using a 0444 baked config, including repeat boots, HOME/XDG/`OPENCODE_CONFIG_DIR` service defaults, agent plants (FIFO/dir/symlink) at the reset path, the same shapes at the `expected-base-url` record path and in the split-bridge record snippet (WI#1047), and WI#665 Console credential refusal before either split-role dispatch. The two CLI cases (WI#582, de-raced by WI#738) split the deadline from the cancellation: the cancellation case runs under the entrypoint's one-hour default and signals only after the fake's readiness marker, and the bound case asserts the parsed deadline (`(timeout 2000ms)` in the entrypoint's log line) and exit 143, never 124. The bound case asserts no elapsed time: it reads the wrapper and its deadline off the leader's command line (`timeout --preserve-status -k 5s 2.000 …`), so a missing wrapper or another deadline fails at once, and its 60-second harness limit is only the backstop for a run that ends for neither reason. Each CLI fixture runs in a session of its own, and the helpers SIGKILL that whole session (the leader's process group, then a `/proc` sweep for what left the group) with a limit on every wait, so a wedged fixture fails its case and leaves no process behind; `test_cli_fixture_wedged_in_a_child_fails_within_its_deadline` pins that. The credential gate covers `OPENCODE_API_KEY` only, not saved logins; the managed policy in `config/managed/opencode.json` covers those (WI#665 record in `docs/ops/WORKER-CONTAINERS.md`).
- `scripts/runtime_smoke.py` — WI#424 control 6 runtime exposure suite. The candidate build runs `scripts/runtime_smoke_entrypoint.sh` against the real started entrypoint (scoped to a private netns via `RUN --network=none` in the Dockerfile — WI#511: mt-admin builds with `podman build --network=host`, so without the private netns the listener check reads the HOST's socket table and flags host sshd/NetBird as worker exposure); `--profile container` runs inside a live worker and `--profile remote` reads the container's own environment from the host. Fails on a `remote` service config (including unreadable files), an opentunnel identity dir, a non-loopback listener beyond the health/WS ports, an enabled `share`, or a missing/crashing wrapper that does not produce the specific exit-77 `service set remote true` refusal; `scripts/runtime_smoke_test.py` pins each failure mode, including the WI#511 netns-scoping and real-kernel-row fixtures. WI#1339: the identity probe reads only the home the running role owns (task uid 10003 → `/home/opencode2`, bridge uid 10103 → `/home/opencode2-bridge`) plus that role's own XDG locations, because the split roles have separate homes on separate filesystems and neither can read the other's; a probe that cannot be read is `INCONCLUSIVE` (neither presence nor absence) and still fails the suite, every report line names the role (`runtime-smoke[bridge]: …`, `--role` overrides the uid), and neither transport may report a permission denial as absence — `Path.exists()` returns False for EACCES on Python 3.12+ (it raised on the image's 3.11) and `test -e` exits 1 for both absent and denied, so the local transport stats and the container transport classifies present/absent/unreadable. `mt-admin worker-smoke` runs both roles, reports each separately and keeps a nonzero combined status (`ic/scripts/tests/test-mt-admin-worker-smoke.sh`); it passes `--role` only to a suite that advertises it, so an older tenant image still runs.
- `scripts/compile_out_remote_tunnel.py` — fail-closed build patch that compiles the OpenTunnel client out; drift scan over `packages/{cli,server,schema,core}/src` (ts+tsx, any quoted `@opentunnel/*` specifier, all workspace manifests).
- `scripts/opencode_task_executor.ts` — `sessionPermissions()` carries the shell deny rules (after the allow-all rule; ordering matters).
