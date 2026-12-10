# Multi-Tenant LunarWing Quickstart

`ic/scripts/lunarwing-mt-admin.sh` is the supported lifecycle boundary for LunarWing tenants on both systemd-user and OpenRC hosts. Use it for provisioning, build, start/stop/restart, status, ports, backup/restore, upgrades, workers, service rendering, and host-health installation.

Do not substitute bare system-bus `systemctl` or hand-written `rc-service` commands for tenant lifecycle. On systemd hosts, tenant services run in the tenant account's user manager; on Gentoo they are OpenRC services managed through the same MT admin interface.

On Linux, mt-admin fills an unset `SANDBOX_NETWORK` with `proxy-enforced` and
preserves existing values when re-rendering, including legacy advisory `proxy`.
See [network tiers and default allowlist](../../ic/src/NETWORK_SECURITY.md).

For per-tenant instructions and identity editing, use the gateway's
**Settings → System Prompt** panel. See [Tenant System Prompts](TENANT-SYSTEM-PROMPTS.md)
for source files, preview semantics, and the Engine V2 restart/new-conversation
activation procedure.

## 1. Install Host Prerequisites

Required for the core MT flow:

- root or sudo access;
- Bash, coreutils, jq, git, curl, and Python 3;
- rootless Podman (preferred) or rootful Docker for tenant PostgreSQL and workers;
- the distribution's supported init system: systemd or OpenRC.

MT admin runs `pg_dump` and `pg_restore` inside the tenant's PostgreSQL
container; no host PostgreSQL client package is needed for backup or restore.

Optional components add requirements:

- WeeChat, tmux, and Python `aiohttp` for the WeeChat relay/adapter;
- the LunarVision sidecar image, which includes Tesseract (no host install needed);
- the approved DarkFi build prerequisites for DarkIRC;
- worker-specific container images and credentials;
- `nftables` (the host `nft` command) for external-worker egress enforcement.
  The distribution guides include it in their runtime and one-shot installs.

Use the current distribution guide:

- [`DEBIAN_PACKAGE_LIST.md`](DEBIAN_PACKAGE_LIST.md)
- [`UBUNTU_PACKAGE_LIST.md`](UBUNTU_PACKAGE_LIST.md)
- [`FEDORA_PACKAGE_LIST.md`](FEDORA_PACKAGE_LIST.md)
- [`ARCHLINUX_PACKAGE_LIST.md`](ARCHLINUX_PACKAGE_LIST.md)
- [`GENTOO_PACKAGE_LIST.md`](GENTOO_PACKAGE_LIST.md)

MT admin installs a tenant-local Rust toolchain when needed, so a host-level rustup installation is not required merely to add a tenant.

For Podman, the default tenant PostgreSQL image is fully qualified and
digest-pinned; it does not need short-name resolution. If you set
`LUNARWING_MT_PG_IMAGE`, prefer a fully qualified reference there too.

Local LunarVision and LunarVoice image builds still use the short base-image
names `rust` and `debian`. Before building either sidecar, verify that Podman's
shipped short-name aliases map them to `docker.io/library/rust` and
`docker.io/library/debian`, or configure equivalent approved resolution if the
aliases are absent. This matters during `add-tenant` when a local LunarVision
image is missing, and when building or installing LunarVoice. Do not rely on an
interactive registry choice during unattended setup.

## 2. Check the Host

From the repository root:

```bash
sudo ic/scripts/lunarwing-mt-admin.sh doctor
```

Resolve failures for components you intend to use. A missing port registry before the first tenant is expected; MT admin creates it. Missing optional worker images are not core-daemon failures.

Do not install Python packages into an externally managed system interpreter with `--break-system-packages`. Use distribution packages or the component's virtual environment.

## 3. Add a Tenant

Run the script from the checkout and branch that the tenant should follow:

```bash
sudo ic/scripts/lunarwing-mt-admin.sh add-tenant example-tenant \
  --tensorzero-url 'https://tensorzero.example.com'
```

The LLM endpoint is required: without `--tensorzero-url` or `--llm-base-url`,
and with no fleet default set, `add-tenant` aborts before it creates any tenant
state (details below).

Useful opt-ins and opt-outs include:

```bash
# Add the tenant user to the docker/podman group (explicit opt-in — see note)
sudo ic/scripts/lunarwing-mt-admin.sh add-tenant example-tenant --docker-group \
  --tensorzero-url https://tensorzero.example.com

# Enable the per-tenant TensorZero proxy (upstream is REQUIRED — see below)
sudo ic/scripts/lunarwing-mt-admin.sh add-tenant example-tenant --enable-proxy \
  --tensorzero-url https://tensorzero.internal.example:7070

# Enable the per-tenant DarkIRC daemon and adapter
sudo ic/scripts/lunarwing-mt-admin.sh add-tenant example-tenant --enable-darkirc \
  --tensorzero-url https://tensorzero.example.com

# Import eligible study notes at first boot and enable additive refresh.
# The shared Study Notes MCP is read-only.
sudo ic/scripts/lunarwing-mt-admin.sh add-tenant example-tenant --with-study-mcp \
  --tensorzero-url https://tensorzero.example.com

# Skip automatic WeeChat relay bootstrap
sudo ic/scripts/lunarwing-mt-admin.sh add-tenant example-tenant --no-weechat-bootstrap \
  --tensorzero-url https://tensorzero.example.com
```

`--docker-group` exists for one case only: a tenant that must reach a shared
**rootful** container daemon socket (for example a root Docker daemon's
`/var/run/docker.sock` — access to an unrestricted root-run daemon is
host-equivalent, so it is never added by default). Rootless podman, the
multi-tenant default runtime, needs no group membership at all; sandbox and
worker containers run fine without it.

Since v2.1.6.0 (WI#330) `add-tenant` requires an explicit tenant LLM endpoint
and there is **no built-in default**: pass `--tensorzero-url <url>` (or set the
fleet `LUNARWING_MT_TENSORZERO_URL`) for the proxy path, or
`--llm-base-url <url>` (or set the fleet `LUNARWING_MT_LLM_BASE_URL`) for a
direct non-proxy endpoint. A missing endpoint
aborts provisioning before any tenant state exists; host-loopback and overlay
MagicDNS addresses are rejected for workers (they are unreachable from worker
containers), a rendered env never carries the baked `.invalid` placeholder
(mt-admin dies at render time when an enabled worker has no container-reachable
URL), and a hand-started container without `<WORKER>_BASE_URL` refuses to start
on the placeholder naming the environment variable to fix. `upgrade-tenant` backfills
inheritable endpoints for workers that support them before rebuilding.
LunarDepth requires an explicit route (base URL, model, and a key file or the
explicit unauthenticated-gateway opt-in); it does not inherit the daemon's route.

For knowledge-store seeding details (what is imported, the one-shot safety
invariants, opt-outs, and verification), see
[`TENANT_KNOWLEDGE_SEED.md`](TENANT_KNOWLEDGE_SEED.md).

Combine required flags in one reviewed command; examples above are illustrative, not instructions to create the same tenant repeatedly. Use `ic/scripts/create-tenant.sh` when the full convenience flow is desired; see [`CREATE_TENANT_NEW_SCRIPT.md`](CREATE_TENANT_NEW_SCRIPT.md).

Provisioning creates the OS account, protected tenant environment, PostgreSQL container, source checkout, state/log/run directories, port-registry entries, and init-appropriate service definitions. It does not justify reading or publishing the generated environment values.

## 4. Understand Ports

Each tenant receives a ten-port primary block in the `10000` range and a mirrored extended block in the `20000` range. The registry at `/etc/lunarwing/ports.json` is the source of truth.

Primary names currently cover gateway, HTTP webhook, XMPP bridge API, PostgreSQL, optional proxy, WeeChat relay, orchestrator, reserved legacy worker slots, Pebble WSS, and WeeChat adapter. Extended names cover additional workers, health listeners, LunarVision, DarkIRC, and other managed services.

Do not hardcode offsets in external health tooling. Query MT admin/registry names, especially `vision_service` and `vision_health` for OCR. Never force a multi-tenant LunarVision check to `127.0.0.1:8088`.

Inspect allocated tenants without exposing secrets:

```bash
sudo ic/scripts/lunarwing-mt-admin.sh list-tenants
```

## 5. Build and Install

Long builds should run in `tmux`:

```bash
tmux new-session -s lunarwing-tenant-build
sudo ic/scripts/lunarwing-mt-admin.sh build-tenant example-tenant --with-wasm
sudo ic/scripts/lunarwing-mt-admin.sh install-wasm example-tenant
```

MT admin serializes tenant builds to avoid concurrent memory pressure. `--with-wasm` builds current registry channel/tool sources; `install-wasm` publishes the resulting artifacts and capability sidecars into the tenant state directories. On a fresh install, it assigns ownership to the tenant before patching WeeChat's generic capability ports to the allocated tenant ports; a separate `start-tenant` is not required for that patch. `install-wasm` also writes the installed-artifact provenance record; after an upgrade or when an extension may be stale, `verify-extensions <tenant>` proves every installed artifact against its build release, source commit and registry baseline, and `refresh-extensions <tenant>` rebuilds and reinstalls it even when no source changed (see [EXTENSION-ARTIFACT-REFRESH.md](EXTENSION-ARTIFACT-REFRESH.md), including the opt-in periodic refresh on the maintenance tick).

Build optional shared components before starting tenants that require them:

```bash
sudo ic/scripts/lunarwing-mt-admin.sh build-darkirc
sudo ic/scripts/lunarwing-mt-admin.sh build-pebble-worker
sudo ic/scripts/lunarwing-mt-admin.sh build-opencode-worker
sudo ic/scripts/lunarwing-mt-admin.sh build-opencode2-worker
sudo ic/scripts/lunarwing-mt-admin.sh build-kimi-worker
sudo ic/scripts/lunarwing-mt-admin.sh build-vision-sidecar
```

Since v2.1.3.0 (WI#223) new tenants default to `SANDBOX_IMAGE=lunarwing-sandbox:latest` with `SANDBOX_RUNTIME=podman` and `SANDBOX_AUTO_PULL=false`. `add-tenant` builds the managed generic sandbox image (from `ic/docker/sandbox.Dockerfile`, including the WI#537 pinned Python development suite) into the admin store and distributes it into a rootless tenant's store automatically. It compares the image's input label with the Dockerfile and resolved Debian snapshot, so an existing but stale tag is rebuilt while an unchanged one is reused. If provisioning failed or the image was later removed, rebuild and redistribute it explicitly (the optional tenant name selects that tenant's configured runtime):

```bash
sudo ic/scripts/lunarwing-mt-admin.sh build-sandbox-image [tenant]
```

`start-tenant` reconciles the tenant-side image before daemon startup and skips distribution when the admin and tenant image IDs match. `upgrade-tenant` uses the same digest gate and builds a candidate before stopping the tenant. A changed candidate is promoted only after a successful build; a failed candidate leaves the previous image active, warns with a recovery command, and does not abort the rest of the upgrade. The default is `--sandbox-image auto`; use `always` to force a candidate or `never` to leave the admin image untouched. Custom-image and legacy tenants are not changed.

For both add and upgrade, mt-admin verifies the tenant revision as the tenant user, then archives `ic/docker/` from the operator checkout at that revision into a private root-owned directory. The digest and build use only that archive. A dirty, unknown, or off-release tenant source is refused without replacing the current image; root never builds the tenant-writable working tree.

The managed `latest` tag is shared per runtime admin store. One tenant's upgrade can therefore update every managed Docker tenant on that host; other rootless Podman tenants receive the new image at their next `start-tenant`. Use a custom `SANDBOX_IMAGE` when a tenant must stay on a fixed image. See [`../ops/WORKER-CONTAINERS.md`](../ops/WORKER-CONTAINERS.md) for rollback and shared-tag details and [`../ops/TROUBLESHOOTING-HALF-BROKEN-TENANT-UPGRADE.md`](../ops/TROUBLESHOOTING-HALF-BROKEN-TENANT-UPGRADE.md) for image-store diagnosis.

On Podman hosts, the **admin-store image build** uses `--network=host` so its Debian package installation can resolve DNS even where Podman's default build bridge cannot. This applies only to the trusted, repository-owned Dockerfile during image construction; it does not change tenant sandbox execution networking (`SANDBOX_NETWORK`) or the Docker fallback build.

Run only the builds selected for the deployment. Nanocode is retired; its registry slots remain reserved for compatibility but it is not a runnable worker.

## 6. Start and Verify

```bash
sudo ic/scripts/lunarwing-mt-admin.sh start-tenant example-tenant
sudo ic/scripts/lunarwing-mt-admin.sh status example-tenant
sudo ic/scripts/lunarwing-mt-admin.sh doctor
```

If the tenant uses external workers, run `worker-readiness example-tenant` as
a separate check. It exits nonzero if an enabled lane lacks a WSS port or the
port does not answer. OpenRC lanes marked stopped are skipped. `start-tenant`
reports those readiness failures as warnings. `LUNARWING_MT_WORKER_READY_WAIT_SECS`
caps the polling window. It defaults to `120`, the lanes' own
`TimeoutStartSec=120` start budget, so a split lane that legitimately takes
time to bind is not reported dead; only the part of that budget the bridge has
left is polled, and set `0` for one immediate probe.
A successful result confirms the listener check only. Verify job connectivity
with a disposable job on the configured lane.

The exact service graph depends on selected features. Core LunarWing, PostgreSQL, XMPP, optional proxy, WeeChat, adapter, DarkIRC, LunarVision, orchestrator, and workers must not be summarized as a fixed service count.

### XMPP bridge identity after a rebuild (WI#1091)

A bridge process that outlives a rebuild of its own path keeps the old inode,
so `/proc/<pid>/exe` renders the path with a ` (deleted)` suffix while
`realpath -e` on the same path resolves the new file. `start-tenant` and
`upgrade-tenant` therefore compare the running executable with the file on disk
by device and inode, never by path string: stripping the suffix would bless a
superseded binary, and a path comparison can never hold in exactly the window
this check exists to police.

When the init-managed bridge child is the sole listener on the bridge port and
its executable is measured as stale, `start-tenant` restarts the bridge unit
**before** the stack is started — `start` on an already-running unit is a
no-op, so only a restart replaces the stale child — and then re-measures it.
That repair is enforced, not best-effort: if the replacement cannot be
positively confirmed (a no-op or failed restart, or a rebuild that landed in
between), the start is refused with
`is still running a stale executable after the repair attempt` and the daemon
is stopped, rather than leaving it polling a bridge that may still be the
superseded build. Recover with `restart-tenant <name>`.

A foreign process holding the port is a different diagnosis and is never
repaired by restarting the unit, because a restart cannot dislodge it. The
post-start check still fails such a start and stops the daemon; its failure
line names which case applied (`is running a replaced executable`,
`is not running the on-disk executable`, `is listening under pid …, not the
init-managed pid`, or `did not answer its authenticated status endpoint`).
Identity that cannot be read at all is reported as unavailable and fails
closed; it is never treated as proof of staleness and never authorizes a
restart.

On rootless-podman hosts, a tenant can start failing with `cannot re-exec process to join the existing user namespace` (WI#142 — stale userns pairing after tenant churn; see [`../bugs/BUG-workload-scope-podman-userns.md`](../bugs/BUG-workload-scope-podman-userns.md)). Repair through MT admin rather than manual `podman system migrate` as root:

```bash
sudo ic/scripts/lunarwing-mt-admin.sh fix-podman-userns example-tenant
```

The command probes first and is a no-op on a healthy pairing; on the join signature it stops the tenant, cleans stale `pause.pid` state, runs `podman system migrate` as the tenant user, and restarts with health-gated sidecar recreation.

If a component fails, keep using MT admin to inspect the tenant and then read the init-appropriate logs. Do not bypass a failed `start-tenant` by manually starting a partial OpenRC or systemd graph; either fix/disable the failing optional component through supported configuration or rerender/reconcile the tenant.

For an authenticated gateway login, obtain the tenant token in a private terminal:

```bash
sudo ic/scripts/lunarwing-mt-admin.sh tokens example-tenant
```

Do not capture that output in shared logs. The gateway binds to the tenant's registry `gateway` port on loopback by default. Use an SSH tunnel or an approved tunnel provider for remote access.

### TUI access for a desktop user

Wingtip (`tui/`) runs as a desktop user, who owns the microphone, clipboard and Hex session but cannot read tenant env files, sockets or tokens. Give that user access to one tenant gateway with `tui-access`; `tokens` stays the web-login path.

```bash
# Dedicated, revocable client token; refused (nothing written) unless the running
# daemon lists client_tokens in GET /api/chat/capabilities (today's daemons do not)
sudo ic/scripts/lunarwing-mt-admin.sh tui-access example-tenant --for-user desktop-user --expires-in-days 90
# Stopgap for daemons that predate client tokens: copy the master token (warned)
sudo ic/scripts/lunarwing-mt-admin.sh tui-access example-tenant --for-user desktop-user --use-master-token
# Invalidate every copy of the master token and restart the tenant
sudo ic/scripts/lunarwing-mt-admin.sh rotate-gateway-token example-tenant
# Registered client-token labels and dates (never tokens or digests)
sudo ic/scripts/lunarwing-mt-admin.sh tui-access example-tenant --list
# Remove one user's access
sudo ic/scripts/lunarwing-mt-admin.sh tui-access example-tenant --for-user desktop-user --revoke
```

- **Desktop file.** A grant writes `~desktop-user/.config/wingtip/tenants/example-tenant.json` (0600, owned by `desktop-user`, in 0700 directories) with the gateway URL, `tenant_uid` and the token. Root writes it as `desktop-user` and refuses a symlinked path component or destination. Nothing prints a token or a digest.
- **Who.** `--for-user` is required (no `$SUDO_USER` default); root, accounts below `UID_MIN` and tenant accounts are refused.
- **Client tokens (default).** The grant first reads `GET /api/chat/capabilities` with the master token (loopback URL and listener-owner rules as for the probe) and refuses, writing nothing, unless the daemon lists the `client_tokens` feature (today's daemons do not); when the gateway is down or the owner check fails, support is undetermined and the grant proceeds with a printed reason. It then mints a token and registers only its SHA-256 under the label `tui:<user>` in `/home/<tenant>/lunarwing/state/gateway-client-tokens.json` (0600, owned by the tenant). The current daemon does not read that registry. The planned client-token loader is tracked as Wingtip milestone M2b. Client-token mode is refused when the tenant env sets `GATEWAY_CLIENT_TOKENS_FILE` to `none` or to another file, or when `LUNARWING_BASE_DIR` is not the tenant state directory. The registry is read as the tenant and only if the daemon would load it too: a regular file with one link, owned by the tenant, without group or other access, at most 64 KiB; a symlink, FIFO, hard link, looser mode or larger file is refused and left unchanged, and a grant never writes a registry over 64 KiB.
- **Master token (stopgap).** `--use-master-token` copies `GATEWAY_AUTH_TOKEN` and records `token_kind: "master"`. It works with today's daemons but carries full gateway API access and is revocable only by `rotate-gateway-token <tenant>`, which also invalidates the web login, the worker token fallback and the DarkIRC and Brave key uploads. `--expires-in-days` is refused with it. It also removes an earlier `tui:<user>` client-token entry from the registry (reported as `removed:`), so a superseded client token cannot come back to life after `upgrade-tenant`; a registry that cannot be rewritten only produces a warning, because the master token does not use it.
- **URL.** A tenant bound to `0.0.0.0`, `::` or `localhost` gets `http://127.0.0.1:<gateway port>`; `::1` becomes `[::1]`; a specific address is kept (with a clear-text warning). `--url-host <ip>` overrides. DNS names are refused because the client cannot verify their listener owner locally; use `localhost` or an IP literal.
- **Verification.** `GET /api/health` without the token, then up to four `GET /api/gateway/status` probes 2 s apart with the token in a `curl -K` config (never argv). The token goes only to a loopback URL (`127.x.y.z` as a plain dotted quad, or `[::1]`) and only while `/proc/net/tcp` and `tcp6` show the gateway port held by the tenant uid alone, with one of its listeners on the URL's address, its wildcard (`0.0.0.0`, `::`) or its v4-mapped form. A tenant listening on `127.0.0.5` does not cover `--url-host 127.0.0.1`, nor an IPv4 socket `[::1]`. `--no-verify` skips the probes.
- **Exit status.** 0: done, also when the gateway is down or the owner check fails (warned, token not sent, files kept, client-token support undetermined). 1: refused, including a client grant against a daemon that does not list `client_tokens`, or a `--revoke` whose tenant-side step failed. 2: files written, but the daemon rejected the token after 4 probes although the grant was allowed to proceed; re-run the grant (it rotates the digest and re-checks support) or re-grant with `--use-master-token`.
- **Rotation and revocation.** Re-running the grant rotates: the digest for the same label is replaced atomically and the desktop file is rewritten. `--revoke` removes the tenant-side entry first, then the desktop file. If a desktop file is removed without a corresponding client-token registry entry being removed, it warns that the file may have held the master token, which stays valid until `rotate-gateway-token`; a confirmed client-token revocation does not suggest an unnecessary master-token rotation. Neither side blocks the other: when the desktop home is missing, owned by another uid or path-unsafe, the tenant-side entry is still removed and the report says to delete `~<user>/.config/wingtip/tenants/<tenant>.json` by hand; when the registry is refused, the desktop file is still removed and the command exits 1. A second `--revoke` is a no-op. `rotate-gateway-token <tenant>` replaces `GATEWAY_AUTH_TOKEN` atomically (tenant-side writer, 0600), restarts a running tenant and prints which consumers now hold a stale copy; re-grant the TUI users who keep access.
- **Hygiene.** Keep `~/.config/wingtip/tenants/` out of dotfile sync and backups; 90-day expiry is recommended on laptops, and until a daemon enforces the registry's `expires_at` it is honoured by the TUI alone.

## 7. WeeChat Relay

Fresh tenants bootstrap WeeChat's version-4 `api` relay automatically when dependencies are present. The bootstrap:

- binds to the tenant's loopback `weechat` port;
- stores `${env:RELAY_PASSWORD}` literally in `relay.conf`;
- passes only the resolved relay password through protected `env/weechat.env`;
- preserves and refuses to overwrite a non-empty existing WeeChat configuration;
- renders the WeeChat and adapter dependency chain for systemd-user or OpenRC.

Recover a skipped/failed bootstrap with:

```bash
sudo ic/scripts/lunarwing-mt-admin.sh configure-weechat-relay example-tenant
sudo ic/scripts/lunarwing-weechat-preflight.sh example-tenant
sudo ic/scripts/lunarwing-mt-admin.sh restart-tenant example-tenant
```

Rotate an already-configured relay password with
`sudo ic/scripts/lunarwing-mt-admin.sh rotate-relay-password example-tenant`.
On an older tenant, first run `render-units example-tenant` from the updated checkout
so the shared credential start barrier is installed. Rotation briefly stops and
restarts the running WeeChat, adapter, and daemon; it preserves the literal
environment expression in `relay.conf` and refuses mismatched existing env
credentials. Run the preflight afterward. Since WI#577, the non-empty managed
`RELAY_PASSWORD` also wins over a stale per-owner store secret in channel setup
and per-callback authentication; the store is only the fallback.

For architecture, service details, and upgrades, read [`../ops/WEECHAT-SERVICES.md`](../ops/WEECHAT-SERVICES.md) and the [WeeChat relay guide](lunarwing_weechat_wss/README.md).

## 8. Day-to-Day Operations

```bash
sudo ic/scripts/lunarwing-mt-admin.sh status example-tenant
sudo ic/scripts/lunarwing-mt-admin.sh doctor
sudo ic/scripts/lunarwing-mt-admin.sh restart-tenant example-tenant
sudo ic/scripts/lunarwing-mt-admin.sh backup-tenant example-tenant
sudo ic/scripts/lunarwing-mt-admin.sh render-units example-tenant
sudo ic/scripts/lunarwing-mt-admin.sh patch-env example-tenant
```

`render-units` reconciles generated systemd-user/OpenRC definitions after source updates. `patch-env` fills current managed values without licensing manual secret inspection.

On OpenRC hosts still carrying legacy per-tenant TensorZero proxy units (`/etc/init.d/lunarwing-proxy-<tenant>` rendered before WI#376), neutralize the whole fleet at once (v2.1.6.0, WI#376):

```bash
sudo ic/scripts/lunarwing-mt-admin.sh render-units --all-proxies
```

Until that sweep succeeds, the OpenRC dispatch guard exempts only `help` (including `--help` and `-h`), `upgrade-tenant`, `reinstall-health-library`, and `render-units --all-proxies` itself. Other commands refuse up front (exit 1, `error: OpenRC proxy migration required; refusing <command>`; `writers-active` exits 2 = unknown) and name the sweep command. Only a positively detected systemd host skips the file-only legacy-unit guard (internally the OpenRC service/update wrappers return 125 for a refusal, never a service state). The sweep is file-only (legacy units are archived under `$LUNARWING_MT_OPENRC_PROXY_BACKUP_DIR`, default `/var/lib/lunarwing/openrc-proxy-backups`; services are not restarted) and stops on an unregistered or symlinked proxy unit, or on an unsafe archive dir (a symlinked path component, a location inside `init.d`, or an existing directory that is not a non-symlink dir owned by root with mode 0700) — move that file outside `init.d` by hand (or fix the archive dir) and retry. In the same maintenance window update `tensorzero-proxy-configurations/lunarwing-proxy.py` in every proxy tenant's checkout before anything restarts the tenant, then restart through mt-admin (see [`../ops/MULTITENANCY-PRODUCTION.md`](../ops/MULTITENANCY-PRODUCTION.md)).

Use the worker lifecycle commands for one worker rather than restarting the entire tenant when possible:

```bash
sudo ic/scripts/lunarwing-mt-admin.sh restart-worker example-tenant pebble
sudo ic/scripts/lunarwing-mt-admin.sh restart-worker example-tenant opencode
sudo ic/scripts/lunarwing-mt-admin.sh restart-worker example-tenant kimi
sudo ic/scripts/lunarwing-mt-admin.sh restart-worker example-tenant opencode2
sudo ic/scripts/lunarwing-mt-admin.sh restart-worker example-tenant lunardepth
```

### Runtime estimation (optional, advisory)

New tenants are **observation-only**: each tenant daemon calibrates per-user,
per-tool runtime models in memory and shows nothing. These settings live in the
tenant's `env/lunarwing.env`, are read once at startup, and never change
approval policy, gate expiry, timeouts, scheduling or budgets. Restart the
tenant with `restart-tenant` after editing them, and expect learned models to
start over each restart.

```bash
# Approval hints and job/mission timing display (default: observe only)
LUNARWING_TOOL_ESTIMATES=1
# Display gating by canonical tool name; suppressed names keep recording.
LUNARWING_TOOL_ESTIMATES_CATEGORIES=http,-web_search
# Bounded held-out evaluation trace (owner-only /api/estimates/evaluation)
LUNARWING_TOOL_ESTIMATES_TRACE=1
# Daemon-wide LLM logical-call timing; on unless set to 0
LUNARWING_LLM_TIMINGS=0
```

`LUNARWING_TOOL_ESTIMATES=0` disables recording and hints entirely. The
read-only `GET /api/estimates` route shows the authenticated caller's models;
its aggregate subroutes require the owner token. None adds a listener;
hints appear only after a five-sample warmup. Enable hints per tenant only after
that tenant passes the held-out evaluation in
[`WI191_PERFORMANCE_EMA_INTEGRATION.md`](../plans/WI191_PERFORMANCE_EMA_INTEGRATION.md).
Full semantics: [`../ops/TENANT-CONFIGURATION.md`](../ops/TENANT-CONFIGURATION.md)
and [`../../ic/src/estimation/README.md`](../../ic/src/estimation/README.md).

### Port drift pre-flight

`ic/scripts/lunarwing-port-drift-preflight.sh` (WI#509) generalizes the WeeChat preflight's env-vs-registry comparison to every service whose port lands in a rendered file. It is read-only, covers both init systems, and never prints secret values (env content is reduced to a port, a host token, or a strict loopback URL before display). A listener or URL host that is not `127.0.0.1` is a FAIL — a non-loopback bind is the WI#357 self-exposure class, not a warning:

```bash
sudo ic/scripts/lunarwing-port-drift-preflight.sh          # every tenant
sudo ic/scripts/lunarwing-port-drift-preflight.sh example-tenant  # one tenant
```

It cross-checks `lunarwing.env` (gateway/http/orchestrator/coord_admin/adapter/worker WSS ports, the XMPP/relay/adapter/darkirc/vision/voice URLs, and the `DATABASE_URL` port), `xmpp-bridge.env`'s `XMPP_BRIDGE_BIND`, `proxy.env` plus the rendered proxy unit's `--port` on either init, `darkirc-adapter.env` and `darkirc_config.toml` for darkirc tenants, and every systemd Quadlet's `PublishPort` host ports. A wrong *existing* port is a FAIL, except for `COORD_ADMIN_PORT`: its mismatch is a WARN because even a full re-render preserves an explicit value. A missing value is a WARN (the next render back-fills it); a missing Quadlet is INFO (OpenRC and rootful Docker hosts legitimately have none). Non-loopback Quadlet `PublishPort`s (including a host-less `PORT:CONTAINER` mapping) and proxy `--bind` values are FAILs too. Run it after manual env edits, restores, or partial upgrades, and resolve FAILs before restarting. The WeeChat relay credential checks stay in `lunarwing-weechat-preflight.sh`. `upgrade-preflight.sh` invokes this verifier per tenant as a non-fatal note, so drift is surfaced during an upgrade assessment without changing its STOP/GO verdict.

For init-agnostic diagnostics, prefer the read-only inspection verbs over raw `psql`/`ps`/`pgrep` against tenant state (WI#268):

```bash
sudo ic/scripts/lunarwing-mt-admin.sh psql example-tenant -c 'SELECT ...'
sudo ic/scripts/lunarwing-mt-admin.sh daemon-pid example-tenant
sudo ic/scripts/lunarwing-mt-admin.sh worker-listeners example-tenant
sudo ic/scripts/lunarwing-mt-admin.sh worker-egress example-tenant
```

`psql` runs inside the tenant's own PostgreSQL container and is for SELECTs and fingerprints only — database rows can be secret-bearing. `daemon-pid` prints the PID of the process that actually loaded the tenant env, validated as tenant-owned (on OpenRC it reads OpenRC's `child_pid` record, never the supervise-daemon pidfile); a non-zero exit means the PID could not be resolved and must be treated as *uninspected*, never as evidence. `worker-listeners` (v2.1.6.0, WI#357) is the read-only worker-exposure audit: it lists listening sockets inside the tenant's running worker containers from the host side and fails on any bind or published port mapping outside the loopback contract. `worker-egress` (WI#424) separately inspects the per-tenant network, DNS/static hosts, container attachment, and live nftables reject policy; it is read-only and does not repair an unsafe configuration. Both enforce the rule that workers must never self-expose; see [`../ops/WORKER-CONTAINERS.md`](../ops/WORKER-CONTAINERS.md). The original operator procedure and Engine V2 prompt-overlay audit that motivated the first two verbs are in the [v2.1.4.0 audit record](../ops/history/v2.1.4.0_WORK_ITEM_268_PROMPT_OVERLAY_AUDIT.md).

## 9. Backup, Restore, Upgrade, and Remove

Create guarded tenant database backups through MT admin:

```bash
sudo ic/scripts/lunarwing-mt-admin.sh backup-tenant example-tenant
sudo ic/scripts/lunarwing-mt-admin.sh list-backups example-tenant
```

Restore is destructive to the tenant database and requires the tenant daemon stopped, the tenant's PostgreSQL running, plus explicit `--yes`. `stop-tenant` stops PostgreSQL too, so start it alone with `start-pg` before restoring:

```bash
sudo ic/scripts/lunarwing-mt-admin.sh stop-tenant example-tenant
sudo ic/scripts/lunarwing-mt-admin.sh start-pg example-tenant
sudo ic/scripts/lunarwing-mt-admin.sh restore-tenant example-tenant /absolute/path/backup.dump --yes
sudo ic/scripts/lunarwing-mt-admin.sh start-tenant example-tenant
```

Use `upgrade-tenant` only with a reviewed target ref and a clean tenant checkout. Run it in `tmux`; it performs backup, fetch/checkout, build, service rendering, environment reconciliation, and restart under lifecycle locking. The default `--sandbox-image auto` also refreshes a managed sandbox image only when its Dockerfile/snapshot digest changed; `always` forces a build and `never` skips it. Every tenant cargo build runs `ic/scripts/vendor-artifact-guard.sh` first, which cleans vendored crates that were patched in place since the tenant's last build (cargo never re-checks vendored sources). The first guarded upgrade of an existing tenant therefore rebuilds rig-core once.

```bash
sudo ic/scripts/lunarwing-mt-admin.sh upgrade-tenant example-tenant \
  --target <reviewed-ref> --sandbox-image auto
```

Removing a tenant without `--purge` retains recoverable data according to MT admin policy. `--purge` is irreversible:

```bash
sudo ic/scripts/lunarwing-mt-admin.sh remove-tenant example-tenant
# destructive; use only after backup and explicit review:
sudo ic/scripts/lunarwing-mt-admin.sh remove-tenant example-tenant --purge
```

## 10. Production Checklist

- [ ] MT admin `doctor` passes for selected host components.
- [ ] MT admin `status <tenant>` reports the tenant service graph healthy.
- [ ] MT admin `worker-readiness <tenant>` passes when external workers are enabled.
- [ ] Protected environment and secret files retain restrictive ownership/modes.
- [ ] Gateway and webhook authentication are enabled.
- [ ] Desktop TUI access is granted with `tui-access`, never by copying `tokens` output.
- [ ] systemd-user or OpenRC service graph matches the host.
- [ ] PostgreSQL backup and restore were rehearsed.
- [ ] Worker, channel, tunnel, and OCR ports come from the registry.
- [ ] WeeChat relay and adapter pass preflight when enabled.
- [ ] Port drift pre-flight passes (env files and rendered units match the registry).
- [ ] DarkIRC contacts use the typed exchange/fingerprint workflow when enabled.
- [ ] Host health pipeline is installed through MT admin and discovers every tenant.
- [ ] [`TESTING_GUIDE.md`](TESTING_GUIDE.md) checks pass or have explicit reviewed deferrals.
