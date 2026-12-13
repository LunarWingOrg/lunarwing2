# LunarWing

## What is LunarWing?

LunarWing is a self-hosted, privacy-focused AI agent runtime written in Rust. It connects agents to open communication protocols, extensible tools, persistent memory, and infrastructure you control. Security boundaries, approvals, secret handling, and recoverable operation are part of the platform, not deployment afterthoughts.

<p align="center">
  <img src="docs/assets/branding/lunarwing-overview.jpg" alt="LunarWing" width="1400">
</p>

## Quick links

- [Website](https://lunarwing.org/) · [Blog](https://blog.lunarwing.org/)
- [Documentation index](docs/README.md)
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

Moving a v1 tenant to v2 uses a staged Kawarimi export/import: rehearse on a separate v2 deployment, validate the restored tenant, and stop the old daemon and bridge before cutover when both sides share an XMPP identity. Bundles are AES-256 encrypted, and import mints fresh gateway and webhook tokens. Back up first and delete bundles after verification. Runbooks: [machine migration](docs/ops/MT-MACHINE-MIGRATION.md), [legacy notes](docs/ops/MT-LEGACY-UPGRADE-NOTES.md).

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
