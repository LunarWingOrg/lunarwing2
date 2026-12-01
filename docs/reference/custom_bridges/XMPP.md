# XMPP Custom Bridge

The XMPP integration is LunarWing's reference "custom bridge": a sandboxed WASM
channel paired with a native sidecar process that owns the real protocol
session. This split keeps the long-lived XMPP/OMEMO connection and its
encryption state out of the WASM sandbox while still exposing XMPP to the agent
through the normal `Channel` interface.

## Repository status

This bridge was originally maintained as a standalone repo (historically
referenced as `kageho_ironclaw_xmpp_and_replv2`). It now lives **in-tree** in
the main LunarWing repository:

| Component | Path |
|-----------|------|
| Sidecar bridge binary | `ic/bridges/xmpp-bridge/` |
| Installable WASM channel | `ic/channels-src/xmpp/` |
| Bridge HTTP contract crate | `ic/openclaw-ports/xmpp/bridge/` |

`xmpp_bridge/README` at the repo root notes an intent to eventually split the
bridge back out into its own repository; that has not happened, so treat the
in-tree paths above as authoritative.

## Architecture

Two cooperating pieces:

1. **`xmpp-bridge`** — a standalone native binary (`xmpp-bridge` crate, Rust
   edition 2024). It owns the real XMPP connection, OMEMO state, MUC room
   membership, the reconnect loop, and outbound delivery. It exposes a small
   loopback HTTP API.
2. **`xmpp` WASM channel** — the installable channel package that runs inside
   the wasmtime sandbox. It cannot open raw sockets, so it talks to the bridge
   over loopback HTTP: it pushes configuration, polls for inbound messages by
   cursor, and posts outbound sends.

The bridge wraps the in-process `lunarwing::channels::XmppChannel`; the WASM
channel is the agent-facing adapter. Configured `rooms` are auto-joined by the
bridge on connect. Configured `encrypted_rooms` are treated as fail-closed
encrypted groupchats (validated as non-anonymous, members-only; member/admin/
owner real JIDs cached from MUC state; plaintext groupchat traffic ignored).

## Build

Bridge binary:

```bash
cd ic/bridges/xmpp-bridge
./build.sh            # cargo build --release; emits target/release/xmpp-bridge
```

WASM channel:

```bash
cd ic
./channels-src/xmpp/build.sh   # emits channels-src/xmpp/xmpp.wasm
```

## Run

```bash
XMPP_BRIDGE_BIND=127.0.0.1:8787 \
XMPP_BRIDGE_TOKEN=change-me \
./target/release/xmpp-bridge
```

The WASM channel defaults to reaching the bridge at `http://127.0.0.1:8787`
(its `bridge_url` setup field), matching the bridge's default bind.

## Environment variables

| Variable | Default | Purpose |
|----------|---------|---------|
| `XMPP_BRIDGE_BIND` | `127.0.0.1:8787` | Listen address. Non-loopback clients are always rejected regardless of bind. |
| `XMPP_BRIDGE_TOKEN` | _(unset)_ | Bearer token required on every request when set. Empty/unset disables token auth (loopback restriction still applies). |
| `XMPP_BRIDGE_MAX_MESSAGES` | `2048` | Inbound ring-buffer capacity. Values `<= 0` or unparseable fall back to the default. The production systemd unit sets this to `1024`. |
| `XMPP_BRIDGE_STALE_QUEUE_SECS` | `3600` | Queue-expiry threshold, minimum 120 seconds; `0` disables it. On the first poll after at least this long without a poll, discard pending, never-served messages at least this old. Missing values use the one-hour default; unreadable or invalid values also warn. A managed upgrade rewrites the historical generated default of `0` to `3600`; to keep expiry off, set both `XMPP_BRIDGE_STALE_QUEUE_SECS=0` and `XMPP_BRIDGE_STALE_QUEUE_SECS_PINNED=1`, which re-renders preserve. |
| `XMPP_MAX_DELAYED_MESSAGE_AGE_SECS` | `3600` | Channel/configure-helper setting forwarded as `max_delayed_message_age_secs`. Drop an inbound stanza whose XEP-0203 `<delay stamp=…>` is older than this limit instead of emitting it as a new instruction; `0` allows delayed deliveries of any age. Managed tenants read it from `lunarwing.env` (the daemon's native config is migrated into the channel's setup fields); the bridge does not read it from its own env. |
| `XMPP_MUC_HISTORY_MAX_STANZAS` | `0` | Channel/configure-helper setting forwarded as `muc_history_max_stanzas`. Every MUC join includes `<history maxstanzas=…>`; the default requests no room history. Read from `lunarwing.env` on managed tenants, like the delay limit. |
| `RUST_LOG` | `info` | Standard `tracing` env filter. |
| `LUNARWING_BASE_DIR` | _(see bootstrap)_ | Base dir whose `xmpp/` subdir is the default OMEMO store when `omemo_store_dir` is not supplied. `IRONCLAW_BASE_DIR` is still accepted as a legacy alias. |

## HTTP API

All routes are versioned under `/v1` and served over loopback only.

| Method & path | Purpose |
|---------------|---------|
| `POST /v1/configure` | Supply JID/password/policy and start the XMPP session. |
| `GET /v1/status` | Report configuration, connection, OMEMO, room, and rate-limit diagnostics. |
| `POST /v1/outbound-rate-limit` | Change the live outbound hourly cap without restarting. |
| `GET /v1/messages?cursor=<n>&limit=<n>` | Return a bounded page of queued inbound messages with a cursor strictly greater than `<n>` (returns immediately — not a long-poll). |
| `POST /v1/messages/drain` | Explicitly discard pending inbound messages and report the counts. |
| `POST /v1/messages/send` | Send an outbound message, optionally with base64 attachments. |

### Authentication

- The server **always** rejects non-loopback clients (`403`).
- When `XMPP_BRIDGE_TOKEN` is set, every request must carry
  `Authorization: Bearer <token>` (the `bearer` prefix is also accepted);
  missing or wrong tokens return `401`.

### `POST /v1/configure`

`configure` is idempotent: re-posting the **same** normalized config returns the
current `{configured, running, jid}` state. Posting a **different** config while
already configured returns `409 Conflict` — the bridge must be restarted to
apply a different configuration.

Notable request handling:

- `dm_policy` is lowercased; empty defaults to `allowlist`.
- `omemo_store_dir` defaults to `<base-dir>/xmpp` when omitted.
- `encrypted_rooms` entries are merged into `allow_rooms` (unless `allow_rooms`
  already contains `*`), so encrypted rooms are always joined.
- `resource`, when provided and the JID has no `/resource`, is appended to the
  JID.
- `max_delayed_message_age_secs` defaults to `3600` in the managed channel and
  configure helper. A stanza with a valid XEP-0203 delay stamp older than the
  configured limit is dropped before pairing, allowlist, decryption, attachment,
  or agent-delivery work. Set it to `0` to accept delayed deliveries of any age.
  A delay stamp in the future is not considered old.
- `muc_history_max_stanzas` defaults to `0`. The value is sent as XEP-0045
  `<history maxstanzas=…>` on every configured-room join, including reconnects,
  so server-supplied history is bounded explicitly rather than left unlimited.

### `GET /v1/status`

Returns connection and crypto diagnostics. Fields include:

- `version` (bridge package version) and `build_commit` (the LunarWing source
  revision embedded when the binary was built); both are always present on a
  current bridge, and `ic/scripts/xmpp-drain-queue.sh status` prints them
- `configured`, `running`, `jid`
- `current_cursor`, `queued_messages` (retained replay entries),
  `pending_messages` (retained but unacknowledged), and
  `oldest_queued_age_secs` (oldest pending age, or `null` when none are pending)
- `configured_rooms` (the configured room join list — `allow_rooms`, into
  which any `encrypted_rooms` are merged) and `rooms_with_presence` (rooms that
  have produced MUC presence)
- Outbound rate limit: `configured_max_messages_per_hour`,
  `active_max_messages_per_hour`, `outbound_messages_last_hour`,
  `outbound_rate_limit_overridden`
- OMEMO: `omemo_enabled`, `device_id`, `fingerprint`, `bundle_published`,
  `prekeys_available`, `migration_state`, `last_omemo_error`
- Encrypted rooms: `encrypted_rooms_total`, `encrypted_rooms_ready`,
  `last_room_error`

`device_id` and `fingerprint` let you verify/trust the LunarWing device from a
client such as Gajim.

### `GET /v1/messages`

Returns a bounded page of queued inbound messages whose cursor is strictly
greater than the request `cursor`.

- `limit` defaults to 64 and is clamped to 100, so one page always fits inside
  the daemon's per-callback emit limit. A backlog larger than one page is
  drained across successive polls.
- The response `cursor` is the cursor of the **last message in the page**, or
  the cursor the page started after when the page is empty. Pollers persist it
  verbatim;
  returning the newest cursor instead made a large backlog replay every tick
  and left inbound XMPP wedged until a restart (WI#850).
- The bridge's cursor sequence is per-process. A request cursor above the
  bridge's current cursor means the bridge restarted: the response carries the
  bridge's current cursor so the poller resynchronizes rather than waiting
  behind an unreachable position.
- A request that echoes the previous response cursor acknowledges everything
  up to it. A request cursor below the acknowledged one means the poller lost
  its cursor (the daemon keeps it in memory, so a daemon-only restart or a
  re-activated channel polls from zero): the page then starts after the
  acknowledged cursor, so delivered messages are not replayed as new inbound
  turns, while messages queued meanwhile are served unless discarded. A
  retained page handed out but not yet acknowledged is served again
  (at-least-once); an explicit full drain (`{"all":true}`) gives up that
  retry (WI#850, WI#854). The poller acknowledges a page once the daemon has
  queued it for the agent, so messages still in that in-memory queue at a
  daemon restart are not served again.

### `POST /v1/messages/send`

Sends an outbound message, optionally with base64 attachments.

### `POST /v1/messages/drain`

Requires `Content-Type: application/json` and exactly one discard mode:
`{"all":true}` or `{"older_than_secs":n}` (inclusive age). Missing or invalid
requests leave the queue unchanged. The response reports `drained`,
`remaining`, and `oldest_queued_age_secs` for pending entries only; a served
but unacknowledged page is still pending. An age-based drain discards only
never-served entries, leaving that page available for retry. Only `all` can
also discard it. Nonzero drops are logged.

Run `ic/scripts/xmpp-drain-queue.sh status` with an explicit loopback `BASE`
and `XMPP_BRIDGE_TOKEN` before choosing `drain --all` or `drain <seconds>`.
Discard only from a bridge that survives a daemon-only stop (for example
on OpenRC) and before polling resumes. Stock systemd service coupling and
managed tenant upgrades stop the bridge itself, clearing its memory-only
ring. This is not a recovery mechanism for acknowledged messages in the
daemon's queue.

### `POST /v1/outbound-rate-limit`

Changes the active outbound hourly cap live (no restart). Omitting
`max_messages_per_hour` keeps the current cap. Set `reset_counter` to `true` to
also clear the current rolling-hour usage.

```bash
curl -sS -X POST "http://127.0.0.1:8787/v1/outbound-rate-limit" \
  -H "Authorization: Bearer $XMPP_BRIDGE_TOKEN" \
  -H 'Content-Type: application/json' \
  -d '{"max_messages_per_hour":0}' | jq
```

A cap of `0` disables outbound rate limiting. The repo also ships
`ic/scripts/xmpp-rate-limit.sh` (`status`, `set <n>`, `off`, `reset`) as a
convenience wrapper.

## Reconnect behavior

After `configure`, the bridge consumes the inbound stream in a background task.
If the stream ends, it enters a reconnect loop with exponential backoff: it
starts at 1 second, doubles on each failed attempt, caps at 300 seconds (5
minutes), and adds up to 500 ms of jitter. Backoff resets to 1 second after a
successful reconnect. The shared channel reference is swapped atomically on each
reconnect so sends always target the live connection.

## WASM channel configuration

The `xmpp` channel package (`ic/channels-src/xmpp/`) consumes:

- Secrets: `xmpp_password`, `xmpp_bridge_token` (optional)
- Setup fields: `xmpp_jid`, `bridge_url`, `dm_policy`, `allow_from`, `rooms`,
  `encrypted_rooms`, `allow_plaintext_fallback`, `max_messages_per_hour`,
  `max_delayed_message_age_secs`, `muc_history_max_stanzas`, `resource`,
  `device_id`, `omemo_store_dir`

`max_messages_per_hour` caps outbound XMPP sends per bot instance; set it to `0`
to disable the cap. Secrets and fields are persisted via onboarding, the channel
setup UI, or extension configuration flows, then pushed to the bridge by the
channel's `configure` call. The capability manifest is
`ic/channels-src/xmpp/xmpp.capabilities.json`.

## Deployment (services)

On Linux, `lunarwing service install` detects the host service manager:

- **systemd** — installs `lunarwing.service` plus a companion
  `xmpp-bridge.service` user unit under `~/.config/systemd/user/` when the
  bridge binary is available.
- **OpenRC** — installs `/etc/init.d/lunarwing`, plus `/etc/init.d/xmpp-bridge`
  only when the bridge binary is available (the same condition as the systemd
  companion unit).

`lunarwing service start` / `lunarwing service stop` manage both services
together when the bridge binary is present.

Production system-level templates live at `ic/systemd/lunarwing.service` and
`ic/systemd/xmpp-bridge.service`. Their coupling:

- `lunarwing.service` declares `Wants=` / `After=` on `xmpp-bridge.service`, so
  the bridge starts before `lunarwing run`.
- `xmpp-bridge.service` declares `PartOf=lunarwing.service`, so stops and
  restarts of the main daemon cascade to the bridge.

Keep `XMPP_BRIDGE_BIND` loopback-only unless a separate audited
network/auth boundary sits in front of the bridge.

### Managed start and upgrade verification

On multi-tenant hosts, `mt-admin start-tenant` verifies the bridge after either
the systemd-user or OpenRC starter returns; `upgrade-tenant` inherits the same
check through its normal start path. The check requires all of the following:

- exactly one process holds the tenant's registered bridge port, and it is the
  bridge child recorded by the managed init service (systemd `MainPID`, or
  OpenRC's `child_pid` record rather than the supervisor PID file);
- `/proc/<pid>/exe` resolves to the checkout's managed bridge binary, not a
  replaced/`(deleted)` executable or another tenant's binary;
- when the build reports identity, authenticated `/v1/status` reports a
  nonempty version and the commit recorded by the `build-tenant` run that
  produced the bridge (including `-dirty` when applicable).

The expected commit is the one `build-tenant` recorded when it compiled the
bridge, not whatever HEAD the checkout holds when `start-tenant` runs. That
matters after an aborted upgrade: the WI#527 recovery restarts the previous
build, and the checkout is returned to its previous commit first, so the
binary, the units and the source agree. Each bridge build deletes the previous
record before it compiles and writes a new one only after a successful build,
so a failed build or a failed record step can never leave a stale commit that
wins over the checkout. The record lives in root-owned persistent state
(`/var/lib/lunarwing/xmpp-bridge-builds`, `LUNARWING_MT_XMPP_BRIDGE_BUILD_DIR`
to relocate) at mode 0600, so it survives a reboot; when it is absent or
unreadable — a first start after an upgrade from an older mt-admin, a failed
record step, or a record removed by hand — the check compares against the
checkout HEAD instead, and only then. A bridge built from a checkout older
than this verification carries no version or build commit at all, so it is
verified by the pid and executable checks only rather than failing every
start of a tenant on an earlier release.

The check retries for up to 15 seconds while a service finishes starting. A
surviving old listener, a deleted executable, a missing identity field on a
build that reports one, or a commit mismatch fails the start or upgrade with
the listener and managed PIDs, executables, and expected/reported commits in
the error. A failed check also stops the tenant's `lunarwing` daemon, so it
cannot poll (and replay from) an unverified bridge. This deliberately does
not assume why an old process survived the stop. The listener lookup uses
`ss` when iproute2 is installed and otherwise maps the listening socket inode
from `/proc/net/tcp{,6}` to its `/proc/<pid>/fd` owners, so the check does not
depend on `ss` being present. `curl`, `jq`, and `/proc` are required.

## See also

- `ic/bridges/xmpp-bridge/README.md` — the bridge's own README (kept in sync
  with this reference).
- `ic/channels-src/xmpp/README.md` — the WASM channel package README.
- `ic/docs/LUNARWING_XMPP_TESTING.md` — isolated XMPP bridge test harness,
  local API smoke tests, live configuration wrappers, and generated user-systemd
  units.
- `ic/scripts/xmpp-configure.sh`, `ic/scripts/xmpp-rate-limit.sh` — live bridge
  configuration and rate-limit helpers.
