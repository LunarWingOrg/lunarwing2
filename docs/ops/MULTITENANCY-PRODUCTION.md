# Production Multi-Tenant Deployment

This document describes the production multi-tenant system managed by `ic/scripts/lunarwing-mt-admin.sh`. Each tenant is a real OS user with its own repo clone, build artifacts, services, PostgreSQL container, TensorZero proxy, and XMPP bridge.

## Overview

The admin script runs as root and handles:

1. **OS user creation** with `loginctl enable-linger` (systemd) or system-level services with `User=` directives (OpenRC/Gentoo)
2. **Port allocation** from a centralized registry at `/etc/lunarwing/ports.json`
3. **Per-user repo clone** and sequential builds (flock-serialized to avoid OOM)
4. **Per-user PostgreSQL container** (Docker or Podman)
5. **Per-user TensorZero proxy** on its own port
6. **Per-user XMPP bridge** with its own JID
7. **Service unit generation** for systemd (user-level) or OpenRC (system-level)

> **Proxy opt-in (v1.1.9+):** The TensorZero proxy is opt-in as of v1.1.9. Use `--enable-proxy` on `add-tenant` to provision it. Without it, the daemon connects directly to the upstream LLM endpoint (`TENSORZERO_URL`). Existing tenants are unaffected until their units are re-rendered.

## Full Run Walkthrough

Step-by-step commands to set up a fresh multi-tenant deployment from scratch. Run all commands from the repo root (`/home/sun/lunarwing`).

### Step 1: Verify dependencies — and pick the container runtime

```bash
sudo ic/scripts/lunarwing-mt-admin.sh doctor
```

Fix any `[FAIL]` items before proceeding.

> **Boxes with both docker and podman installed:** auto-detection prefers
> docker, so pick your runtime explicitly ONCE before adding tenants — it is
> persisted machine-wide and no later command needs the env var:
>
> ```bash
> sudo env LUNARWING_CONTAINER_RUNTIME=podman ic/scripts/lunarwing-mt-admin.sh doctor
> ```
>
> Doctor's `[info] container runtime: podman (saved — /etc/lunarwing/container-runtime)`
> line confirms it stuck. A podman-only (or docker-only) box needs nothing —
> auto-detect resolves correctly. To change later, run any command with the
> env var again (it overwrites), or `sudo rm /etc/lunarwing/container-runtime`
> to return to auto-detect.

### Step 2: Add tenants

Add all tenants at once. Names are comma-separated and will be lowercased automatically.

```bash
sudo ic/scripts/lunarwing-mt-admin.sh add-tenants "Ruffles,Miyuki,Sparkie,Starforce"
```

> **Optional services are explicit selections.** Add `--enable-proxy` or
> `--enable-darkirc` to provision those sidecars. Add `--with-pebble`,
> `--with-opencode`, or `--with-kimi` to select workers for these tenants.
> Building a shared worker image does not select that worker. Re-running
> `add-tenant <name>` with one of these flags enables it for an existing tenant;
> omitting a flag never disables an already-selected service. Selection is
> persisted in `/etc/lunarwing/ports.json`.

> **Knowledge seeding is a provisioning-time choice.** Add
> `--with-study-mcp` to wire the shared lw2studymcp Study Notes MCP read-only
> and arm the one-shot import of the entire shared study-notes base into each
> new tenant's private knowledge store (`KNOWLEDGE_SEED_FROM_STUDY_MCP=1`,
> first boot only). Tenants already running are never seeded or re-seeded,
> and `upgrade-tenant` never arms the flag. See
> [`../guides/TENANT_KNOWLEDGE_SEED.md`](../guides/TENANT_KNOWLEDGE_SEED.md).

This creates OS users, allocates port blocks, clones the repo, generates env files, starts PostgreSQL containers, and renders service units for each tenant.

### Step 3: Build binaries

Build all tenants sequentially (flock prevents concurrent builds to avoid OOM):

```bash
sudo ic/scripts/lunarwing-mt-admin.sh build-all
```

Or build one at a time:

```bash
sudo ic/scripts/lunarwing-mt-admin.sh build-tenant ruffles
```

Include WASM extensions and/or shared worker images:

```bash
sudo ic/scripts/lunarwing-mt-admin.sh build-all --with-wasm
sudo ic/scripts/lunarwing-mt-admin.sh build-all --with-pebble --with-opencode --with-kimi
```

Use `--with-toolchains` with the OpenCode or Kimi image flags when those workers
need Rust, Go, C/C++, Python, and native build tooling; their default images are
slim.

### Step 3b: Configure external workers (optional)

If using the Pebble worker, configure the NanoGPT API key for each selected tenant that needs it:

```bash
sudo ic/scripts/lunarwing-mt-admin.sh configure-pebble ruffles --nanogpt-api-key <key>
```

Optionally override the default model (`openai/gpt-5.2`):

```bash
sudo ic/scripts/lunarwing-mt-admin.sh configure-pebble ruffles --nanogpt-api-key <key> --model openai/gpt-5.2
```

This creates `pebble.env` (mode 600) in the tenant's env directory. The worker container reads it on next start.

If using the OpenCode worker, optionally override the model and/or upstream base URL per tenant:

```bash
sudo ic/scripts/lunarwing-mt-admin.sh configure-opencode ruffles --model openai/gpt-5.2
sudo ic/scripts/lunarwing-mt-admin.sh configure-opencode ruffles --base-url http://127.0.0.1:<proxyport>/v1
```

This upserts `OPENCODE_MODEL`/`OPENCODE_BASE_URL` into the tenant's `lunarwing.env`. Optional Paseo MCP integration is available via `PASEO_URL`/`PASEO_TOKEN` in the env.

For Kimi Code, pass credentials through a root-readable file rather than the
process list:

```bash
sudo ic/scripts/lunarwing-mt-admin.sh configure-kimi ruffles \
  --model <model> --base-url <url> --api-key-file /root/kimi-api-key
```

This upserts `KIMI_MODEL`, `KIMI_BASE_URL`, and `KIMI_API_KEY` into the tenant's
mode-0600 `lunarwing.env`; restart that worker after changing its settings.

To grant a worker the WI#324 proxied tool path (tenant `memory_*` /
`knowledge_*` / `gitlab_tool` via the hub; deny-by-default otherwise), set its
phase-1 grant explicitly — this is the approval boundary, so it is never
rendered implicitly:

```bash
sudo ic/scripts/lunarwing-mt-admin.sh configure-worker-tools ruffles kimi \
  memory_read,memory_write,knowledge_search
sudo ic/scripts/lunarwing-mt-admin.sh restart-tenant ruffles   # daemon loads config.toml at boot
```

`none` clears the grant back to deny-by-default. Only the phase-1 names are
accepted (`memory_read`, `memory_write`, `knowledge_search`,
`knowledge_submit_note`, `knowledge_get_topic`, `gitlab_tool`), `mode = "cron"`
workers are refused (tick authority is `cron.tool_allowlist` on the mission),
and `gitlab_tool` is preferred over the legacy `gitlab-tool` spelling.

Every job that worker container runs, concurrently and in sequence (one
container is one authority domain), can then use the granted tools with the
tenant's authority: read and write the tenant's memory, submit notes to the
shared knowledge corpus, and act on GitLab with the tenant's token
(`gitlab_tool`). Grant the smallest set the lane needs.

### Step 4: Start services

```bash
sudo ic/scripts/lunarwing-mt-admin.sh start-tenant ruffles
sudo ic/scripts/lunarwing-mt-admin.sh start-tenant miyuki
sudo ic/scripts/lunarwing-mt-admin.sh start-tenant sparkie
sudo ic/scripts/lunarwing-mt-admin.sh start-tenant starforce
```

> `start-tenant` also uploads the tenant's staged SSH key and bounces the
> daemon once so the SSH agent can sign immediately — no manual
> `restart-tenant` needed. It ends with an "SSH readiness" summary; if
> `keys_loaded` is 0 there, re-run `start-tenant`.

### Step 5: Verify

```bash
# List all tenants and their ports
sudo ic/scripts/lunarwing-mt-admin.sh list-tenants

# Check a specific tenant
sudo ic/scripts/lunarwing-mt-admin.sh status ruffles

# Get gateway auth tokens to log into the web UI
sudo ic/scripts/lunarwing-mt-admin.sh tokens
```

### Step 6: Access gateways

Gateways bind to `127.0.0.1` by default. From the same machine, open a browser to `http://127.0.0.1:<gateway-port>` and paste the token from step 5.

From a remote machine, use SSH port forwarding:

```bash
ssh -L 10000:127.0.0.1:10000 -L 10010:127.0.0.1:10010 \
    -L 10020:127.0.0.1:10020 -L 10030:127.0.0.1:10030 user@host
```

Then access `http://localhost:10000`, `http://localhost:10010`, etc.

#### Wingtip terminal UI access (`tui-access`)

Wingtip, the multimodal TUI, runs as a desktop user (for example `sun`), who cannot read tenant env files, sockets or tokens. Grant access per user and tenant instead of handing out `tokens` output:

```bash
# Dedicated, revocable client token. Refused (nothing written) unless the running
# daemon lists `client_tokens` in GET /api/chat/capabilities; today's daemons do not.
sudo ic/scripts/lunarwing-mt-admin.sh tui-access ruffles --for-user sun --expires-in-days 90

# Stopgap for daemons that predate client tokens: copy the master token (warned;
# full API access; revocable only by rotate-gateway-token)
sudo ic/scripts/lunarwing-mt-admin.sh tui-access ruffles --for-user sun --use-master-token

# Labels and dates of the registered client tokens; revoke one user
sudo ic/scripts/lunarwing-mt-admin.sh tui-access ruffles --list
sudo ic/scripts/lunarwing-mt-admin.sh tui-access ruffles --for-user sun --revoke

# Invalidate every copy of the master token (web login, master-token TUI files,
# worker fallback, DarkIRC and Brave uploads) and restart the tenant
sudo ic/scripts/lunarwing-mt-admin.sh rotate-gateway-token ruffles
```

- **Files.** Desktop side: `~sun/.config/wingtip/tenants/ruffles.json` (0600, owned by `sun`, 0700 directories) with the URL, `tenant_uid` and the token. Tenant side, client-token mode only: `/home/ruffles/lunarwing/state/gateway-client-tokens.json` (0600, owned by the tenant) with the label `tui:sun`, the token's SHA-256 and timestamps, never the token. The command prints neither tokens nor digests.
- **Init-agnostic.** `tui-access` never starts, stops or probes a unit. Client-token grants and revocations take effect through the daemon's 2 s reload of the token file (daemons with client-token support), identically under systemd user units and OpenRC. Its only network actions are HTTP requests to the registry `gateway` port: the capability check and the probe. `rotate-gateway-token` restarts the tenant through the same lifecycle path as `restart-tenant`.
- **Revocation.** `--revoke` removes the tenant-side entry first (a daemon with client-token support stops accepting the token within about 2 s), then the desktop file. Neither side blocks the other: a desktop home that is missing, owned by another uid (for example after `chown -R root: ~sun` during an incident) or path-unsafe still lets the tenant-side entry go, and the report names the desktop file to delete by hand; a registry that cannot be rewritten still lets the desktop file go, and the command then exits 1. A master-token grant cannot be revoked this way: run `rotate-gateway-token <tenant>`, which replaces `GATEWAY_AUTH_TOKEN`, restarts a running tenant and invalidates every copy of the old token, the web login, the worker token fallback and the DarkIRC and Brave key uploads included (re-grant the users who keep access). Emergency cut-off for one user: `--revoke`; for everything: `stop-tenant <tenant>`.
- **Registry reads.** The tenant-written registry is read as the tenant, and only if the daemon would load it too: a regular file with one link, owned by the tenant, without group or other access, at most 64 KiB. Anything else (a symlink, FIFO, device, hard link, looser mode or larger file) is refused without blocking and left unchanged.
- **Rotation.** Re-run the grant. It replaces the digest for the same label atomically and rewrites the desktop file; a running TUI reconnects with the new token.
- **Expiry.** `--expires-in-days <n>` (1 to 3650) writes `expires_at` on both sides. There is no default expiry; 90 days is recommended on laptops. Until a daemon enforces the registry's `expires_at`, the expiry is honoured by the TUI alone, from a file its user owns: treat it as hygiene, not as a server-side limit.
- **Capability check and the master-token stopgap.** A default grant first reads `GET /api/chat/capabilities` with the master token (same loopback and listener-owner rules as the probe) and refuses, writing nothing, unless the running daemon lists the `client_tokens` feature; a daemon without the loader would otherwise be left with a dormant digest that comes alive on a later upgrade. Today's daemons do not list it, so the grant exits 1 and names the two ways out: upgrade the tenant first, or `--use-master-token`, which works with today's daemons but hands the desktop user full gateway access and is revocable only by `rotate-gateway-token`. When the gateway is down or the owner check fails the support stays undetermined: the files are written, the reason is printed and the token becomes live only on a daemon that loads the registry. `--no-verify` skips the check and the probe (warned). A master-token grant also removes the `tui:<user>` digest an earlier client grant registered.
- **The 0.0.0.0 note.** Tenants whose `GATEWAY_HOST` is `0.0.0.0` (set with `add-tenant --gateway-host 0.0.0.0` or carried forward from an older env) listen on every interface, which is how NetBird peers reach them. Keep the host firewall closed to the gateway ports on the LAN side: on any interface the firewall leaves open, the bearer token is the only barrier. `tui-access` still writes `http://127.0.0.1:<port>` for them, so the TUI's token never leaves the host, and it sends a token-bearing probe only after `/proc/net/tcp` and `tcp6` show the tenant uid alone holding the port with a listener that covers the probed address (that address, its wildcard or its v4-mapped form), because another local uid can bind it while the daemon restarts, or bind an address the tenant does not hold. Rebind a tenant to `127.0.0.1` only if nothing reaches it from another host, including over NetBird.
- Keep `~/.config/wingtip/tenants/` out of dotfile sync and backups.

### Step 7: Manage

```bash
# Stop a tenant
sudo ic/scripts/lunarwing-mt-admin.sh stop-tenant sparkie

# Restart a tenant
sudo ic/scripts/lunarwing-mt-admin.sh restart-tenant sparkie

# Rotate a tenant's PostgreSQL password (ALTER ROLE + pg.secret + DATABASE_URL; then restart)
sudo ic/scripts/lunarwing-mt-admin.sh rotate-pg-password sparkie

# Back up a tenant's DB (pg_dump custom format → $LUNARWING_MT_BACKUP_DIR/<name>/)
sudo ic/scripts/lunarwing-mt-admin.sh backup-tenant sparkie
sudo ic/scripts/lunarwing-mt-admin.sh backup-all
sudo ic/scripts/lunarwing-mt-admin.sh list-backups sparkie

# Restore a tenant's DB from a dump (DESTRUCTIVE: DROP+recreate; stop the daemon first)
sudo ic/scripts/lunarwing-mt-admin.sh stop-tenant sparkie
sudo ic/scripts/lunarwing-mt-admin.sh restore-tenant sparkie /var/lib/lunarwing-backups/sparkie/sparkie-<ts>.dump --yes
sudo ic/scripts/lunarwing-mt-admin.sh start-tenant sparkie

# Remove a tenant (stop services, deallocate ports, preserve user home)
sudo ic/scripts/lunarwing-mt-admin.sh remove-tenant sparkie

# Remove a tenant completely (delete user and home directory)
sudo ic/scripts/lunarwing-mt-admin.sh remove-tenant sparkie --purge
```

If the tenant's OS account is already gone, `remove-tenant` still finishes
on a rootless host once it has proven from `/proc` that no process or thread of
the tenant's recorded uid or subordinate uids remains; otherwise it refuses
before changing anything. Stop a lingering `user@<uid>.service` and the
tenant's OpenRC `supervise-daemon` units first. It then skips the unreachable
rootless store and its network namespace (nothing there is removed or flushed).
With `--purge` it removes the former home, reaps `/run/user/<uid>` and says that
it did; without it the home stays owned by the orphaned uid, the removal warns,
and the identity record is kept so that a later
`remove-tenant <name> --purge` can still prove the former uid idle. `add-tenant`
warns when the target home already exists and belongs to a different uid. The
rules and the manual record for tenants added before WI#688 are in
`docs/ops/WORKER-CONTAINERS.md` ("Removal after the tenant account is gone").

### Viewing logs

Systemd:
```bash
# As the tenant user
journalctl --user -u lunarwing-ruffles.service -f

# As root
sudo -u ruffles XDG_RUNTIME_DIR=/run/user/$(id -u ruffles) journalctl --user -u lunarwing-ruffles.service -f
```

OpenRC:
```bash
tail -f /home/ruffles/lunarwing/logs/lunarwing.log
```

## Prerequisites

- Root or sudo access for the admin script
- Docker or Podman installed and running
- Rust toolchain (rustup, cargo) accessible to tenant users
- `jq` for port registry JSON operations
- Python 3 for the TensorZero proxy
- Git for repo cloning

Run `sudo scripts/lunarwing-mt-admin.sh doctor` to verify all dependencies.

## Quick Start

### Single tenant

```bash
cd /path/to/lunarwing/ic

# Add a tenant (creates user, allocates ports, clones repo, generates env, starts PG)
sudo scripts/lunarwing-mt-admin.sh add-tenant ruffles

# Build binaries for the tenant (flock-serialized, OOM-safe)
sudo scripts/lunarwing-mt-admin.sh build-tenant ruffles

# Configure pebble worker (if using)
sudo scripts/lunarwing-mt-admin.sh configure-pebble ruffles --nanogpt-api-key <key>

# Start all services, including selected supported workers
sudo scripts/lunarwing-mt-admin.sh start-tenant ruffles

# Check status
sudo scripts/lunarwing-mt-admin.sh status ruffles

# View gateway auth token
sudo scripts/lunarwing-mt-admin.sh tokens ruffles
```

### Multiple tenants at once

```bash
# Add four tenants in one command
sudo scripts/lunarwing-mt-admin.sh add-tenants "Ruffles,Miyuki,Sparkie,Starforce"

# Build all tenants sequentially
sudo scripts/lunarwing-mt-admin.sh build-all

# Start each tenant
sudo scripts/lunarwing-mt-admin.sh start-tenant ruffles
sudo scripts/lunarwing-mt-admin.sh start-tenant miyuki
sudo scripts/lunarwing-mt-admin.sh start-tenant sparkie
sudo scripts/lunarwing-mt-admin.sh start-tenant starforce

# List all tenants with their port allocations
sudo scripts/lunarwing-mt-admin.sh list-tenants
```

### Teardown

```bash
# Stop services (preserves data)
sudo scripts/lunarwing-mt-admin.sh stop-tenant ruffles

# Remove tenant entirely (stop services, deallocate ports, remove user + home dir)
sudo scripts/lunarwing-mt-admin.sh remove-tenant ruffles --purge
```

## Port Allocation

### Registry

The port registry lives at `/etc/lunarwing/ports.json` (root-owned, world-readable). It is written atomically (write to temp file, `mv` into place) to prevent corruption.

### Port blocks

Each tenant gets a contiguous block of 10 ports from the primary range
`10000-19999` (1000 aligned primary slots), plus a mirrored **extended block**
of 10 ports in `20000-29999` (`extended_base = base_port + 10000`), a two-port
Kimi block in `30000-39999` (`kimi_base = base_port + 20000`), a two-port
LunarVoice block in `40000-49999` (`voice_base = base_port + 30000`), a
two-port OpenCode 2 block in `51000-51999` (`opencode2_base = base_port +
41000`), and a two-port LunarDepth block in `52000-52999`
(`lunardepth_base = base_port + 42000`). The host-global `health_metrics` slot
lives at `50000`. The current registry schema is v19: v18 added LunarDepth;
v19 records `vision.mode=disabled` for eligible tenants with no sidecar.

**Capacity (enforced since WI #1250):** with the default ranges, the full
allocation layout fits **100 tenants**. The
OpenCode 2 and LunarDepth ranges are 1000 ports wide, while their bases
advance by 10 with each primary allocation; the worker ranges therefore
represent 100 consecutive primary bases. Tenant 100 uses primary base 10990
and worker pairs 51990/51991 and 52990/52991. Tenant 101 would use base
11000, deriving 52000/52001 and 53000/53001: both pairs are out of range and
the OpenCode 2 pair overlaps tenant 1's LunarDepth pair. Both pairs are
reserved even when those workers are disabled.

`add-tenant` tries aligned slots in order, starting at `range.start`. Each
block must fit its own range. All 28 default ports must be distinct and free
across all tenants and `health_metrics_port`. The allocator skips conflicts
and checks the staged maps again before the atomic rename. If no slot fits,
the allocation leaves the registry byte-for-byte unchanged and reports the
limiting ranges or an overlap. The later listener probe warns about processes
outside the registry.

**Operator recovery.** Existing units, container ports and health probes
depend on recorded assignments. Back up `/etc/lunarwing/ports.json` and
pause registry changes before editing it.

1. If retiring a tenant, `remove-tenant <name>` stops its services and
   releases its block. `add-tenant` reuses the first valid free slot.
2. To grow past 100 slots, widen **both** `opencode2_range` and
   `lunardepth_range`. Each needs at least `10 × (N − 1) + 2` ports for
   slot N (1002 ports for slot 101). Moving a range at the same width
   leaves its capacity unchanged. Keep all ranges disjoint, within
   1024–65535 and clear of `health_metrics_port`. The default worker ranges
   are adjacent: extending OpenCode 2 in place would overlap LunarDepth.
   Choose free space for the wider ranges and preserve all existing
   reservations. New tenants use the configured starts; changing a range
   never moves an existing tenant.
3. Run `mt-admin doctor` to identify duplicate ports. An existing conflict
   still allows unrelated allocations. For a duplicate or out-of-range
   assignment, stop the affected tenants with `stop-tenant`, reconcile their
   reservations and service configuration, then verify with `doctor` before
   restarting them.

Primary block (10000-19999):

| Offset | Service | Description |
|--------|---------|-------------|
| +0 | gateway | Web gateway (browser UI, WebSocket, REST API) |
| +1 | http | HTTP webhook endpoint |
| +2 | bridge | XMPP bridge HTTP API |
| +3 | postgres | PostgreSQL container port |
| +4 | proxy | TensorZero LLM proxy |
| +5 | weechat | WeeChat relay |
| +6 | orchestrator | Job orchestrator API |
| +7 | nanocode_wss | Reserved legacy Nanocode slot; never reallocated |
| +8 | pebble_wss | Pebble worker WebSocket |
| +9 | weechat_adapter | WeeChat WS adapter HTTP API |

Extended block (20000-29999):

| Offset | Service | Description |
|--------|---------|-------------|
| ebase+0 | darkirc_adapter | DarkIRC adapter HTTP |
| ebase+1 | darkirc_irc | DarkIRC IRC port |
| ebase+2 | darkirc_rpc | DarkIRC RPC port |
| ebase+3 | nanocode_health | Reserved legacy Nanocode slot; never reallocated |
| ebase+4 | pebble_health | Pebble worker `/health` (host self-heal) |
| ebase+5 | vision_service | LunarVision sidecar API (OCR port 8088) |
| ebase+6 | vision_health | LunarVision sidecar `/health` (port 8089) |
| ebase+7 | opencode_wss | OpenCode worker WebSocket |
| ebase+8 | opencode_health | OpenCode worker `/health` (host self-heal) |
| ebase+9 | coord_admin | Authenticated coordination admin API |

Kimi block (30000-39999):

| Offset | Service | Description |
|--------|---------|-------------|
| kbase+0 | kimi_wss | Kimi Code worker WebSocket |
| kbase+1 | kimi_health | Kimi Code worker `/health` (host self-heal) |

LunarVoice block (40000-49999):

| Offset | Service | Description |
|--------|---------|-------------|
| vbase+0 | voice_service | LunarVoice STT sidecar API |
| vbase+1 | voice_health | LunarVoice sidecar `/health` (host self-heal) |

OpenCode 2 block (51000-51999):

| Offset | Service | Description |
|--------|---------|-------------|
| obase+0 | opencode2_wss | OpenCode 2 worker WebSocket |
| obase+1 | opencode2_health | OpenCode 2 worker `/health` (host self-heal) |

LunarDepth block (52000-52999):

| Offset | Service | Description |
|--------|---------|-------------|
| lbase+0 | lunardepth_wss | LunarDepth worker WebSocket |
| lbase+1 | lunardepth_health | LunarDepth worker `/health` (host self-heal) |

The host-global `health_metrics` slot (50000) is not per-tenant.

### Example allocation

| Tenant | Base | Gateway | HTTP | Bridge | PG | Proxy | Orchestrator | Legacy reserved | Pebble | Kimi WSS | OpenCode 2 WSS | LunarDepth WSS |
|--------|------|---------|------|--------|----|-------|-------------|-----------------|--------|----------|----------------|----------------|
| ruffles | 10000 | 10000 | 10001 | 10002 | 10003 | 10004 | 10006 | 10007 | 10008 | 30000 | 51000 | 52000 |
| miyuki | 10010 | 10010 | 10011 | 10012 | 10013 | 10014 | 10016 | 10017 | 10018 | 30010 | 51010 | 52010 |

### Port collision warnings

The registry only tracks what mt-admin itself allocated, so a freshly allocated block can still collide with a listener mt-admin does not know about — a stale container from a removed tenant, a dev server, or any hand-started process bound to `127.0.0.1`. Since v2.0.9.0, `add-tenant` probes every freshly assigned port (primary, extended, Kimi, Voice, OpenCode 2, and LunarDepth blocks) after allocation and prints a non-fatal `WARNING: port collision ...` naming the affected `slot=port` pairs. This probe detects listeners, not duplicate registry reservations or capacity overflow; it does not prevent allocation. Heed it: the tenant's units will otherwise fail later with `EADDRINUSE`.

Independently, `doctor` fails the `no duplicate ports in registry` check when any port number is assigned to more than one slot across the registry (including the host-global `health_metrics` slot), which catches hand-edited or badly migrated registries. The duplicate list is also available directly:

```bash
sudo ic/scripts/lunarwing-mt-admin.sh doctor    # includes the duplicate-port check
```

### Registry schema

The current schema is v19. The example shows the port ranges and allocated
fields for a tenant with LunarDepth disabled. v19 also records explicit
`vision.mode=disabled` for qualifying tenants with no sidecar; it does not
change port assignments.

```json
{
  "version": 19,
  "range": { "start": 10000, "end": 19999 },
  "block_size": 10,
  "extended_range": { "start": 20000, "end": 29999 },
  "extended_block_size": 10,
  "kimi_range": { "start": 30000, "end": 39999 },
  "kimi_block_size": 2,
  "voice_range": { "start": 40000, "end": 49999 },
  "voice_block_size": 2,
  "opencode2_range": { "start": 51000, "end": 51999 },
  "opencode2_block_size": 2,
  "lunardepth_range": { "start": 52000, "end": 52999 },
  "lunardepth_block_size": 2,
  "health_metrics_port": 50000,
  "tenants": {
    "ruffles": {
      "base_port": 10000,
      "user": "ruffles",
      "created_at": "2026-08-05T00:00:00Z",
      "enable_darkirc": false,
      "darkirc_scope_id": null,
      "enable_proxy": false,
      "enable_weechat": true,
      "workers": {
        "nanocode": false,
        "pebble": true,
        "opencode": false,
        "kimi": false,
        "opencode2": false,
        "lunardepth": false
      },
      "ports": {
        "gateway": 10000,
        "http": 10001,
        "bridge": 10002,
        "postgres": 10003,
        "proxy": 10004,
        "weechat": 10005,
        "orchestrator": 10006,
        "nanocode_wss": 10007,
        "pebble_wss": 10008,
        "weechat_adapter": 10009
      },
      "extended_base": 20000,
      "extended_ports": {
        "darkirc_adapter": 20000,
        "darkirc_irc": 20001,
        "darkirc_rpc": 20002,
        "nanocode_health": 20003,
        "pebble_health": 20004,
        "vision_service": 20005,
        "vision_health": 20006,
        "opencode_wss": 20007,
        "opencode_health": 20008,
        "coord_admin": 20009
      },
      "kimi_base": 30000,
      "kimi_ports": {
        "kimi_wss": 30000,
        "kimi_health": 30001
      },
      "voice_base": 40000,
      "voice_ports": {
        "voice_service": 40000,
        "voice_health": 40001
      },
      "opencode2_base": 51000,
      "opencode2_ports": {
        "opencode2_wss": 51000,
        "opencode2_health": 51001
      },
      "lunardepth_base": 52000,
      "lunardepth_ports": {
        "lunardepth_wss": 52000,
        "lunardepth_health": 52001
      }
    }
  }
}
```

For a v17 registry, both `mt-admin` and `ic/scripts/migrate-ports-v18.sh`
check generated and prefilled LunarDepth pairs before writing v18. Each
port must be an integer in 1024–65535 and within `lunardepth_range`. Both
paths reject duplicate assignments and a host metrics slot anywhere in
that range. They compare older tenant and host reservations such as `"52000"`
by port number and preserve their stored representation.

The stored range takes precedence. When it is absent, the
standalone script uses `LUNARDEPTH_RANGE_START` (default 52000) to seed a
1000-port range. For a sparse registry, size the range for the highest
primary offset plus two ports, even if only a few tenants remain.

## Per-Tenant Directory Layout

```
/home/<tenant>/lunarwing/
  ic/                            # Git clone of the core daemon
    target/<profile>/lunarwing   # Built main binary
    bridges/xmpp-bridge/
      target/<profile>/xmpp-bridge
  env/
    lunarwing.env                # Main daemon and worker settings (mode 0600)
    pg.secret                    # Stable per-tenant PostgreSQL password (mode 0600)
    xmpp-bridge.env              # Bridge env (mode 0600)
    weechat.env                  # Minimal relay credential env (mode 0600)
    proxy.env                    # Present only when the proxy is enabled
    vision.env                   # LunarVision sidecar env
    darkirc-adapter.env          # Present only when DarkIRC is enabled
    pebble.env                   # Pebble worker env (optional, mode 0600)
    nanocode.env.retired*        # Archived legacy Nanocode env, when present
  state/                         # LUNARWING_BASE_DIR
    gateway-client-tokens.json   # tui-access client-token digests, no tokens (optional, mode 0600)
    channels/                    # WASM channel artifacts
    tools/                       # WASM tool artifacts
                                 # tools/extension-artifacts.json records each
                                 # installed artifact's version, build release,
                                 # source commit and SHA-256 (WI#1085; see
                                 # docs/guides/EXTENSION-ARTIFACT-REFRESH.md)
    xmpp/                        # XMPP/OMEMO state
    darkirc/                     # DarkIRC state when enabled
  nanocode-workspace/            # Preserved legacy data; never deleted automatically
  pebble-workspace/              # Pebble worker task workspace (if selected)
  opencode-workspace/            # OpenCode worker task workspace (if selected)
  kimi-workspace/                # Kimi Code worker task workspace (if selected)
  logs/                          # OpenRC logs
  run/                           # PID files and sockets
```

## Services Per Tenant

The unit set is feature- and runtime-dependent; there is no fixed per-tenant
unit count. Always use `lunarwing-mt-admin.sh status <name>` for the authoritative
view rather than assuming every optional unit exists.

### Systemd (user-level with linger)

Units are installed under `~/.config/systemd/user/` and run on the tenant's user
manager. `loginctl enable-linger` keeps them running after logout.

| Unit | When present |
|------|--------------|
| `lunarwing-<name>.service` | Always; main daemon |
| `xmpp-bridge-<name>.service` | Always; `PartOf` the main daemon |
| `lunarwing-weechat-<name>.service` and `lunarwing-weechat-adapter-<name>.service` | WeeChat enabled (the default) |
| `lunarwing-proxy-<name>.service` | `--enable-proxy` selected |
| `lunarwing-darkirc-<name>.service` and `lunarwing-darkirc-adapter-<name>.service` | `--enable-darkirc` selected |
| `lunarwing-pg-<name>.service`, `lunarwing-vision-<name>.service`, and selected worker units | Rootless Podman Quadlets after their containers are provisioned; LunarVision uses a managed `podman wait` user-unit fallback when the installed Podman is too old for the emitted Quadlet contract |
| `lunarwing-voice-<name>.service` | LunarVoice activated (`install-voice` + `activate-voice`); rootless Podman Quadlet with the same managed fallback as LunarVision |
| `lunarwing-workloads.slice` and `lunarwing-build.slice` | Always; resource bounds for agent and operator workloads |

LunarVision publishes the registry `vision_service` and `vision_health` ports to
its internal `8088` API and `8089` operational listeners. `start-tenant` requires
the internal `/health` probe to pass and force-recreates a stale container when
its image, environment, ports, runtime, or init contract changes. Worker
containers (`pebble`, `opencode`, `opencode2`, `kimi`) follow the same rule:
their container contract carries the tenant-store image ID, so a rebuilt worker
image is force-recreated by the next `start-tenant`/`restart-tenant` on both
systemd and OpenRC hosts (first start after this change recreates each worker
once). mt-admin-built worker images carry the source commit in
`org.opencontainers.image.revision`.

The main unit pulls in only sidecars that are enabled. Admin tooling always
addresses tenant units through that user's bus:

```bash
sudo -u <tenant> XDG_RUNTIME_DIR=/run/user/<uid> systemctl --user <command> <unit>
```

A tenant can manage its own user units directly:

```bash
systemctl --user status lunarwing-<name>.service
journalctl --user -u lunarwing-<name>.service -f
```

### OpenRC (system-level with tenant execution)

OpenRC scripts live in `/etc/init.d/`; the baseline is
`lunarwing-<name>`, `xmpp-bridge-<name>`, and `lunarwing-pg-<name>`.
WeeChat and its adapter are present by default. Proxy and DarkIRC scripts are
rendered only when selected, while LunarVision, LunarVoice, and selected
Pebble/OpenCode/Kimi workers get container services when provisioned. Rootless
Podman PostgreSQL, LunarVision, LunarVoice, and worker containers also get
`<container>-sup` babysitter services. For LunarVision,
`lunarwing-vision-<name>` provides health-aware status and
`lunarwing-vision-<name>-sup` restarts a crashed container within seconds; the
host self-heal pipeline remains the bounded backstop. LunarVoice follows the
same pattern: `lunarwing-voice-<name>` pairs with a `-sup` crash supervisor.

The process services use `supervise-daemon` with the tenant identity. Dependency
wiring starts PostgreSQL and enabled sidecars before the main daemon. The main
daemon, XMPP bridge, proxy, WeeChat client, and WeeChat/DarkIRC adapters do not
source tenant-owned environment files from root-side hooks. Unit rendering
installs `/usr/local/libexec/lunarwing-openrc-env-exec`; after dropping to the
tenant, that root-owned launcher validates and literally parses `KEY=value`
files. It fails closed unless the env directory is tenant-owned mode `0700` and
the env file is a non-symlink, single-link, tenant-owned regular file mode
`0600`. Before executing the service it also closes inherited descriptors for
lifecycle, DarkIRC writer, and per-tenant upgrade locks (WI#505/WI#526), so a
service cannot keep those flocks alive after mt-admin exits.

Existing OpenRC fleets must first complete the [proxy migration below](#proxy-url-boundary-wi376).
After that, tenants adopt other unit changes with `render-units <name>` followed
by `restart-tenant <name>`. Check ownership and modes before restarting, and
verify the rendered env and unit ports against the registry with the read-only
`sudo ic/scripts/lunarwing-port-drift-preflight.sh <name>` (WI#509) — a wrong
*existing* env value is never auto-corrected by `patch-env`, so it must be
resolved before the restart rather than discovered after it.

```bash
rc-service lunarwing-<name> start
rc-service lunarwing-<name> status
```

#### Proxy URL boundary (WI#376)

The proxy's `TENSORZERO_URL` is tenant-controlled data. OpenRC units now pass
the fixed `--tensorzero-env` option, and the Python proxy reads the literal
value exported by `lunarwing-openrc-env-exec` **after** `command_user` drops
privileges. Both renderers read `proxy.env` through `read_tenant_env_value`
as the tenant, rejecting unsafe ownership, permissions, symlinks and shared
hard links. Normal rendering shape-checks the URL against RFC 3986 ASCII
characters (with the existing userinfo and percent-sign prohibitions), but
OpenRC never copies it into the init script or `command_args`. Reserved URI
characters such as `$`, `;` and `&` remain valid data, not shell-safe text.
A changed `proxy.env` takes effect at the next start without re-rendering
**on OpenRC only**. systemd still embeds the URL in the tenant user unit's
`ExecStart`, so its URL changes require `render-units <tenant>` and a restart.
Environment mode rejects an unset, empty,
or whitespace-only value before opening a listener; it has no built-in URL
fallback. Explicit `--tensorzero` and standalone defaults retain their prior
behavior outside this mode; the two options are mutually exclusive.

The regression test distinguishes generation from execution: expanding a
variable in the generator's heredoc copies embedded `$()`/backtick text
without recursively executing it. The previous script executed that copied
text when OpenRC later parsed the init file as root, including during service
operations other than startup. Shell-looking URL text now stays literal data.

**Existing installations — fleet-wide neutralize first (!1547 EG-1):** an
OpenRC dependency-cache rebuild can source **every** installed init script
as root. Repairing tenant A and restarting it while tenant B's old proxy
unit remains is unsafe. Arrange a maintenance window with no concurrent
OpenRC operations: pause the host health/self-heal cron (the
`lunarwing-mt-health` fcron/cron block whose line runs
`/usr/local/sbin/lunarwing-mt-health`, which execs
`/usr/local/lib/lunarwing-health/cron-wrapper.sh` and drives
`lunarwing-self-heal.sh`) and the OpenRC watchdog
(`/etc/cron.hourly/lunarwing-watchdog`, `/etc/periodic/hourly/lunarwing-watchdog`,
or the managed fcron block). Pause them by commenting out the crontab/fcron
entries — do **not** `rc-service fcron stop`, which is itself an OpenRC
operation — and do not run `ic/scripts/enable-health-fleet.sh` in the
window (it now refuses on OpenRC until the fleet is repaired). The mt-admin
guard covers its own commands, not other programs invoking OpenRC.

Before overwriting any units, inspect them as data, without service commands.
A naive grep for `$(`/backticks misses quote-closing redirection payloads;
ask instead for any legacy `--tensorzero` value containing characters
outside the URL set:

```bash
sudo grep -lE -- '--tensorzero ' /etc/init.d/lunarwing-proxy-* \
  | sudo xargs -r grep -LE -- '--tensorzero []A-Za-z0-9._~:/?#@!*+,=[-]+}"$'
```

A listed file means the unit carries a value outside plain URL characters —
possibly an exploited payload such as `}">/etc/…` or `${` parameter
expansion, and possibly a legitimate `&`/`;` query string, so this is a
detection signal, not proof of execution. Preserve such units' bytes for
investigation; mt-admin does this automatically on replacement (below).

From the **patched admin checkout**, run the file-only migration first:

```bash
sudo ic/scripts/lunarwing-mt-admin.sh render-units --all-proxies
```

This replaces each proxy-enabled tenant's proxy unit and every installed
registered proxy unit — including disabled tenants' leftover units —
atomically **per file** (the fleet sweep itself is not a transaction).
For each installed unit that fails the safe-unit contract (legacy or
damaged), it first copies the installed bytes verbatim to a private
archive (`$LUNARWING_MT_OPENRC_PROXY_BACKUP_DIR`, default
`/var/lib/lunarwing/openrc-proxy-backups`, directory mode 0700, files mode
0600, never executable, never sourced); already-safe units are replaced
without archiving, so repeated sweeps and upgrades do not grow the
archive. The contract is equality, not presence (WI#393 FL-6/GR-1): a unit
is safe only as a regular non-symlink file whose bytes reproduce the
renderer template for its filename's tenant exactly — the same lines in
the same order and count, the fixed `--tensorzero-env` flag line, the
tenant name identical in the description/user/group/`before` slots, the
canonical renderer paths (python interpreter, tenant proxy script,
run/log/env dirs, env-exec launcher), a numeric port, no NUL/CR bytes,
and a final newline. Renderer and contract render from one shared body
source, `ic-infrastructure-health-check/openrc-proxy-unit-contract.sh`
(sourced by mt-admin from the repo and by the root health cron from its
installed copy — WI#410), and resolve the python interpreter through one
PATH-independent helper — the
`LUNARWING_MT_PROXY_PYTHON3` override when set, otherwise the first
`python3` under `/usr/local/bin:/usr/bin:/bin`, allowlisted to plain path
characters — so the two cannot drift apart and the calling process's PATH
(a venv, sudo's `secure_path`, a pyenv shim) cannot flip a verdict or
ping-pong the units between spellings. Since WI#415 the same resolver also
supplies the interpreter spelling baked by the weechat, relay,
weechat-adapter and darkirc-adapter OpenRC renderers, so every
OpenRC-rendered python3 reference on a host shares the canonical spelling,
the override governs all of them at once, and a render with no resolvable
interpreter fails closed. Those units have no equality checker, so a unit
rendered before WI#415 keeps whatever spelling the caller's PATH produced
until the next re-render (add-tenant, `render-units`, `upgrade-tenant`).
The override lives only in the
calling process's environment and nothing persists it: `sudo` under
`env_reset` strips it, cron and timer launchers start without it, and the
onboarder (run via sudo) never sees it — any guarded mt-admin call made
without it refuses the differently-spelled units, and any render without it
switches the spelling back (archiving the override-rendered units) — prefer
re-rendering to the canonical spelling over carrying an override. Units rendered before this pinning carried the
caller's python3 spelling; units whose interpreter spelling differs from
the canonical one are refused until re-rendered — run `render-units
--all-proxies` to re-render them under the canonical interpreter
(`upgrade-tenant` does this automatically via `render_all_openrc_proxy_units`
in `upgrade_tenant_locked`, `04-tenant-lifecycle.sh`). Any
extra, missing, reordered, or payload-carrying line — a legacy inline
`--tensorzero <url>` flag, command substitution, a backtick, a prepended
override, a replaced `proxy_command` — fails the contract, and the unit
is archived and replaced like any other unsafe unit. The
archive is retained indefinitely for investigation —
legacy units may carry payload URLs with query-string tokens — and is
deliberately left behind by `remove-tenant --purge`; prune it manually
with `rm` once the preserved bytes are no longer needed. The render aborts
rather than replace a unit it cannot archive safely, and the refusal names
the reason. It neither reads tenant env data
nor invokes OpenRC, the full tenant renderer, retirement hooks or sidecar
lifecycle helpers. It works even when `proxy.env` is malformed or the
tenant proxy code is still old. An unregistered or symlinked installed
proxy unit blocks the migration: inspect and move that file outside
`init.d` using file operations, then retry before invoking OpenRC.
The command does not change enablement flags or runlevels.

Next, in the **same maintenance window**, update
`tensorzero-proxy-configurations/lunarwing-proxy.py` in every proxy
tenant's checkout before anything restarts that tenant: an older proxy
rejects `--tensorzero-env`, and the daemon's conf.d hard-`need`s the proxy,
so a reboot, self-heal run, watchdog run or `start-tenant` takes the whole
tenant down until its checkout is updated. Then restart through mt-admin.

From deploying the patched mt-admin until `render-units --all-proxies`
succeeds, every mt-admin command on OpenRC **except** `help`, the fleet
migration and `upgrade-tenant` refuses up front with the migration command.
Only a positively detected systemd host skips that file-only guard: when no
init system can be detected at all (CI containers, chroots), the guard still
inspects the installed unit files and refuses unsafe ones, and each command's
own detection then reports the accurate "could not detect a supported service
manager" error after its usage checks — a detection failure is never itself
reported as "migration required".
The service/update wrappers return exit code **125** for a refusal — never
an OpenRC service state — so `remove-tenant`, `restore-tenant`,
`migrate-owner-scope` and the writer-quiescence probes cannot misread a
refused or refused-looking status as "stopped". At the CLI boundary,
`writers-active` maps a dispatcher refusal to exit **2** (unknown), never
1 (stopped), matching its 0/1/2 state contract. The arm's own precondition
failures (root, usage, registry, name and lock-dir checks) also exit 1, so
the exit code alone still cannot say "stopped": callers must accept the
stopped state only as exit **1** with stdout `stopped` (and the active state
only as exit **0** with stdout `active`). `export-tenant.sh` and
`import-tenant.sh --resume` enforce exactly that pairing and refuse anything
else as unverifiable (WI#393 FL-5).

**Runtime re-check in the root health cron (WI#410):** the arming-time
refusal in `ic/scripts/enable-health-fleet.sh` covers only the moment the
cron is installed — a legacy proxy unit that reappears afterwards (or an
interrupted `render-units` that leaves one behind) would otherwise be
driven by the next root-cron tick with no gate. Both root-executed health
scripts therefore re-check the same safe-unit contract at the top of every
tick, before any `rc-service` invocation:
`ic-infrastructure-health-check/health-openrc.sh` fails closed with a
critical JSON report (empty `.metrics.services`, so self-heal gains no
restart target from it) naming the offending unit and the fleet
migration, and `ic-infrastructure-health-check/lunarwing-self-heal.sh`
(OpenRC hosts only) refuses before any probe, restart, or state mutation
with the same `render-units --all-proxies` remediation. Because
`HEALTHCHECK_NOTIFY` is off on MT hosts and the refusal report carries no
restart target, self-heal's refusal itself **pages**: an
`ESCALATE target=openrc-proxy-units` line in `actions.log` and one
notification per `SELF_HEAL_ESCALATE_COOLDOWN` (default 3600 s) through
the normal escalation path, with no lock taken and no state written.
The blast radius is deliberately fleet-wide, like mt-admin's own
preflight: one offending unit blanks **all** OpenRC probing and **all**
self-heal remediation on the host, every tick, until the sweep succeeds
(the health report shows `openrc: critical` with no services, and the
metrics exporter shows `lunarwing_health_status{component="openrc"} 2`).
For a stale unit of a removed tenant the sweep itself stops
(`unregistered proxy unit … move it outside init.d`), so move that file
out by hand first, then run the sweep. The contract is not a copy: both
scripts source mt-admin's own `openrc_proxy_unit_is_safe` from
`openrc-proxy-unit-contract.sh` in the installed health lib
(`/usr/local/lib/lunarwing-health`, synced by `add-tenant`,
`upgrade-tenant` and `enable-health-fleet.sh`); a template change reaches
the cron at the next sync, and until then the cron refuses re-rendered
units (and pages) rather than accepting them. A health-lib copy without
the library refuses the same way.

The installed health library is a root trust boundary, not a writable cache of
the operator checkout. Every install and upgrade refresh builds a fresh tree in
a root-only staging directory. A linked source directory, a symbolic link, or
any entry that is not a regular file or directory is refused. The copy runs
under `umask 077` without preserving ownership, modes, ACLs, or other metadata
(only timestamps are retained), then receives explicit modes: directories
0755, regular files 0644, and top-level `*.sh` files 0755. This strips set-ID
bits as well as group/other write permission and avoids exposing the checkout's
modes or default ACLs in the staging window. Every entry of the carried set
below that the staged tree holds is then made 0755, so a listener binary the
checkout ships stays executable and the install cannot report success while
leaving a binary that cannot start. The checked tree is made `root:root`
before publication, which also repairs ownership left by older `cp -a`
installs. Publication uses an atomic exchange when the host's `mv` supports
it; older hosts retain the rollback-protected two-rename fallback.

Entries the checkout does not ship are dropped, except the optional metrics
listener binary `lunarwing-health-metrics`. It is carried into the new tree only
when the old library and every parent through `/` are root-owned and not
group/other-writable, and the binary is a root-owned regular file without
group/other write or set-ID bits. In any other state another account may have
replaced it, so it is not carried: the install moves it to a quarantine
directory under the health base directory (`quarantine/` under
`LUNARWING_MT_HEALTH_BASE_DIR`, default `/var/lib/lunarwing-health`), used only
when it is a root-owned 0700 directory with safe parents. Otherwise the binary
stays in the old library, which the install replaces and removes. Either way a
warning names the reason, and the install goes on, because the install is what
repairs the library. That includes every library from before WI#687, which the
checkout user owns. A listener already running from the old binary keeps
running until it is stopped, so stop it, then reinstall the binary from a
trusted build with `sudo install -m 0755` before starting it again. Do not
`chown` the old library or the quarantined copy to make it pass: root
ownership alone does not show where the file came from. A
`lunarwing-health-metrics` shipped by the checkout replaces the installed one,
and the install says so.

The root-owned `/usr/local/sbin/lunarwing-mt-health` launcher re-checks the
library, every entry in it, and every parent through `/` on every run. A
non-root owner, symbolic link, group/other write permission, set-ID bit on a
regular file, or non-regular entry produces a refusal that names the failing
component on stderr and in syslog (`daemon.err`, tag `lunarwing-mt-health`),
then exits 126 before the environment or `cron-wrapper.sh` is loaded. Its
inspection `stat` and `find` are pinned to `/usr/bin`, not resolved through
`/usr/local/bin`, and mt-admin drops any inherited `HEALTH_LIB_STAT` or
`HEALTH_LIB_FIND` when it loads. A set-ID bit on a *directory* is accepted:
`chmod 0755` does not clear a bit inherited from a set-group-ID parent, and on
a root-owned directory nobody else can write the bit grants nothing. The stage
clears it anyway, so an install under such a parent publishes a library
without it.

The OpenRC contract preflight resolves both the contract source and the
installed library. It checks a source resolving to the installed library and,
whenever mt-admin's own directory is root-owned, also checks the actual source
tree, including a real-directory sibling of a Study Notes scheduler snapshot.
A root-owned snapshot stages and sources a private contract copy beside
mt-admin, so it needs neither a sibling checkout nor the installed host health
library.

A checkout that is not root-owned gets no new ownership or mode check. A
refusal skips only the contract source and leaves `--help` usable. On a
positively detected systemd host other commands remain available; on OpenRC
only `--help` and `reinstall-health-library` are usable until the contract is
repaired. OpenRC operations fail closed rather than treating a missing contract
as proof that units are safe.

On either init system, a refused source is never copied into a root-owned
tree. The health library install (`add-tenant`, `upgrade-tenant`,
`enable-health-fleet.sh`) and the staging of the Study Notes scheduler
snapshot ask the same check again and stop with the refusal; an upgrade that
cannot restage the snapshot warns and keeps the previous one. The contract is
read from the resolved path that was checked, not from the path as given.

The refusal says which tree failed. "health library" is the installed library,
and the repair is the reinstall below. "health contract source" is a source
that is not the installed library: the health directory of a root-owned
checkout or snapshot. Correct or remove the named entry there, or run mt-admin
from a clean root-owned checkout; reinstalling the library does not change it.
No `chown` is printed for a contract source or its parents: those belong to
the owner of that checkout.

Repair a refused library or unsafe entry from a **separate trusted checkout**:
a fresh root-owned clone at a verified commit, not the refused checkout or a
copy of its health directory. Run the refused mt-admin executable as root, for
example:

```bash
sudo ic/scripts/lunarwing-mt-admin.sh reinstall-health-library /path/to/trusted/checkout
```

This command only replaces the health library; it does not render, start, or
stop OpenRC units. The next invocation loads the repaired contract. Every
install refuses to copy from a source that resolves to the installed library,
or lies inside it, while that library fails the safety check, so mt-admin does
not publish the refused bytes back into the root trust boundary. Do not
hand-copy an operator checkout over the library.

When the library path is itself a symbolic link, the refusal names the link
and where it points, and the repair is the same reinstall: it replaces the
link with a real root-owned directory. Do not change the owner of the tree the
link points to.

A health library refusal that names a **parent directory** needs a different
repair because reinstalling stages beneath that same parent and cannot make
the parent safe. Run the exact non-recursive command printed by the refusal on
the named parent only (`chown root:root -- <parent> && chmod go-w --
<parent>`). If the parent is a symbolic link, the health launcher and the
install say so and print no command, because `chown` and `chmod` would change
only the link's target: replace the link with a real root-owned directory.
mt-admin's own load check follows such a link and judges the tree behind it,
so it can report an unsafe library first and the link only when the reinstall
is tried. The library's location is fixed, so it cannot be moved out of the
way. Never apply `chown` recursively to the refused library tree.

Normal refreshes when the contract is available remain `upgrade-tenant`,
`add-tenant`, or `ic/scripts/enable-health-fleet.sh`.

The patched `upgrade-tenant` performs the same fleet neutralization before
backup/service probes even with `--skip-render` (`--skip-render` skips
ordinary rendering, **not** the migration), validates the target tenant's
proxy env before stopping (a full pre-stop re-render was deliberately
rejected: stop must operate against the *installed* unit contract), and
aborts if the tenant cannot be stopped rather than upgrading a still-running
tenant. For manually updated checkouts, use `render-units <tenant>` followed
by `restart-tenant <tenant>` only after the fleet migration succeeds.

Updating a source checkout alone does not repair installed units. Keep the
repaired units on rollback; restore/update compatible proxy code instead of
restoring the URL-interpolating renderer. Root-owned conf.d overrides remain
trusted operator shell configuration.

**Sibling render-site audit:**

| Sites | Values entering privileged shell code |
|---|---|
| Main daemon, XMPP bridge, WeeChat, WeeChat/DarkIRC adapters | Computed tenant paths, executable paths and operator defaults; env-file contents are loaded by the post-drop launcher, not copied into heredocs. |
| PostgreSQL, vision, voice, DarkIRC daemon | Constructed container/config paths, registry ports, account IDs and admin-selected runtime/policy values; no tenant env values are interpolated. |
| conf.d generation | Dependency names constructed from the sanitized tenant name and registry feature flags; the main daemon's existing operator conf.d content is preserved as configuration, not sourced by the renderer. |
| Proxy (`08-units-openrc.sh`) | The `read_tenant_env_value` result is used for normal render-time validation only. The endpoint never enters generated shell text, and fleet neutralization does not read it at all. |
| Worker units (`09-worker-config.sh`, `render_worker_openrc_unit`) | Sanitized tenant/worker names, computed home and container name, account ID, runtime path and registry health port; no tenant env values. |
| Container babysitter (`02-containers.sh`, `render_container_babysitter_unit`) | Constructed container/log paths, tenant name, home and account ID supplied by the admin lifecycle; no tenant env values. |

This audit covers the tenant-env-to-shell interpolation class. It relies on
the existing admin trust boundary for registry/configuration and executable
paths, and the public `render-units` path's tenant-name sanitization.

**Sibling request-text audit (WI#1014):** root also builds curl request text
from tenant-read credentials when it probes loopback endpoints (bridge
`/v1/status`, the gateway readiness and TUI probes, and the SSH/DarkIRC/Brave
secret uploads). curl expands backslash escapes in `-K` config strings and
parses `-H`/`--header @-` text by line, so a value carrying a quote, a
trailing backslash or a real CR/LF could add a header — or a second request —
on root's connection. Every such site now routes the value through
`curl_config_escape`, which escapes backslashes and double quotes and refuses
control characters, and sites that hand the value to curl as header text
refuse control characters via `header_value_is_single_line`. Both live in
`mt-admin-lib/00-common.sh`; a new site must use them rather than
interpolating the credential. Escaping keeps quotes working (a token with a
double quote still authenticates), and
`test-mt-admin-xmpp-bridge-verification.sh` asserts the single-request wire
shape against a raw socket.

`ic/scripts/tests/test-proxy-openrc-env-boundary.sh` renders and parses the
actual init scripts with command-substitution, backtick and quote-breakout
fixtures. It simulates OpenRC sourcing/argument handling using `/bin/sh`,
checks `command_user`, then executes the real launcher and proxy configuration
parser as a non-root tenant. It also covers env edits after rendering, missing
startup data and unsafe env-file rejection on both init systems. The harness
explicitly invokes all six tests in `test_lunarwing_proxy.py`, including the
local HTTP forwarding smoke test, in the shell-harness CI lane. The rollout
harness simulates fleet-wide dependency scanning and checks that legacy units
block stop/status/update, while the upgrade harness pins neutralize/validate/stop
ordering and the `--skip-render` exception.

## PostgreSQL

Each tenant gets its own Docker/Podman container named `lunarwing-pg-<name>`, bound to `127.0.0.1:<allocated-port>:5432`. The user and database are both `lunarwing`; the **password is a per-tenant random hex string** generated at `add-tenant` time, stored in `…/env/pg.secret` (0600, tenant-owned) and woven into the daemon's `DATABASE_URL`. Tenants created before this change keep their original `lunarwing` password until rotated — run `lunarwing-mt-admin.sh rotate-pg-password <name>` to move them onto a random one (it runs `ALTER ROLE`, updates `pg.secret` + `DATABASE_URL`, and prompts for a restart).

The container is created with `--restart unless-stopped` so it survives host reboots when using Docker. Podman has no daemon to honor that policy, so each tenant's container gets a first-class **supervised unit** instead:

- **OpenRC** — a dedicated `/etc/init.d/lunarwing-pg-<name>` service (which the main daemon `need`s) `podman start`s the container and waits for `pg_isready`; supported workers get `/etc/init.d/lunarwing-{pebble,opencode,kimi}-<name>` the same way. See the [Gentoo tenant guide](guide-for-spin-up-gentoo-tenants.md).
- **Podman + systemd (rootless)** — a per-tenant **Quadlet** `.container` at `~/.config/containers/systemd/lunarwing-pg-<name>.container` (`Restart=on-failure`, `HealthCmd=pg_isready`), which the podman user-generator turns into `lunarwing-pg-<name>.service` at `daemon-reload`. This supersedes the older `podman generate systemd` approach. See the archived [`MT_SYSTEMD_PARITY.md`](../internal/history/proposals/MT_SYSTEMD_PARITY.md) implementation plan.

### Image inventory and security refresh

`PG_IMAGE` defaults to the reviewed PostgreSQL 16.16 / pgvector 0.8.7 OCI index `docker.io/pgvector/pgvector:pg16@sha256:484e838076e04939d27d3e176e91c86eea96236126023be8d3059761122e579f`. The PostgreSQL integration CI service uses the same reference; `ci-config` rejects drift. `LUNARWING_MT_PG_IMAGE` remains an explicit mirror/override knob, but production overrides should also name a reviewed digest rather than a floating tag.

Record the running image and server version on every host, for every tenant, before and after the 2026-11-12 security refresh:

```bash
sudo ic/scripts/lunarwing-mt-admin.sh pg-image-status sparkie
sudo ic/scripts/lunarwing-mt-admin.sh refresh-pg-image sparkie
sudo ic/scripts/lunarwing-mt-admin.sh pg-image-status sparkie
```

Save all three outputs in the host's WI#664 inventory record. The refresh command itself also prints the before/after records. `image_id` is the container image content ID, `image_reference` is the reference used to create it, and `server_version` comes from `SELECT version()`; `unavailable` is an uninspected value, not evidence of a patched server.

The refresh needs no dump/restore for a PostgreSQL minor release. It pulls first, then runs `postgres --version` from that pulled image in a disposable container in the tenant's store, without network access, tenant data mounts, or injected credentials. The probe bypasses the image's default entrypoint and never pulls again. An unreadable, unrecognized, or below-floor PostgreSQL 16 image version refuses the refresh **before any service stops** (except the explicit PostgreSQL 16 rollback acknowledgement below). Any major other than 16 is always refused before service stop; a major upgrade is never an image swap. It requires the exact named volume `lunarwing-pg-<name>` and, when a container exists, verifies that it mounts that volume at `/var/lib/postgresql/data`. Legacy container-local, anonymous-volume, and bind-mounted data are refused before anything stops. It preserves the daemon's prior active/stopped state, recreates only the PostgreSQL container on that volume, and requires `pg_isready`, the installed extension row, a real `SELECT '[1,2,3]'::vector` query with `ON_ERROR_STOP`, and a second version check of the running server (major 16 and `server_version_num >= 160016`). A failed `SHOW server_version_num` probe retries within the same 120-attempt readiness budget instead of ending the refresh on its first transient error. Systemd explicitly re-renders the image and reloads the Quadlet; OpenRC stops the `-sup` supervisor before replacement and attempts to restart it after the database. An absent/failing optional supervisor warns but does not bypass the database gates. A stopped daemon is not started merely because its database was refreshed. **The database itself is left running**, including when the daemon and database were stopped before the refresh; use `stop-pg <name>` afterwards if required.

**Debian base and collation (WI#1124):** pgvector ships the Debian base as part of the release (`ARG DEBIAN_CODENAME=bookworm` in v0.8.7, `trixie` in v1.0.0), so a future reviewed digest that picks the default index instead of the base-explicit variant moves the base silently. Starting a bookworm-created datadir on a trixie image changes the glibc collation provider: PostgreSQL records a new `datcollversion` and every collation-dependent index needs `REINDEX`. The version gates cannot see that, so `refresh-pg-image` also compares the replacement image's `/etc/os-release` `VERSION_CODENAME` against the base the retained volume was created on — resolved from the running container's image, or from the Quadlet `Image=` when a `--rm` unit left no container behind. Both probes read image metadata in a disposable, networkless, read-only container with no tenant data mounted, no injected secrets, and no pull. A mismatch **refuses before any service stops**, names both bases and the REINDEX consequence, and is bypassed only by an explicit, tenant-scoped acknowledgement:

```bash
sudo env LUNARWING_MT_PG_ALLOW_BASE_CHANGE=sparkie \
  ic/scripts/lunarwing-mt-admin.sh refresh-pg-image sparkie
```

The acknowledgement is a tenant NAME, not a global boolean, so a stray `export …=1` cannot authorize the swap for other tenants. After an acknowledged swap, `REINDEX` the collation-dependent indexes: `users.email`, `user_identities (provider, provider_user_id)`, `idx_user_identities_email`, `reflex_patterns (user_id, normalized_pattern)`, and the `V1__initial.sql` text-path indexes such as `idx_conversations_channel` (`api_tokens.token_hash` is `BYTEA` and the `content_tsv` GIN indexes a `tsvector`, so neither is affected). When either base cannot be determined — a non-Debian image, no recorded image, an unreadable probe — the refresh still runs but warns that a base swap would not have been detected. Separately, the refresh records `pg_database.datcollversion` before the swap and compares it afterwards; a change prints a loud warning with the same REINDEX list but does **not** fail a healthy replacement, and an unreadable collation probe is retried and then skipped with a warning rather than failing the gate. Prefer the base-explicit `1.0.0-pg16-bookworm` variant at the next reviewed-digest refresh so glibc stays identical; see [the pgvector 1.0 assessment](PGVECTOR-1.0-ASSESSMENT.md).

A replacement or health failure returns nonzero, retains the named volume, and leaves an originally active daemon stopped. Inspect `pg-image-status` and the container logs before running `start-tenant <name>`; do not remove the volume to clear a failed gate. Run the refresh for each tenant sequentially on each host. A normal `upgrade-tenant` does not substitute for this operation: ordinary starts and unit re-renders **retain the existing Quadlet `Image=`**, while only `refresh-pg-image` explicitly replaces it. Fresh tenants use the reviewed default. OpenRC/Docker ordinary starts reuse their existing containers. Quadlet recreates containers at every unit start: test installations that used MR !2413's pre-fix head `78868f063` may already have rendered the changed image and could switch on restart/reboot. That was unmerged MR code, not a released upgrade path; record those test installations' inventory **before the first restart with corrected mt-admin**, then use the explicit refresh. Retained legacy floating tags still depend on the tenant's local tag mapping; pin them through the refresh rather than manually pulling/repointing the tag. Always inventory the actual image instead of assuming it matches the fleet default.

If ordinary start/upgrade refuses a Quadlet with a missing, empty, or ambiguous `Image=` line, run `sudo ic/scripts/lunarwing-mt-admin.sh refresh-pg-image <name>`. Its image preflight runs before stopping services; it then explicitly rewrites the unit with the configured image and performs the normal guarded refresh. It does not delete the data volume. Check the unit and recorded image first rather than silently falling back to a potentially different default.

**Extension version:** replacement updates image libraries, not the database's installed extension catalog version. An existing pgvector 0.8.6 remains 0.8.6 even though this image offers 0.8.7. The server loads `vector.so` from the replacement image, so the packaged C library is the new one while the catalog still reads 0.8.6; that is what the package-level update covers, and it is the part the 2026-11-12 advisory is about. The image also ships `vector--0.8.6--0.8.7.sql`, and that script changes catalog comments only. Measured 2026-11-19 in a disposable rootless Podman pair: a database created by the 0.8.6 / PostgreSQL 16.15 image was moved onto the pinned 16.16 / 0.8.7 image on the same volume and reported `server_version_num=160016` with `vector 0.8.6`, answered a real `<=>` ordering query, then `ALTER EXTENSION vector UPDATE` moved the catalog to 0.8.7 with the same query result. The SQL-level update is therefore optional for the CVE fix but safe to run unattended, and it stays operator-run: the refresh never performs it implicitly. Inspect with `mt-admin psql <name> -c "SELECT extversion FROM pg_extension WHERE extname = 'vector'"`; update with `mt-admin psql <name> -v ON_ERROR_STOP=1 -c 'ALTER EXTENSION vector UPDATE'` and recheck.

**Minor-image rollback:** keep the previous reviewed image digest from the before record (the refresh does not prune it). Set `LUNARWING_MT_PG_IMAGE` to that digest and rerun `refresh-pg-image`. If emergency rollback requires a PostgreSQL 16 version below 16.16, the default security floor refuses it; explicitly acknowledge that tenant only:

```bash
sudo env LUNARWING_MT_PG_IMAGE='<previous-pg16-digest-reference>' \
  LUNARWING_MT_PG_ALLOW_UNPATCHED=sparkie \
  ic/scripts/lunarwing-mt-admin.sh refresh-pg-image sparkie
```

This warns at both version checks, retains the volume and still requires readiness and a working vector library. The acknowledgement cannot permit a pre-16 major at either the image preflight or the running-server gate. It reintroduces the fixed CVEs; isolate the tenant and restore the patched image promptly. This is not a major-version downgrade or an extension-schema rollback: if an extension update or schema migration has occurred, assess compatibility and use the backup recovery plan instead. Keep before/after records for rollback too.

**Restore safety:** `pg_restore` runs inside the tenant container, and a crafted archive makes it run code as the user invoking it. The same class covers `pg_dump` tar-format output from a compromised source, which can execute through the restore script. Refresh that container to 16.16 or newer before restoring any dump received from another host or any archive whose provenance is not fully trusted. The five-byte `PGDMP` check is only a format check; it does not make a crafted archive safe. Do not use legacy rollback/restore helpers against an unrefreshed container for such archives. Host-side client tools carry the same exposure: refresh `psql`, `pg_dump` and `pg_restore` on hosts and workstations used outside the pinned container before handling untrusted or cross-host archives. LunarWing's own backups use `pg_dump -Fc` inside the tenant container, not incremental or physical base backups; an operator who runs those separately must take a new full backup and follow upstream's 2026-11-12 release announcement for the reindexing steps.

The daemon still uses the cluster-superuser role `lunarwing`. WI#664 deliberately does not introduce a second role: migration, extension ownership, backups, and least-privilege SQL boundaries need a separate design and rollout. Until then, host root can issue arbitrary SQL through `mt-admin psql`, anyone with the tenant OS credential and loopback database access has the same role, and the daemon's fixed SQL runs with superuser authority. The built-in workspace search paths bind caller text as parameters and do not expose a general arbitrary-SQL tool; adding an SQL-capable MCP/shell extension changes this assessment and requires a new privilege review.

## Container Runtime

The script supports both Docker and Podman. Detection priority:

1. `LUNARWING_CONTAINER_RUNTIME` env var override (`docker` or `podman`) — persisted machine-wide on use
2. Saved choice in `/etc/lunarwing/container-runtime`
3. If only Podman is installed, use Podman
4. Otherwise default to Docker

All container operations use the detected runtime — no Docker-specific commands are hardcoded.

## Build Serialization

Only one tenant builds at a time, enforced by an flock on `/run/lunarwing/mt-admin/build/lunarwing-build.lock` (WI#762: a root-created tree, not `/run/lock`, which Debian creates 1777). This prevents OOM on memory-constrained hosts when multiple tenants need to compile Rust.

### Root lock tree (WI#762)

Every privileged mt-admin lock lives under one root-created tree:

```
/run/lunarwing/mt-admin/           0755 root
├── build/lunarwing-build.lock     0700 dir, <tenant>.upgrade siblings
├── darkirc/<scope>.lock           0700 dir (DarkIRC writer locks)
└── locks/<tenant>.lock            0700 dir (lifecycle locks, build-stage markers)
```

- `sudo scripts/lunarwing-mt-admin.sh init-lock-tree` creates the tree; on systemd it also writes `/etc/tmpfiles.d/lunarwing-mt-admin.conf` so the tree exists at boot before any tenant account can act. OpenRC tenant units repeat the creation in `start_pre`, and `add-tenant` / every lock acquisition re-assert it.
- A pre-existing directory or lock file that is not root-owned `0700`/`0600`, or that is a symlink, is refused with one line naming the path and the way out (`rm -rf '<path>'` as root, then rerun). Root never follows a link when it opens a lock file and never truncates one: lock opens use `<>` plus a descriptor/path identity check.
- `LUNARWING_MT_LOCK_ROOT` (and the per-lock `LUNARWING_MT_BUILD_LOCK`, `LUNARWING_MT_LIFECYCLE_LOCK_DIR`, `LUNARWING_MT_DARKIRC_WRITER_LOCK_DIR`) override the paths, and overrides are validated by the same checks rather than trusted.
- Hosts upgraded from an older mt-admin keep their stale `/run/lock/...` directories; the locks are flock-only, so nothing migrates, but a command still running from the old version holds the old path until it exits. Reboot or wait for it to finish before upgrading.

```bash
# Build one tenant
sudo scripts/lunarwing-mt-admin.sh build-tenant ruffles

# Build all tenants sequentially
sudo scripts/lunarwing-mt-admin.sh build-all

# Include WASM extensions
sudo scripts/lunarwing-mt-admin.sh build-all --with-wasm

# Include worker images
sudo scripts/lunarwing-mt-admin.sh build-all --with-pebble --with-opencode --with-kimi

# Build worker images standalone
sudo scripts/lunarwing-mt-admin.sh build-pebble-worker
sudo scripts/lunarwing-mt-admin.sh build-opencode-worker
sudo scripts/lunarwing-mt-admin.sh build-kimi-worker
```

## Security Considerations

- Env files are mode `0600`, owned by the tenant user
- Gateway tokens are auto-generated (64-char hex) per tenant
- Secrets master keys are unique per tenant
- Each tenant runs in its own user scope (cgroup on systemd)
- PostgreSQL containers bind to `127.0.0.1` only
- All HTTP services bind to `127.0.0.1` by default
- Systemd units include `NoNewPrivileges=true`. Tenant daemons render
  `PrivateTmp=false` deliberately: systemd runs an unprivileged user-scope
  unit that requests any mount-namespace sandboxing (`PrivateTmp=` among
  others) in an identity-mapped user namespace with `PrivateUsers=self`
  forced, and there host-root-owned files stat as `nobody:nobody`, so OpenSSH
  rejects `/etc/ssh/ssh_config.d/*` (WI#991). Tenants stay isolated by their
  own UID, and because the daemon no longer gets a private tmpfs, mt-admin
  gives each tenant a 0700 scratch directory (`<tenant_home>/lunarwing/tmp`)
  and points `TMPDIR` at it — as an `Environment=TMPDIR=` default in the
  daemon unit (or the equivalent OpenRC default) and as a `TMPDIR=` line in
  `lunarwing.env`, which wins over the unit default, so attachments, `http`
  `save_to` downloads and builder output never land in the host-wide `/tmp`.
  The directory is created by `add-tenant`, by `render-tenant-units` and by
  `upgrade-tenant`; tenants created earlier pick the line up on their next
  `upgrade-tenant` (an operator-set `TMPDIR` is preserved).

  Verified live on systemd 262 / OpenSSH 10.6p2 (the same implication
  applies from 258 on, when `DelegateNamespaces=` was added): a
  `systemd-run --user` unit with `PrivateTmp=yes` runs in a private user
  namespace (`/proc/self/ns/user` differs from the init namespace), and
  inside it `/etc/ssh/ssh_config.d/20-systemd-ssh-proxy.conf` stats as
  `nobody:nobody 777` while `ssh -G` exits 255 with `Bad owner or
  permissions`. `PrivateUsers=no` and `DelegateNamespaces=` each fail to
  prevent the namespace; `PrivateTmp=no` keeps the unit in the init user
  namespace, where the same `ssh -G` exits 0, and a plain
  `systemd-run --user` transient service (the workload path) also stays in
  the init namespace. Rootless podman in the same switch: `podman info`
  succeeds in a `PrivateTmp=no` unit and fails in a `PrivateTmp=yes` one
  (`newuidmap: Could not set caps`), so the daemon's own sandbox calls keep
  working and the property was never an option for tenant units.

## Environment Variables

### Tenant `lunarwing.env`

| Variable | Default | Description |
|----------|---------|-------------|
| `SSH_API_TOKEN` | random per-tenant token | Dedicated bearer credential for every SSH host/key API route. Missing values leave the SSH API unmounted. `add-tenant` writes it; `configure-ssh` and staged-key startup backfill it atomically for older tenants without rotating an existing token. |

### Host/operator environment

| Variable | Default | Description |
|----------|---------|-------------|
| `LUNARWING_SERVICE_MANAGER` | auto-detect | Force `systemd` or `openrc`. An override that contradicts the host's PID-1 markers (`/run/systemd/system`, `/run/openrc/softlevel`) is refused before any write. |
| `LUNARWING_SERVICE_MANAGER_FORCE` | unset | Set to `1` only for an image build or chroot: permit an override that contradicts a host PID-1 marker. Still refused when the ports registry holds any tenant (an entry alone counts, even without its unit file). |
| `LUNARWING_MT_OPENRC_MARKER` | `/run/openrc/softlevel` | **Test-only.** Treat this path as the OpenRC PID-1 marker. It changes which manager the host probe reports, so it also switches off the contradicting-override refusal and changes the manager `health.env` records for that host. Never set outside a test. |
| `LUNARWING_MT_SYSTEMD_MARKER` | `/run/systemd/system` | **Test-only.** Same for the systemd marker. Never set outside a test. |
| `LUNARWING_CONTAINER_RUNTIME` | saved choice, else auto-detect | Force `docker` or `podman`; an explicit choice is persisted in `/etc/lunarwing/container-runtime` |
| `LUNARWING_MT_PROFILE` | `release` | Build profile. Keep `release` for production and routine verification; do not use full debug builds. |
| `LUNARWING_MT_BUILD_JOBS` | `$(nproc)` | Explicit Cargo job cap for tenant builds |
| `LUNARWING_MT_SOURCE_REPO` | repository root | Source checkout cloned for each tenant |
| `LUNARWING_MT_TENSORZERO_URL` | (empty — required at `add-tenant` since WI#330) | Upstream LLM URL and proxy upstream default |
| `LUNARWING_MT_LLM_BASE_URL` | empty | Fleet default `LLM_BASE_URL`; empty selects the local proxy when enabled, otherwise `LUNARWING_MT_TENSORZERO_URL` |
| `LUNARWING_MT_PG_IMAGE` | reviewed PostgreSQL 16.16 / pgvector 0.8.7 digest | Tenant PostgreSQL image override; use a reviewed digest, not a floating tag |
| `LUNARWING_MT_PG_ALLOW_UNPATCHED` | empty | Emergency minor-image rollback only: exact tenant name acknowledges a PostgreSQL 16 version below 16.16; does not bypass vector/readiness gates |
| `LUNARWING_MT_BACKUP_DIR` | `/var/lib/lunarwing-backups` | PostgreSQL dump root |
| `LUNARWING_MT_BACKUP_KEEP` | `7` | Dumps retained per tenant; `0` keeps all |

## Command Reference

This is a compact operator reference, not the parser's exhaustive help. Run
`sudo ic/scripts/lunarwing-mt-admin.sh help` for every current flag and worker,
backup, migration, DarkIRC, and configuration subcommand.

```
init-lock-tree                   Create /run/lunarwing/mt-admin (root 0755,
                                 leaves 0700) and, on systemd, the
                                 tmpfiles.d drop-in that recreates it at boot
add-tenant <name> [options]      Create user, allocate ports, clone repo,
                                 generate env, render and install services
add-tenants <names> [options]    Apply the same options to comma-separated names
  --docker-group                 Add user to docker/podman group (opt-in:
                                 not needed for rootless podman; only to
                                 reach a shared rootful daemon socket)
  --enable-proxy                 Provision the optional TensorZero proxy
  --enable-darkirc               Provision DarkIRC daemon and adapter
  --with-pebble                  Select Pebble for these tenants
  --with-opencode                Select OpenCode for these tenants
  --with-kimi                    Select Kimi Code for these tenants
  --xmpp-jid <jid>               XMPP JID for add-tenant
  --xmpp-domain <domain>         XMPP domain for add-tenants
  --llm-base-url <url>           Explicit daemon LLM endpoint
  --no-health                    Skip host health-pipeline installation
  --no-ssh                       Skip SSH harness provisioning
  --no-weechat-bootstrap         Skip relay auto-bootstrap

remove-tenant <name>             Stop services and deallocate ports
  --purge                        Also delete the OS user and home, including a
                                 former home left by an already-gone account

build-tenant <name>              Build one tenant (flock-serialized)
build-all                        Build registered tenants sequentially
  --with-wasm                    Also build WASM extensions
  --require-wasm                 Fail rather than preserve stale WASM (build-tenant)
  --with-pebble                  Also build the shared Pebble image (operator archive of validated tenant commit)
  --with-opencode                Also build the shared OpenCode image
  --with-kimi                    Also build the shared Kimi Code image
  --with-toolchains              Use full toolchain OpenCode/Kimi images

install-wasm <name>              Install built WASM artifacts and refresh the
                                 installed-artifact provenance record
verify-extensions <name>         Prove every installed WASM artifact is current
                                 against its build release, source commit and
                                 registry baseline (WI#1085)
refresh-extensions <name>        Rebuild and reinstall WASM artifacts, refreshing
                                 the record even when no source changed
refresh-extensions-all           Refresh every registered tenant (one failure
                                 does not stop the others)

build-pebble-worker              Build the Pebble image
build-opencode-worker            Build the OpenCode image
build-opencode2-worker           Build the OpenCode 2 image
build-kimi-worker                Build the Kimi Code image
  --no-cache                     Force a clean image rebuild

configure-pebble <name>          Set Pebble API key/model
configure-opencode <name>        Set OpenCode model/base URL
configure-opencode2 <name>       Set OpenCode 2 model/base URL
configure-kimi <name>            Set Kimi model/base URL/API key file
configure-worker-tools <n> <w>   Set/clear a worker's proxied tool grant

start-tenant <name>              Start core and selected optional services
stop-tenant <name>               Stop all tenant services
restart-tenant <name>            Stop then start
start-worker <name> <worker>     Start one selected worker
stop-worker <name> <worker>      Gracefully stop one worker
restart-worker <name> <worker>   Restart one worker
kill-worker <name> <worker>      Emergency zero-grace worker stop
                                 workers: pebble, opencode, kimi, opencode2
render-units <name>              Re-render units without restarting
patch-env <name>                 Add missing current environment values
rotate-pg-password <name>        Rotate the tenant PostgreSQL password
psql <name> [args...]            Read-only psql inside the tenant PG container
daemon-pid <name>                Print the tenant daemon PID (validated as
                                 tenant-owned; exits non-zero when
                                 unresolvable — treat as uninspected)

backup-tenant <name>             Create a custom-format PostgreSQL dump
restore-tenant <name> <file>     Destructive restore; requires --yes
list-tenants                     Show all tenants with ports
status <name>                    Detailed init-agnostic tenant status
tokens [name]                    Print gateway auth tokens
doctor                           System dependency and health checks
```

On OpenRC, `stop-worker` and `kill-worker` persist operator intent and remove
both direct worker and `-sup` babysitter units from every runlevel. Later
`start-tenant` calls and health remediation leave that worker stopped until
`start-worker` (or `restart-worker`) restores desired-running state and boot
persistence. Unselected workers receive same stale-unit cleanup.

## Relationship to Test Harness

The test harness (`ic/scripts/lunarwing-xmpp-test-env.sh`) provides `mt-init`,
`mt-up`, `mt-verify`, and `mt-down` for ephemeral multi-tenancy testing under
`${LUNARWING_MT_ROOT:-/tmp/lunarwing-mt}-{a,b}`. It runs both tenants as the
current user. `mt-up` uses user systemd on systemd hosts, launchd on macOS, and
direct PID management on OpenRC or unknown init systems; it does **not** test
production OpenRC units.

The production admin script (`lunarwing-mt-admin.sh`) is for persistent deployments with proper OS-level isolation. Key differences:

| Aspect | Test harness | Production admin |
|--------|-------------|-----------------|
| Users | Current user only | Dedicated OS user per tenant |
| State | `${LUNARWING_MT_ROOT}-{a,b}` | `/home/<tenant>/lunarwing/` |
| Services | User systemd, launchd, or direct fallback | User systemd with linger or system OpenRC |
| Ports | Fixed A/B offsets | Registry-allocated blocks |
| Build | Shared build artifacts | Per-user builds, flock-serialized |
| PostgreSQL | One isolated container per harness tenant | Per-tenant containers |
| Lifecycle | Ephemeral (test and discard) | Persistent (survives reboot) |

## Health Checks

The host-global infrastructure health suite (`ic-infrastructure-health-check/`)
auto-detects the init system and checks every registered tenant:

- **systemd**: `health-systemd.sh` discovers tenant user managers and checks
  their units, restart counts, and timer metadata.
- **OpenRC**: `health-openrc.sh` discovers `/etc/init.d/lunarwing-*` and
  `xmpp-bridge-*`, which includes core, sidecar, worker, and babysitter units.

Registry feature flags keep intentionally disabled WeeChat, proxy, DarkIRC, and
worker services classified as `skipped`; retired Nanocode units remain visible
but cannot degrade host health. LunarVision health ports are discovered per
tenant from `vision_health` in `/etc/lunarwing/ports.json`, so multi-tenant hosts
must not force any single-node target. Without registry targets the dedicated
single-node operational listener is `127.0.0.1:8089`; `8088` is the API listener.
`SERVICES="svc1 svc2"` remains an intentional OpenRC override.

A tenant with `vision.mode = "disabled"` (WI#1136) declares that it runs **no**
vision service, and is left out of the LunarVision target list entirely rather
than probed or reported healthy. This is required because `vision_service` /
`vision_health` are reserved for every tenant, including pre-vision tenants that
never had a sidecar — port presence does not imply service presence. An **absent**
`vision` stanza still means `local`, so a genuinely broken sidecar is still
probed and still critical. The v19 registry migration
(`ic/scripts/migrate-ports-v19.sh`) records `disabled` for tenants with no stanza
and no trace of a sidecar; see
[TENANT-CONFIGURATION.md](TENANT-CONFIGURATION.md#tenants-with-no-lunarvision-sidecar-wi1136).

`upgrade-tenant` refreshes the host-global health/self-heal scripts from the
current mt-admin tree when the managed health launcher is installed. A removed
pipeline leaves its old script copy on disk; that copy alone does not cause an
upgrade to reinstall or schedule it. The existing `health.env` retains operator
settings (the installer only reconciles its managed init-system and registry
paths). `LUNARWING_MT_HEALTH_ENABLED=false` disables new auto-installs, not
refreshes of an already-installed host-global pipeline.

Force init detection only when necessary with
`LUNARWING_SERVICE_MANAGER=systemd` or `LUNARWING_SERVICE_MANAGER=openrc`. The
override is checked against the host's PID-1 marker before any command runs and
refused, with no account or `/etc` write, when it names the other manager; the
refusal names both the requested and the detected value, and it stops commands
that run under the tenant lifecycle lock as well. Image builds and chroots
without either marker are accepted with one warning line,
and `LUNARWING_SERVICE_MANAGER_FORCE=1` permits a contradicted override only
while the ports registry holds no tenant; a forced run prints its warning once.
`health.env` records the manager the host probe reports; only a host with
neither marker (image build/chroot) falls back to the override. The
`LUNARWING_MT_OPENRC_MARKER` and `LUNARWING_MT_SYSTEMD_MARKER` variables are a
test-only seam: they replace the probe paths and therefore also switch off the
refusal for the manager they name.

## Routine System Improvements

All tenants benefit from the routine resilience features:

- **Native retry with backoff**: When a routine fails with a retryable error (LLM timeout, empty response, execution timeout), it is automatically retried with exponential backoff. Per-routine `RetryPolicy` defaults: 3 retries, 60s initial delay, 2x backoff, 1h max delay. Retries use the existing `next_fire_at` column and cron ticker — no extra infrastructure. Non-retryable errors (auth, config, DB) skip retry entirely.
- **Lightweight timeout**: Lightweight routine executions are wrapped in `tokio::time::timeout` (default 300s, configurable via `ROUTINES_LIGHTWEIGHT_TIMEOUT_SECS`)
- **Lightweight tool-round budget (WI#291)**: a tool-enabled lightweight routine gets `min(max_tool_rounds, ROUTINES_LIGHTWEIGHT_MAX_ITERATIONS, 10)` tool-calling rounds, then one final text-only reply. Since 2.1.5.0 `max_tool_rounds: N` means N tool rounds (previously N−1): `1` now allows one tool round instead of none, a default routine (3) can make up to four model calls per run instead of three, and the hard limit is 10 (the nominal 20 was silently capped at 5; rows stored above 10 run with 10). A provider-recovery retry (at most one per run) adds a call but does not use up a round. `add-tenant` writes `ROUTINES_LIGHTWEIGHT_MAX_ITERATIONS=6` for new tenants (an existing value is preserved on re-provision; `upgrade-tenant` and `patch-env` do not add it, so existing tenants keep the daemon default of 3 until an operator sets it and restarts the tenant). The variable is a ceiling: it does not lift a routine's own `max_tool_rounds` (3 unless set). Tenant chats run on Engine V2 by default, where the `routine_*` tools redirect to mission tools, so an operator raises one routine with `lunarwing routines edit --name <routine> --max-tool-rounds <n>` run as the tenant ([TENANT-CONFIGURATION.md](TENANT-CONFIGURATION.md#lightweight-routine-tool-rounds-wi291)); `routine_update` does the same from a legacy-engine (v1) chat. When a run uses up its rounds, the final reply names the knob that bounded it (both, when the routine's value equals the cap). Longer runs need the timeout above to fit.
- **Stuck-run sweeper**: On every cron tick, the engine sweeps lightweight runs stuck in `running` beyond the timeout threshold and marks them as failed, unblocking the routine for future fires
- **FullJob crash recovery**: `sync_dispatched_runs()` recovers orphaned full-job runs from previous process crashes

These mechanisms prevent a single failed routine from permanently blocking itself due to a stale `running` status in the database.

## Troubleshooting

### A tenant's systemd user manager is dead

On systemd, a lingering tenant's `user@<uid>.service` can die (a SIGKILL leaves
it `failed`; the unit has `Restart=no`, and linger only starts it at boot). All
of its user units go with it, and `systemctl --user` then fails with
`Failed to connect to user scope bus`. mt-admin detects this once per verb,
before its first `systemctl --user` call, and prints one line naming the unit
and the recovery command instead of a line per unit:

```
ERROR: tenant 'spitfire': systemd user manager user@1011.service is failed and its user bus is unreachable; its user units are treated as down. Recover with: systemctl start user@1011.service
```

`start-tenant` and `restart-tenant` run that `systemctl start` themselves, wait
for the bus, and let the units the manager starts on its own settle before
continuing; if the manager does not come back they exit non-zero with the line.
`stop-tenant`, `status` and `remove-tenant` report the line once and treat the
tenant's user units as down (the dead manager already took them down).

The probe runs once per tenant per mt-admin process. Its answer and the
"already said" flag are kept in a per-process directory, so a caller that
reads the wrapper through a command substitution does not re-probe and does
not print a second line. A call that sends stderr to `/dev/null` does not use
the line up; the next call that keeps stderr prints it. Where that directory
lives is chosen once, when mt-admin starts: inside the lifecycle lock
directory when mt-admin owns it with mode 0700 and it is not a link, otherwise
in `TMPDIR` (so the first run after a boot, before the lock directory exists,
uses `TMPDIR`). The answer does not trust `loginctl show-user` alone: logind
keeps a user only while one of its units is active, so a lingering tenant whose
record is gone falls back to logind's own marker,
`/var/lib/systemd/linger/<name>`.

`LUNARWING_MT_USER_MANAGER_CACHE_DIR` and `LUNARWING_MT_LINGER_DIR` are
test-only seams for the harness. The first replaces the cache directory and
carries no per-process tag, so an answer written there outlives the run that
wrote it; the second replaces logind's marker directory. Do not set either on a
host.

The health pipeline reports the condition independently of mt-admin.
`health-systemd.sh` records one `metrics.instances[]` entry per lingering
tenant and judges the manager from `user@<uid>.service` on the system bus. A
down manager (`failed`, `inactive`, `maintenance`) leaves the tenant with zero
observable units, so self-heal targets the synthetic monitor-only identity
`systemd@<tenant>` instead of a unit: it grace-tracks, pages once through the
normal cooldown and notifier, and restarts nothing. `HEALTHCHECK_NOTIFY` stays
off on multi-tenant hosts — the escalation is the page. The page names
`systemd@<tenant>` and carries the recovery command
(`systemctl start user@<uid>.service`); once the manager is back, the next
healthy instance clears the escalation state. A unit that has hit its start
limit refuses `start` ("start request repeated too quickly") until
`systemctl reset-failed user@<uid>.service`; the recovery command alone is not
enough for that shape. Only a known down state counts as
dead: a tenant whose bus refuses while `user@<uid>.service` is `active` keeps a
healthy instance, and if the component is degraded with no unit and no failing
instance self-heal pages the bare `systemd` identity instead — that shape needs
manual triage, and the report's issues name the tenant and the probe failure.

Only the parts that need the user bus are skipped. A worker started under the
system runtime (`MT_ROOTLESS=false`, i.e. Docker or rootful podman, with
`--restart unless-stopped`) outlives the user manager, so `stop-worker` still
asks the runtime to stop the worker and its task container. `status` with a dead
manager prints the line, the tenant header, and exits 0.

With rootless Podman, `stop-tenant` cannot release the worker egress namespace
keeper (`lw-egress-keeper-<tenant>`) while the manager is down: `pod rm` needs
the user bus, and without it Podman prints its own bus errors and leaves the
pod. The keeper is therefore kept on purpose, and the stop says so in one line,
with the recovery command, and still exits 0:

```
worker-egress: kept namespace keeper lw-egress-keeper-spitfire on purpose: systemd user manager user@1011.service is down and rootless podman cannot remove the pod without its user bus; the next start validates it before use; recover with: systemctl start user@1011.service
```

The kept pod keeps running, not just as a stopped record: its infra container
is up after the stop, so the tenant's Podman store shows
`lw-egress-keeper-<tenant>` as `Running` until the next start (measured on
Arch Linux with systemd and rootless Podman). The next
`start-tenant` validates the surviving keeper
(`validate_keeper` in `ic/scripts/lunarwing-worker-egress-guard.sh`) before
starting or adopting it, so a keeper left by such a stop is never used
unvalidated. A `restart-tenant` removes it during the stop phase, once the
started manager's bus is back — Podman may print one cleanup line for the
stale netns — and the start then creates a fresh keeper; a following
`mt-admin worker-egress <tenant>` reports that keeper's containers attached
and the filter live. If the surviving keeper no longer starts, the guard fails
closed and names it. Before manually removing it, recover the user manager,
stop the tenant's workers, and confirm the pod is the managed keeper (label
`lunarwing.purpose=worker-egress-keeper`, with only its infra container). Use
the tenant's own Podman store, as mt-admin does, then retry the start:

```bash
tenant='your-tenant' # Replace with the affected tenant name.
(
  cd / || exit 1
  uid="$(id -u "$tenant")" || exit 1
  home="$(getent passwd "$tenant" | cut -d: -f6)"
  [ -n "$home" ] || exit 1
  exec sudo -u "$tenant" env HOME="$home" XDG_RUNTIME_DIR="/run/user/$uid" \
    podman pod rm -f "lw-egress-keeper-$tenant"
)
```

If `remove-tenant` reaches egress teardown with rootless Podman and the user
manager is still down, it exits non-zero without changing the keeper, network,
live egress chains or rendered egress state. At that point it has already
removed the unit files, managed worker containers and IPC volumes, deallocated
the ports, and run the PostgreSQL reset step if `--purge` was requested. The
tenant account and home are still in place. Recover the manager and rerun
`remove-tenant` to finish. This egress refusal does not apply to rootful Docker
or rootful Podman; they do not need the tenant's user bus for teardown.

### Services don't start after reboot

- systemd: Verify linger is enabled: `loginctl show-user <tenant> | grep Linger`
- OpenRC: Add services to default runlevel: `rc-update add lunarwing-<name> default`

### PostgreSQL container won't start

- Check if the port is already in use: `ss -tlnp | grep <port>`
- Check container logs: `docker logs lunarwing-pg-<name>` or `podman logs lunarwing-pg-<name>`

### Build fails with OOM

- The flock on `/run/lunarwing/mt-admin/build/lunarwing-build.lock` (WI#762) ensures only one tenant build at a time.
- Keep `LUNARWING_MT_PROFILE=release`; do not switch to a full debug build.
- Set `LUNARWING_MT_BUILD_JOBS=6` or lower to cap tenant Cargo jobs, and increase swap if the host still runs out of memory.

### Build fails after an upgrade with an item missing from a vendored crate

Sometimes an `upgrade-tenant` build fails against a vendored crate (for example
`E0599: no method named 'finish_reason'` from rig-core) even though CI and clean
builds pass. That means the tenant's target dir still holds artifacts of a crate
that was patched in place under `ic/vendor/` without a version change. cargo
never re-checks vendored sources, so it reuses the old artifacts.

`build_tenant` wraps every tenant cargo build in
`ic/scripts/vendor-artifact-guard.sh`, which cleans such crates before the build
(look for `vendor-artifact-guard:` in the build output). On an existing tenant,
the first guarded build cleans every crate that carries a `LUNARWING-PATCH.md`
once. A target ref that predates the guard needs a manual clean, run as the
tenant; then re-run the upgrade:

```bash
sudo -u <tenant> -H bash -c '. "$HOME/.cargo/env" 2>/dev/null || export PATH="$HOME/.cargo/bin:$PATH"; cd ~/lunarwing/ic && cargo clean --release -p rig-core'
```

### Tenant user can't access Docker

- Rootless podman needs no group membership — `--docker-group` is only for tenants that must reach a shared rootful daemon socket, and it is never added by default
- Verify group membership after an explicit opt-in: `id <tenant>`
- User may need to log out and back in after being added to the docker group
- For Podman rootless, ensure `subuid`/`subgid` ranges are allocated: `grep <tenant> /etc/subuid`

### Gateway not accessible from network

- Gateways bind to `127.0.0.1` by default
- Use SSH port forwarding: `ssh -L <port>:127.0.0.1:<port> <host>`
- Or edit the tenant's `lunarwing.env` to set `GATEWAY_HOST=0.0.0.0` and restart

### Sandbox shell or a sidecar broken after an upgrade

If the daemon is healthy but sandboxed shell calls fail at image resolution,
or a voice/vision sidecar claims its locally built image is "unavailable"
after `upgrade-tenant`, the admin/tenant image stores have drifted apart —
see [TROUBLESHOOTING-HALF-BROKEN-TENANT-UPGRADE.md](TROUBLESHOOTING-HALF-BROKEN-TENANT-UPGRADE.md)
for diagnosis, the `build-sandbox-image` recovery, and the post-upgrade
checklist (WI#240/#238, WI#229).
