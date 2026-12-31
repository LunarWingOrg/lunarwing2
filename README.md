# LunarWing

## What is LunarWing?

LunarWing is a self-hosted, privacy-focused AI agent runtime written in Rust. It connects agents to open communication protocols, extensible tools, persistent memory, and infrastructure you control. Security boundaries, approvals, secret handling, and recoverable operation are part of the platform, not deployment afterthoughts.

<p align="center">
  <img src="docs/assets/branding/lunarwing-overview.jpg" alt="LunarWing" width="1400">
</p>

## Quick links

- [Website](https://lunarwing.org/) · [Blog](https://blog.lunarwing.org/)
- [Documentation index](docs/README.md)
- [What's new since v2.2.4.0](#whats-new-since-v2240) · [Release notes](docs/releases/README.md)
- [Community guide](COMMUNITY.md) · [Project manifesto](MANIFESTO.md)
- [Canonical source on GitLab](https://git.lunarwing.org/lunarwing/lunarwing2)
- Companion application Repositories (ALPHA/PRE-ALPHA at time of writing): [LunarWing Desktop](https://git.lunarwing.org/lunarwing/lunarwing2desktop) · [LunarWing Android](https://git.lunarwing.org/lunarwing/lunarwing2droid)
- [IRC: #lunarwing on Libera.Chat](https://web.libera.chat/?channel=#lunarwing)
- [AGPL-3.0-or-later license](LICENSE)

## Why LunarWing

- **Operator controlled** — the agent, database, providers, workers, and bridges run on infrastructure you control.
- **Open communication** — XMPP with OMEMO encryption, IRC through WeeChat, DarkIRC, and other open or self-hostable paths.
- **Extensible** — sandboxed WASM tools and channels, external MCP servers, and worker containers, without folding every integration into the core.
- **Secret-aware** — encrypted secret storage and tenant-scoped operational tooling are built in.
- **Multi-tenant ready** — tenants get their own OS users, services, databases, ports, and optional workers.
- **Reliable automation** — routines, retries, health checks, and self-healing for unattended operation.
- **Free software** — the core and bundled extensions are all AGPL-3.0.

## What's inside

**Engine and gateway.** Engine V2 is the channel-neutral execution path behind the browser gateway and eligible bridged channels, with streamed events, approval gates, and rich tool results. Multi-tenant setups route XMPP, WeeChat, and DarkIRC through it by default; single instances opt in. Details: [Engine V2](docs/architecture/ENGINE-V2.md).

**Live interaction.** `/interrupt` stops an in-flight LLM stream or tool batch, and `/steer <note>` redirects a running turn after its current tool call completes. Both work through the browser gateway, XMPP, WeeChat, and the REPL. See the [cross-channel live verification](docs/ops/history/v2.1.0.0_GOAL9_STEER_INTERRUPT_LIVE.md).

**Desktop computer use (experimental).** The optional [Wayland computer-use connector](projects/computer-use/README.md) lets a vision-capable agent see and operate an existing desktop with per-monitor screenshots and zooms, pointer and keyboard input, scrolling, and drag-and-drop. It supports wlroots compositors directly and GNOME, KDE Plasma, and COSMIC through XDG desktop portals, runs locally as the desktop user or over SSH, and opens no network listener. Fresh, single-use frame IDs tie input to a recent screenshot; interactive-only registration and per-tool approvals can keep control out of unattended and shared runs. Bounded tool-result images stay out of the persisted transcript, and optional LunarVision descriptions provide a text fallback for models without vision. The connector has been exercised end-to-end under human supervision on a live Sway session over its wlr backend: connect, monitor screenshots, clicks, Unicode text entry, key chords, save, and disconnect all worked. The portal backend (GNOME, KDE Plasma, COSMIC) and the failure-path acceptance steps still await a live run.

**Channels, tools, and workers.**

- Browser gateway, [Wingtip terminal client](docs/guides/WINGTIP_GUIDE.md) with text, images, voice dictation, and tool/approval views, CLI/REPL, and HTTP interfaces
- WASM channels for XMPP, WeeChat, DarkIRC, and Multica, with XMPP file attachments via XEP-0363
- MCP servers over HTTP(S), Unix sockets, host stdio, and sandboxed WASM components
- Persistent Pebble, OpenCode, OpenCode 2, Kimi Code, and LunarDepth worker containers, plus an extensible ACP for wiring up your own open source harnesses
- Non-root bridge/task pairs and per-tenant egress allowlists for external workers, with [explicit per-task host-tool grants](docs/architecture/HARNESS_WORKER_CAPABILITIES.md), scheduled missions, progress reporting, and cancellation
- Optional extras: [LunarVoice](projects/voice-sidecar/README.md) speech and voice activity detection, [LunarVision](docs/guides/VISION_OCR_SIDECAR.md) OCR and vision-language analysis, Gotify notifications, GitLab and SSH tooling, and NetBird tunnels

**A real security model for tools.** MCP-over-WASM servers run as sandboxed component actors with no ambient filesystem, network, or process access, bounded by memory, fuel, and time limits. Host stdio servers can be sandboxed with seccomp, Landlock, and network isolation, and pinned artifacts are verified before execution. An optional marketplace trust stack adds signed manifests, dependency lockfiles, and revocation lists. Automatic npm/pip package installation stays disabled by design. Details: [MCP overall status](docs/ops/MCP_OVERALL_STATUS.md).

**Installed extensions you can verify.** A WASM tool or channel is an installed artifact in the tenant state directory, and it can silently lag the daemon if it is never rebuilt. Each install records the artifact's own package version, its SHA-256 and size, and whether the install rebuilt it, so `verify-extensions` can check what is actually installed against the checkout and `refresh-extensions` can bring it forward. Verification treats tenant-writable records as untrusted and constrains artifact paths. Periodic refresh is opt-in. Provenance does not attest arbitrary external builds. Details: [extension artifact refresh](docs/guides/EXTENSION-ARTIFACT-REFRESH.md).

**Workers that do not self-expose.** LunarWing owns every public exposure path; external workers never open their own inbound path or publish session content to third-party share services. Health listeners default to loopback across all worker lanes, and Pebble refuses a routable health bind at startup unless `HEALTH_BIND_HOST_ALLOW_ROUTABLE=1` is set deliberately. The only legitimate instruction channel is daemon job dispatch → in-container bridge → the worker's agent API on loopback. Those checks are detection and configuration safeguards, not containment against a compromised agent — the egress allowlist is. Details: [worker containers](docs/ops/WORKER-CONTAINERS.md).

**Sandboxed execution and networking.** On Linux, the generic shell defaults to kernel-enforced `proxy-enforced` networking: the container has no direct egress and reaches only allowlisted public HTTP(S) destinations through a per-execution relay. Optional [per-call capability manifests](docs/guides/SANDBOX_CAPABILITY_MANIFEST.md) can only narrow host-approved filesystem, network, and resource limits; an explicit Git extension grants credential-free access to operator-approved remotes. Opt-in [tunnel networking](docs/guides/SANDBOX_TUNNEL_NETWORKING.md) provides egress-only NetBird or WireGuard connectivity with verified nftables rules and no new inbound flows.

**Memory and learning.** Workspace memory gives agents durable, file-like documents with hybrid keyword and vector search. The native [Study-Notes knowledge store](ic/src/workspace/README.md#study-notes-knowledge-store) adds provenance-aware notes with staleness tracking. Skills provide reusable prompt-driven capabilities, with optional self-improvement missions that stay proposals until a user approves them.

**Automation and health.** An optional reflex compiler turns recurring prompts into WASM fast paths. An opt-in [multi-agent coordination pipeline](docs/proposals/MULTIAGENTTEAMORCHESTRATION/DEPLOYMENT.md) adds policy, secret detection, and rate limiting for designated rooms. Detached turns earn bounded late-completion time from completed tool actions, while read-only runtime calibration reports observed tool and LLM timings without changing behavior by default. The bundled [infrastructure health system](ic-infrastructure-health-check/README.md) checks services, filesystems, and worker egress, can remediate services with backoff and flapping protection, and exports Prometheus metrics — on both systemd and OpenRC. Its evidence distinguishes a missing escalation-paging configuration from notifications an operator deliberately disabled, and a [post-smoke health probe](docs/ops/POSTSMOKE-HEALTH-PROBE.md) re-checks a tenant after workload testing so a run that passed readiness and then degraded cannot be reported as clean.

**Post-quantum key exchange.** SSH, outbound TLS, and PostgreSQL TLS each negotiate on a three-valued policy — `hybrid-first` (the default, offering hybrid PQ key exchange with a documented classical fallback), `hybrid-required` (fails closed on a classical session), and `classical-only` (a migration escape hatch). Downgrades are never silent: the negotiated result is classified against the configured policy and logged or refused. This covers key establishment only — not SSH authentication, OMEMO, every tunnel, or deployment-managed TLS termination. What each path actually negotiates, with evidence, is recorded in the [cryptographic algorithm inventory](docs/security/crypto-inventory.md).

**Model providers.** Local Ollama and OpenAI-compatible endpoints (including gateways like TensorZero), with declarative provider overrides, response caching, failover, and bounded retry budgets. Browser and Wingtip clients can opt into streamed reasoning updates.

## What's new since v2.2.4.0

These highlights cover v2.2.5.0 through v2.2.6.1, checked against the v2.2.7 development branch at `1747d267f`. For upgrade guidance and known limitations, see the [release notes](docs/releases/README.md): [v2.2.5.0](docs/releases/RELEASE-v2.2.5.0.md), [v2.2.5.1](docs/releases/RELEASE-v2.2.5.1.md), [v2.2.6.0](docs/releases/RELEASE-v2.2.6.0.md), [v2.2.6.1](docs/releases/RELEASE-v2.2.6.1.md).

**Chat keeps moving while a worker runs.** A routed `wait=true` job reserves space for its reply before dispatch and releases the chat turn, so you can keep chatting and switch threads; the result arrives once, as a live notice on the original thread. Jobs with an explicit write-back policy still wait inline. Chat history keeps the original turn and has no separate row for the live result, so clients should hold that response across view switches. See the [gateway chat API](docs/guides/GATEWAY_CHAT_API.md).

**Deterministic conversation history.** PostgreSQL gains a `write_order` identity column and a unique composite index (migration V29); full reads and cursor windows order on `(created_at, write_order)`, so equal timestamps no longer make a page boundary ambiguous. Mission notices are allocated a server-generated UUID before broadcast and keep it as their message id, so a newly delivered notice appears as its own history entry instead of displacing the answer to a nearby question. That covers new writes read together with their turn; older rows are not re-paired.

**Migrations that check before they act.** The [Kawarimi adapter](hermes_kawarimi/README.md) imports a Hermes agent end to end — memory markdown, conversations, credentials, skills, and Mem0/Enfold facts — into a fresh tenant, and a replaced workspace document now retires its search chunks instead of leaving stale ones behind. DarkIRC export asks the key manager whether a contact is migration-ready rather than blocking on a verified Stage A record alone, and still refuses while an activation or verification intent is open; the export carries installed contacts' local private keys, so protect it as an owner-only credential archive. Tenant port allocation validates out-of-range and duplicate worker reservations before it writes the registry and preserves the original file when it refuses — it does not renumber tenants that already collided.

**Honest failure reporting.** Self-repair separates a policy refusal from a tool failure, so a refusal raised before execution no longer counts against a tool. Engine V2 terminal and recovery paths no longer turn a completed explanation into a persistent authentication prompt, or report a failed recovery as a completed one. Mission restart and retry are bounded: an attempt is stamped on its thread at birth, and a missing or failed attempt read stops retry instead of reopening attempt 1.

**Smaller surfaces that stopped leaking or lying.** DM pairing diagnostics record the sender and whether the request was new, without the code — it still reaches the requester in the pairing reply and the operator through `lunarwing pairing list <channel>`. Worker job events are scoped to the job owner with private errors kept out of the broadcast, and `GET /api/jobs/{id}/events` is bound to one cursor page. Multica HTTP error bodies no longer reach poll logs and reply errors, the WeeChat `on_broadcast` 401 loop is fixed, and the WASM channel host no longer drops the guest's own log records.

**Security work in this window.**

- OMEMO enforces stricter refusal: with `hybrid-required`, a failed post-quantum negotiation now stops the exchange. Production sessions remain classical and only one interoperability gate is complete — see the [OMEMO PQ plan](docs/plans/OMEMO_PQ_EXTENSION_PLAN.md).
- Linux credential storage moved to `secret-service 6.0.0` on a current `zbus`, which removed the `zvariant` 4 and `zbus_names` 3 chains from the daemon and XMPP bridge; a later patch fixed a D-Bus denial of service (RUSTSEC-2026-0740).
- Server-sent events use `eventsource-stream 0.2.3` with the RUSTSEC-2026-0733 fix backported in both the daemon and XMPP bridge.
- Wasmtime and `wasmtime-wasi` are at `48.0.12`.
- Imported assistant prose is neutralized on replay: chat-template role markers in imported assistant text are escaped at the provider boundary before the text goes back to the model, so no re-import is needed.
- Secret-history scanning is optional. The blocking history check and its commit-bound baseline are retired; `secret-history-advisory` and a synthetic-fixture regression job are non-blocking. Current-tree secret detection is unchanged.

**Operator-facing changes.**

- Worker selection now distinguishes an unselected worker from an unknown one. When mt-admin cannot confirm a tenant's choices in the ports registry it names the affected lanes and refuses operations that depend on them, including route removal and container refresh.
- DarkIRC tenant units start the daemon through `lunarwing-darkirc-exec`, which opens the tenant configuration read-only and replaces itself with the selected executable. mt-admin refuses to start a tenant whose unit is stale and tells you to run `render-units <tenant>`; a restart is needed after an atomic configuration replacement.
- In mt-admin, `last-stop-phase <tenant>` reports how far the stop progressed and `last-build-stage <tenant>` reports the last completed build stage. [`worker-failure-log`](docs/ops/WORKER-CONTAINERS.md) reports repeated connection refusals alongside task-container and service state.
- XMPP polls wait up to five seconds per dispatch attempt for space in the agent queue. If the wait times out, the poller keeps the current page and pending cursor update in memory across retries. A daemon restart clears that pending state.

**Tools and workers.**

- The GitLab WASM tool accepts `assignee_ids` on `update_issue`, and a search hit with a string in a numeric field no longer drops a whole `search_blobs` page.
- [LunarVoice](projects/voice-sidecar/README.md) supports all 54 `kokoro-multi-lang-v1_0` voices. If `voice` is omitted or empty, LunarVoice uses `VOICE_TTS_DEFAULT_VOICE` (`af_heart`, speaker 3, by default). An unknown name returns HTTP 400 `unknown_voice`.
- Engine V2 matches skills by name on re-import: a changed budget or exclusion updates the existing skill in place, a replaced body leaves one active copy, identical imports write nothing, and locally edited, archived, and demoted skills keep their changes.
- Worker pins are held at Kimi Code 2.9.0, OpenCode v1.19.6 and v2.7.0, on shared Debian snapshot `20261219T084158Z`. A completed worker image push survives a lost BuildKit connection.

## Getting started

The browser-based onboarding console is the recommended setup path for beginners. It wraps the multi-tenant admin scripts and shows configuration, output, validation, and recovery guidance in one local interface. Run from the repository root. The demo needs no privileges; the doctor check and the real console need root/sudo

```bash
# 1. Look around safely — no tenants, no host changes
./lunarwing_mt_onboard_web/run.sh --demo

# 2. Check the host first
sudo ic/scripts/lunarwing-mt-admin.sh doctor

# 3. Start the real console
sudo ./lunarwing_mt_onboard_web/run.sh
```

Open the token-bearing URL it prints (normally `http://127.0.0.1:1969/?token=...`) and keep the process running until the workflow finishes.

You will need Python 3.10+, a GNU/Linux host running systemd or OpenRC, root or sudo, Docker or Podman, `jq`, `git`, and network access on first launch. See the [distribution-specific prerequisites](docs/guides/) and the [full GUI reference](lunarwing_mt_onboard_web/README.md).

Worth knowing before you provision:

- The gateway binds to `127.0.0.1` by default.
- New tenants enable Engine V2, SSH support, health checks, build, and start. DarkIRC, Gotify, external workers, and optional toolchains stay off until selected.
- Tenant users are **not** added to the docker/podman group: rootless podman (the multi-tenant default runtime) needs no group membership. Opting in (`--docker-group` / the console checkbox) is only for a tenant that must reach a shared rootful daemon socket — access to an unrestricted root-run daemon is host-equivalent.
- Blank XMPP fields assign `<tenant>@xmpp.localhost` and provision the bridge automatically.
- The onboarding server is a privileged local console for one trusted operator: no user accounts, no TLS. Keep it on loopback with token auth (real mode refuses non-loopback binding), use an SSH tunnel for remote admin, and treat session URLs and audit files as credentials.

Prefer the terminal? The [Python onboarding CLI](lunarwing_mt_onboard/README.md) and [direct mt-admin](docs/guides/MT-ADMIN-QUICKSTART.md) cover the same ground with exact flag-level control.

## Upgrades and migration

The GUI upgrade workflow wraps `upgrade-tenant`, accepting a branch, tag, or commit, with PostgreSQL backup and unit rendering on by default. Upgrades build candidate worker and sandbox images before stopping the tenant, refresh enabled worker containers after promotion, and retain previous image IDs for rollback. Rebuild the daemon, the XMPP bridge, and enabled WASM extensions as part of an upgrade: an installed extension is a separate artifact that does not move with the daemon binary, and `verify-extensions <tenant>` / `refresh-extensions <tenant>` tell you what is actually installed. A successful rollback does not mean the forward upgrade completed.

- **PostgreSQL migration V29.** Back up first. Adding the identity column and composite index takes an exclusive lock and rewrites `conversation_messages`. Keep V29 in the rollback build or restore a compatible backup, because a V28-only binary can reject the newer migration history at startup.
- **DarkIRC units.** Run `render-units <tenant>` on upgrade and rollback. mt-admin refuses to start a tenant whose unit is stale.
- **Recovery after a failed stop.** If `stop-tenant-for-upgrade` fails in the [upgrade wrapper](ic/scripts/upgrade-tenant.sh), check `mt-admin last-stop-phase <tenant>`. A confirmed pre-stop refusal leaves services untouched. After a partial or uncertain stop, the wrapper attempts an automatic restart only if `mt-admin last-build-stage <tenant>` reports `none` and the wrapper restores the previous checkout. Check the log for warnings about candidate image cleanup, checkout restoration, or changes left in the stash. Run `mt-admin status <tenant>` before retrying or recovering manually.

Moving a v1 tenant to v2 uses a staged Kawarimi export/import: rehearse on a separate v2 deployment, validate the restored tenant, and stop the old daemon and bridge before cutover when both sides share an XMPP identity. Bundles are AES-256 encrypted, and import mints fresh gateway and webhook tokens. Back up first and delete bundles after verification. The [Kawarimi adapter](hermes_kawarimi/README.md) also imports Hermes memory, conversations, credentials, skills, kanban history and workspace files into PostgreSQL tenants. Full-text search is available on commit. Embeddings depend on tenant configuration; Mem0 API reads require an approved endpoint and entity scope. Managed libSQL imports remain open under #1318. Runbooks: [machine migration](docs/ops/MT-MACHINE-MIGRATION.md), [legacy notes](docs/ops/MT-LEGACY-UPGRADE-NOTES.md).

## Development and testing

The Rust workspace lives under `ic/` (Rust 1.96.1, edition 2024). Its crates.io dependency closure is committed under `ic/vendor/` and source-replaced through Cargo; review the [vendoring rules](AGENTS.md#vendored-dependencies) before changing dependencies. On a resource-constrained host, cap Cargo at twelve CPUs/jobs and prefer `cargo check` over full debug builds (this is just an example and will entirely depend on your system):

```bash
cd ic
taskset -c 0-11 cargo fmt --all -- --check
taskset -c 0-11 cargo check -j12
taskset -c 0-11 cargo test -j12 -- --test-threads=12
```

More surfaces: [Rust and browser E2E](ic/tests/e2e/README.md) · [external worker harness](tests/README.md) · [testing guide](docs/guides/TESTING_GUIDE.md) · [XMPP harness](ic/testing/lunarwing-xmpp/README.md).

## Documentation

| Area | Reference |
| --- | --- |
| Architecture | [docs/architecture/](docs/architecture/) |
| Operator guides | [docs/guides/](docs/guides/) |
| Production operations | [docs/ops/](docs/ops/) |
| Security | [docs/security/](docs/security/) |
| Research | [docs/research/](docs/research/) |
| Release notes | [docs/releases/](docs/releases/) |
| Release review runbook | [docs/reviews/](docs/reviews/) |
| Known bugs and status | [docs/bugs/README.md](docs/bugs/README.md) |

## Project and community

LunarWing focuses on user freedom, self-hostable infrastructure, and open protocols. Read the [manifesto](MANIFESTO.md) for the philosophy and the [community guide](COMMUNITY.md) for how to participate.

[![Chat on IRC](https://img.shields.io/badge/IRC-%23lunarwing-00b0aa?style=for-the-badge&labelColor=000000)](https://web.libera.chat/?channel=#lunarwing)

LunarWing is fully funded and maintained by a thriving community of volunteers, ranging from individuals to small organizations. The LunarWing organization ensures project governance. This repository is [AGPL-3.0-or-later](LICENSE). Vendored third-party crates under ic/vendor/ keep their own licenses. The companion apps are licensed separately.
