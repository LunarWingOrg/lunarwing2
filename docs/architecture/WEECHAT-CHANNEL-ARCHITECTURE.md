# WeeChat Channel Architecture

How LunarWing connects to IRC through WeeChat: the components, the end-to-end message
flow, the ingestion/latency model, the configuration-precedence rules (and the trap they
create), and the known issues with their fix status.

The WeeChat host minimum is 30,000 ms (`MIN_POLL_INTERVAL_MS`). The guest
requests 3 seconds. Long-poll
delivery is immediate only while a wait is active. `default_dm_policy` is
`pairing`, the default chunk length is 420, and `tags_allow_ingest` remains the
shared filter for both ingestion modes. Since v2.2.0.0 (WI#577), a non-empty
managed `RELAY_PASSWORD` also wins over an older per-owner store secret in both
channel setup and per-callback host credential injection.

`ic/channels-src/weechat` is a tracked symlink to
`lunarwing_weechat_wss/weechat_relay`, not a second source copy. The registry
build path and tenant adapter path therefore refer to the same channel tree.
Operational changes must go through mt-admin for both systemd user managers and
OpenRC. Relay password rotation uses the shared credential start barrier;
[WeeChat operations](../ops/WEECHAT-SERVICES.md) owns its deployment/recovery steps.

Line numbers below drift; treat them as hints, not contracts. Source of truth:
`ic/channels-src/weechat/src/lib.rs` (the WASM channel — the registry entry
`ic/registry/channels/weechat.json` points `build-wasm-extensions.sh` at
`channels-src/weechat`, which resolves to
`lunarwing_weechat_wss/weechat_relay/src/lib.rs`), `lunarwing_weechat_wss/weechat_relay/ws_adapter.py`
(the adapter — mt-admin runs it from that path in the tenant clone), and
`ic/src/channels/wasm/` (the host runtime).

---

## 1. Components

| Component | Where | Role |
|-----------|-------|------|
| **WeeChat** | per-tenant, runs in `tmux` (`lunarwing-weechat-<tenant>.service`) | The actual IRC client. Exposes the **relay `api`** plugin on the `weechat` port (MT: base+5). |
| **`ws_adapter.py`** | per-tenant Python process (`lunarwing-weechat-adapter-<tenant>.service`), `lunarwing_weechat_wss/weechat_relay/ws_adapter.py` | Holds a **WebSocket** to WeeChat's relay, subscribes to updates, buffers lines, and re-serves them over a small **HTTP API** on the `weechat_adapter` port (MT: base+9). |
| **WeeChat WASM channel** | in the LunarWing daemon; source `ic/channels-src/weechat/src/lib.rs` (registry-driven build; symlink target `lunarwing_weechat_wss/weechat_relay/src/lib.rs`) → `wasm32-wasip2`; loaded/run by `ic/src/channels/wasm/{loader,wrapper,runtime,setup}.rs` | Sandboxed channel that **long-polls (or polls) the adapter over HTTP**, applies policy, and emits `IncomingMessage`s to the agent; sends replies back to WeeChat. |

### The three hops — only one is a WebSocket

```
        WebSocket (+ /api/sync push)        HTTP long-poll (/api/wait while active;
WeeChat  ⇇———————————————————————————⇉  ws_adapter.py   host-clamped 30s callback schedule)
 relay   real-time, adapter-buffered      (:base+9)    ⇇——————————————————⇉  LunarWing daemon
(:base+5)                                                request/response       (WASM channel)
```

The **adapter↔WeeChat** hop is a real WebSocket and is real-time; the adapter even holds a
`/api/sync` subscription (`buffers`, `lines`). The **daemon↔adapter** hop is **HTTP** — the
sandboxed WASM can only make request/response calls (`channel_host::http_request`), so it cannot
hold a socket open. Instead of fixed-interval polling it issues a **blocking long-poll**
(`GET /api/wait`, §3) that returns the instant a line arrives, falling back to per-buffer polling
against an adapter that lacks the endpoint. The guest requests a 3s interval, but the host clamps
all WASM channel polling to at least 30s; §3 explains the resulting scheduling gap. "ws-adapter"
describes the *upstream* link, not the daemon's link.

**Implication:** IRC messages reach the adapter instantly and are buffered there. If a message
arrives while `/api/wait` is in flight, the daemon receives it within a network round-trip. After
an early return or a 20s heartbeat, however, the host's 30s interval can leave an idle window
before the next callback. Current end-to-end latency therefore ranges from near-immediate to
roughly one host poll interval; the fallback mode is likewise paced at 30s (see §3).

### Relay configuration ownership

The WeeChat relay configuration (`~/.config/weechat/relay.conf`) is generated automatically during
`add-tenant` via the supported WeeChat command interface. The password is stored as the literal
expression `${env:RELAY_PASSWORD}` in `relay.conf`; the resolved value is provided to the WeeChat
process through a dedicated, tenant-owned `env/weechat.env` file (mode `0600`) containing only
`RELAY_PASSWORD`. Relay IPv6 mode is disabled before the listener is bound to the IPv4 loopback
address `127.0.0.1`. The full tenant `lunarwing.env` is never loaded into the WeeChat process.

The adapter and daemon continue to source `RELAY_PASSWORD` from `lunarwing.env` through their
existing paths (capabilities-env bridge for the WASM channel, direct env for the adapter). The
explicit recovery command `configure-weechat-relay <tenant>` generates a missing relay configuration
using the same mechanism, with a preserve-and-fail guarantee: existing non-empty WeeChat
configuration is never overwritten.

---

## 2. End-to-end message flow

### Inbound (IRC → agent)

1. A message arrives in an IRC buffer in WeeChat (buffer name `irc.<network>.<target>`, e.g.
   `irc.sobes.#chan` or, for a DM/query, `irc.sobes.<nick>`).
2. The adapter (subscribed via WS/`/api/sync`) captures it, buffers it per-buffer, and appends it
   to a **global event log** with a monotonic `seq` (§3).
3. The WASM channel's `on_poll` runs (host-driven, §3) and dispatches by ingest mode:
   - **Long-poll (default):** `do_longpoll` refreshes policy from `GET /api/config` (see §4),
     then issues `GET /api/wait?cursor=<n>` and receives new lines across **all** buffers.
   - **Poll (fallback):** `do_poll` refreshes `GET /api/config` (see §4) and then fetches
     `GET /api/buffers/<buf>/lines?limit=10` for each known buffer; `poll_buffer` keeps only lines
     with id > the per-buffer watermark in `state/last_seen_ids`.
4. `handle_inbound_line` filters and applies policy, in order:
   - **Tag filter (mirror-loop guard):** require the `irc_privmsg` tag; drop `self_msg`/`no_log`
     (`tags_allow_ingest`). This lives in `handle_inbound_line` so **both** ingest paths are covered
     — `do_longpoll` feeds lines straight here, and a `self_msg` slipping through is a mirror loop
     (the agent answers its own replies, which arrive as new lines, forever). The poll path's
     `poll_buffer` also pre-filters the same tags. See §5.
   - parse `irc.<net>.<target>` → `network_allowed` (allowlist; empty/`all`/`*` = all) →
     exclude-networks → non-empty text → **DM vs group** (`is_dm` = target not starting with
     an RFC 2811 channel prefix: `#`, `&`, `!`, or `+`) → `dm_policy`/`group_policy` +
     `allow_from` / pairing store. The relay uses this fixed prefix list and has no
     per-network `CHANTYPES` data.
5. Survivors are emitted via `channel_host::emit_message`; the host (`wrapper.rs`) dispatches
   them to the agent. `on_poll completed … emitted_count=N` is logged.

   The emitted `metadata_json` carries the routing fields (`buffer`/`network`/`target`/`nick`),
   `is_dm`, the sender identity fields, and — since WI#933 — `chat_type` (`"group"` for IRC
   channels, `"private"` for query buffers), derived from the same `is_dm` value used to key the
   `weechat:dm:v2:*` / `weechat:group:*` thread id. The host's
   `IncomingMessage::is_shared_conversation()` is also the v1 dispatcher's group predicate, so
   WeeChat rooms receive the group prompt directive and exclude MEMORY.md, the profile, and daily
   logs. Lorebook group opt-in, private-only tool denial, approval-required tools, and tool-result
   images read the same classification. The predicate never infers a room from the channel name;
   custom channels must stamp their metadata explicitly. Legacy metadata without `chat_type`
   still deserializes (the field defaults to empty).

### Outbound (agent → IRC)

`on_respond` parses the reply's `metadata_json` (buffer/network/target/nick), sanitizes the text
with `outbound_lines` (split into single lines, strip `\r`/NUL/control chars), chunks each line to
`max_chunk_length` (default 420), and `POST`s each chunk to the WeeChat **relay** `/api/input`
(via `relay_url`, not the adapter). Replies therefore go straight to WeeChat.

Two WeeChat input-parser behaviors make this sanitization mandatory (work item #66 — intermittent
tool-output corruption):

- **Newline truncation:** `/api/input` runs the command through the typed-input path with
  `split_newline=0`, and non-multiline buffers are truncated at the first `\n` — everything after
  the first line is silently dropped. Sending one input call per source line prevents the loss.
- **Slash commands:** input starting with `/` is executed as a WeeChat command (paste heuristics
  only exempt `/ `, `/*`, and `/path` shapes), so a tool-output line like `/msg bob hi` would run
  in the operator's client. `send_message` applies `escape_command_prefix` (double the leading
  slash — WeeChat strips exactly one and delivers the line verbatim); the intentional `/msg` DM
  fallback stays raw.

Proactive `on_broadcast` delivery requires an explicit, network-qualified full buffer name:
`irc.<network>.<target>` (for example, `irc.libera.#lunarwing` or `irc.libera.alice`). Bare
nicks and channel names are rejected because they are ambiguous across networks. Group targets
use the full buffer with `/api/input`; DM targets retain the server-buffer `/msg` fallback used
by reactive replies. Proactive attachments are rejected explicitly rather than silently dropped.

Owner-scoped automatic target discovery is restricted to a configured owner actor. The legacy
numeric `wasm_channel_owner_ids` setting remains supported, while IRC deployments can use the
string `wasm_channel_owner_actor_ids` setting with a network-qualified account/nick principal.
Only matching owner traffic may update the persisted route, and WeeChat validates and stores the
complete `irc.<network>.<target>` buffer. Explicit delivery continues to require that same full
target. Autonomous notifications address the LunarWing owner scope, not the external actor
principal; the WASM wrapper then resolves that scope through the persisted full buffer. See
[`IRC-SENDER-IDENTITY.md`](IRC-SENDER-IDENTITY.md) for principal formats, threat boundaries, and
migration behavior.

### Status delivery

Completed HTTP, reply, broadcast and status calls forward the guest's buffered
logs once, including diagnostics from a failed send. A successful callback
dispatches accepted messages before committing workspace writes. An overflow
still delivers the accepted page and reports an error. A failed dispatch, a
guest error or a cancelled or timed-out typing repeat cannot advance the cursor.
For a partial send the guest reports the failed chunk positions, categories
and HTTP statuses without copying relay text. It returns success if any chunk
arrived, so a retry cannot duplicate the accepted chunks. Only a real HTTP 404
on a DM triggers the server-buffer fallback.

The host can call the guest's `on_status` callback independently of normal
`on_respond` delivery. WeeChat renders actionable updates as a single,
IRC-sanitized `[status] ...` line addressed through the original message
metadata. Approval prompts, authentication state, external waits, job starts,
and routed tool activity are actionable; generic status text, thinking updates,
and stream chunks are ignored by this guest.

`ToolStarted`, `ToolCompleted`, `ToolResult`, and `ImageGenerated` (which stands
in for the image tool's `ToolResult`) are high-volume and are dropped
by the WASM host unless the global `channels.tool_activity` setting is enabled
(or `TOOL_ACTIVITY=true` overrides it). The flag defaults to false and applies to
both channels loaded at startup and channels activated later. It is a host-level
routing switch, not a WeeChat capability/setup field.

Before any relay send, the guest suppresses `AuthRequired`, `AuthCompleted`, and
`ExternalWaiting` in group buffers so setup instructions, OAuth URLs, or external
wait details do not leak into a shared room. Those statuses remain deliverable in
DMs; approval, job-start, and enabled tool-activity lines may be delivered to
groups.

### Watermarks & new buffers

In the polling fallback, `do_poll` seeds a per-buffer watermark the **first time** it sees a
channel buffer and does **not** emit that first batch (avoids replaying history on startup).
Freshly-created DM/query buffers are the exception: their first batch is emitted. Long-poll
uses a single global cursor seeded to the adapter's current `event_cursor` at `on_start` for
primary ordering, and also updates per-buffer watermarks so fallback polling and replay
deduplication do not re-emit lines.

---

## 3. Ingestion & latency

The daemon consumes the adapter in one of two modes, chosen at `on_start` by probing
`GET /api/health` for an `event_cursor` field (`detect_and_seed_ingest_mode` in `lib.rs`).

### Long-poll mode (default when the adapter supports it)

The adapter keeps a **global ordered event log** (`event_seq` + a 2,000-entry `event_log`) and records every
`buffer_line_added` into it. A line names its buffer by `buffer_id`; for a **brand-new** query/DM
buffer not yet in the adapter's cached buffer list, the adapter refreshes the list
**synchronously and retries** before recording, so the *first* line in a new buffer is captured
rather than dropped when the retry resolves the buffer; a still-unknown buffer is logged and
dropped (see §5 — that drop was the real first-DM bug, below both the cursor and the WASM).
Its blocking endpoint **`GET /api/wait?cursor=<n>&timeout=<s>`** returns immediately with
all retained events `seq > cursor`, or blocks until a line arrives (or a ~20s heartbeat).
With journaling enabled, the adapter restores the event log at startup, so seqs normally
continue across a restart and the saved cursor stays valid. If `cursor > event_seq`, the
adapter logs the mismatch and handles it in one of two ways:

- **With a journal configured:** it advances `event_seq` to the cursor, but does not
  renumber existing events. A line recorded after startup but before that first wait is
  not returned if its seq is at or below the cursor. Lines recorded after alignment get
  seqs above the cursor and can be returned normally.
- **Without a journal configured:** it treats the cursor as 0 and replays the retained
  post-restart backlog.

`on_start` seeds the WASM's `state/event_cursor` to the adapter's current cursor so buffered
history isn't replayed at daemon start.

`on_poll → do_longpoll`: issue `GET /api/wait` (HTTP timeout 25s), feed each returned line to
`handle_inbound_line`, and advance the cursor. The request returns as soon as a line is recorded,
so delivery is near-immediate **while that request is active**. The adapter captures a new
buffer's first line, so there is no separate buffer-discovery delay, but the host may not start the
next wait until its next 30s interval tick.

The adapter caps its wait at 20 seconds. The guest allows 25 seconds for the
HTTP request, and the default channel runtime lets the caller wait 30 seconds
for the callback. A 404 or an unparseable 200 response from `/api/wait`
makes the guest switch to **poll mode** until the channel restarts. A 401 marks the channel
unhealthy, logs one actionable credential error, and pauses host polling. The supervisor re-probes
every five minutes and resolves the managed environment or per-owner secret again on each attempt,
so transient rejections and externally corrected secrets recover without an activation cycle or
daemon restart. An extension credential refresh still wakes polling immediately. Repeated 401s do
not repeat the warning; the first successful poll clears the health failure and rearms the warning
for any later auth-failure episode. Other HTTP statuses and transport errors are logged without
changing the mode.

### Poll mode (fallback / old adapters) — 30s effective floor

Used when the adapter has no `/api/wait`. `on_poll → do_poll` fetches each buffer per cycle.

### The loop (`ic/src/channels/wasm/wrapper.rs`, `start_polling` / `execute_poll`)

Each channel gets its own polling task:

```
loop {
    interval_timer.tick().await;     // effective interval >=30s, MissedTickBehavior::Skip
    execute_poll().await;            // waits for the callback result or times out
}
```

The polling task awaits each callback result before polling the timer again.
The timer uses `MissedTickBehavior::Skip`, so it does not replay a backlog of
missed ticks. `shutdown()` signals and awaits the polling supervisor, whose shutdown branch aborts
and awaits the inner polling task before the channel shutdown returns; a removed channel therefore
cannot keep polling its adapter. The WeeChat guest requests **3 seconds** by default and its
capabilities declare 3000 ms. Schema conversion and `validate_poll_interval()`
clamp the requested interval to at least **30 seconds**.

`execute_poll` applies the runtime's caller-facing timeout of 30 seconds by
default. If it expires, the polling task returns a timeout while any already
running blocking task can continue. `WasmChannelRuntime::new` starts a separate
channel-engine epoch ticker, which advances every 500 ms. `WasmChannel::create_store`
sets a Wasmtime guest deadline from the prepared module's timeout (60 seconds
with the default loader), rounded up to ticks with one extra tick. The epoch
trap applies while Wasmtime is executing guest code. Host HTTP calls have their
own request timeouts.

Both ingestion modes use this timer. An early `/api/wait` return can leave a
substantial idle window before the next tick.

### Per-cycle cost (poll mode)

Everything inside one `on_poll` is **sequential**, each call with its own timeout. A fresh
WASM instance is also created per poll (`create_store` + `instantiate_component`; the runtime
"instantiates fresh per callback").

| Step | Call | Timeout (after fixes) | Frequency |
|------|------|----------------------:|-----------|
| Adapter health probe | `GET /api/version` | **1.5s** (was 2s) | every poll (auto/websocket mode) |
| Config refresh | `GET /api/config` | **2s** (was 3s) | every poll |
| Per-buffer lines | `GET /api/buffers/<buf>/lines` | **2s** (was 5s) | every poll, ×N buffers |
| Buffer-list refresh | `GET /api/buffers` | 5s | every ~30 polls, or when empty |

For a cycle with a probe and `N` buffers, the listed request budgets sum to
`1.5 + 2 + 2·N` seconds, plus 5 seconds if it also refreshes the buffer list.
The host applies its callback timeout separately.

### Seeing the real cadence (poll mode)

```bash
sudo -u <tenant> XDG_RUNTIME_DIR=/run/user/$(id -u <tenant>) \
  journalctl --user -u lunarwing-<tenant>.service -f \
  | grep --line-buffered "Polling .* buffers"
```

The gap between consecutive lines is the actual cadence. To measure how long a single cycle
takes, compare `calling on_poll channel=weechat` → `on_poll completed channel=weechat`.

In **long-poll mode**, measure both the 30s host callback starts and the time
spent inside each callback. Liveness is also visible through the adapter's
`event_cursor` (`curl -s …/api/health`, §5) and `emitted_count` on the
`on_poll completed` lines.

> Channel debug logs are gated twice: by the `debug_logging` capability flag **and** by the
> daemon's `RUST_LOG`. See §5 — they used to be invisible at the default `RUST_LOG`.

---

## 4. Configuration & precedence

WeeChat config lives in several places; understanding the precedence is essential because a
stale value in a high-precedence layer silently overrides everything below it.

### At channel start (`load_channel_setup_field_overrides`, `ic/src/channels/wasm/setup.rs`)

For each capability `required_field`, the effective value is resolved **highest-first**:

| Precedence | Source | Notes |
|-----------:|--------|-------|
| 1 (highest) | DB `extensions.weechat.setup_fields` | Saved by the setup wizard / written by ops. |
| 2 | DB `setting_path` | If the field declares one **and** it is permitted for the installed channel (`extensions.<installed-name>.*` or an approved global); a rejected path is never read (WI#1207). |
| 3 | `env` (capability `env` key) | **Gated to bundled channels** for security. Multi-tenant ports come from here (`RELAY_URL`, `WS_ADAPTER_URL`). |
| 4 (lowest) | capabilities `config` block | Defaults shipped in `weechat.capabilities.json`. |

Resolved overrides are merged on top of the caps `config` block and handed to `on_start`,
which persists them to channel workspace state (`state/relay_url`, `state/dm_policy`, …).

The relay password is a deliberate exception to the ordinary field table. A non-empty managed
`RELAY_PASSWORD` is inserted after ordinary setup resolution and overrides a stale per-owner
`weechat_relay_password` store entry. The same resolver runs at the host HTTP boundary before each
callback, so adapter authentication uses the rotated managed value as well; the store is only the
fallback when the managed variable is unset or empty. XMPP credential precedence is unchanged.

The shipped caps default for `dm_policy` is `pairing`: an unpaired sender gets pairing
instructions and does not execute under owner scope. Operators who want open DMs must set
`"dm_policy":"open"` explicitly in the adapter config (`weechat_local_config.json`),
the DB `setup_fields` row, or the setup wizard. Unknown `dm_policy` strings fail closed
(reject the sender with a warning) rather than treating them as `open`.

### At runtime (`refresh_policy_config` → `/api/config`)

On each poll cycle, `refresh_policy_config` fetches `GET /api/config` from the adapter (served from
`weechat_local_config.json` next to `ws_adapter.py`) and, if present, overwrites the workspace
state for `dm_policy`, `group_policy`, `allow_from`, and `networks`. Both ingest paths call it
at the start of the cycle: `do_poll` before fetching buffer lines and `do_longpoll` before
issuing `/api/wait`. An event batch or heartbeat does not trigger another policy refresh.
Ports (`relay_url`/`ws_adapter_url`) are **not** refreshed this way — they are set only at
`on_start`.

So the live precedence is:

- **Ports:** `setup_fields` > permitted `setting_path` > `env` > caps defaults (start-time only).
- **Relay password:** non-empty managed `RELAY_PASSWORD` > per-owner secrets store, at both setup
  and host HTTP credential injection.
- **Policy (`dm_policy`/`group_policy`/`allow_from`/`networks`):** adapter `/api/config` (if it
  provides the key) > start-time value (above).

### ⚠ The shadowing trap

A leftover `extensions.weechat.setup_fields` row **shadows the caps config and the env for
ordinary fields it contains**. The classic symptom: *"I edited the installed `capabilities.json`
(or the env) and nothing changed."* Stale `dm_policy` and `networks` values in
that row can override those edits. The managed relay-password
exception above does not make other deployment fields immune to this trap.

Use mt-admin's tenant-local database entry point; no connection URL needs to be
copied from the secret-bearing env file. First inspect the owner scope (the
`value` column is `jsonb`; it can contain a relay password, so keep output private):

```bash
ic/scripts/lunarwing-mt-admin.sh psql <tenant> -c \
  "SELECT user_id, jsonb_object_keys(value) AS field FROM settings \
   WHERE key='extensions.weechat.setup_fields';"
```

After confirming the intended `user_id`, use a transaction to review either a
single-field update or removal of that owner's override. Do not delete every
owner's row by key alone. Restart with `restart-tenant <tenant>` to reload startup
values; also check adapter `/api/config`, which still wins for runtime policy.

> **Note:** WeeChat's new-install `dm_policy` default is now `pairing` (previously `pairing` was the documented safe default while the implementation defaulted to `open`; see rationale in this section). Operators who intentionally want open DMs should set `"dm_policy":"open"` explicitly in their adapter config or `setup_fields` row. Verified 2026-09-11: `default_dm_policy()` in `channels-src/weechat/src/lib.rs` returns `pairing`, the shipped caps default is `pairing`, and the item-16 live check confirmed `dm_policy=open` set durably via the settings store admits unpaired senders.

Then restart the daemon so `on_start` re-resolves.

---

## 5. Known issues & gotchas

| Issue | Symptom | Root cause | Status |
|-------|---------|------------|--------|
| **`networks="all"` matched literally** | Every message dropped: `line dropped (network not in allowlist): network=…, allowed=["all"]` | The allowlist compared names literally; `"all"` matched no real network. Convention was *empty = all*, but `"all"` is the obvious thing to type. | **Fixed** — `network_allowed()` treats `all`/`*` as wildcards (empty still = all). |
| **Channel debug logs invisible** | `debug_logging=true` produced nothing in the journal | The host forwarded all guest `Info/Debug/Trace` logs via `tracing::debug!`, dropped by the default `RUST_LOG=lunarwing=info`. | **Fixed** — faithful level mapping (`Info→info!`, `Trace→trace!`); `debug_logging` is now visible at `info`. |
| **Guest 3s interval is clamped to 30s** | A message can wait after an early `/api/wait` return even though the adapter already buffered it | The guest and capabilities file request 3000ms, but host `MIN_POLL_INTERVAL_MS=30000` wins during schema conversion and startup validation. | **Open / documented** — long-poll is immediate only while a wait is active. `MissedTickBehavior::Skip` prevents catch-up bursts but does not remove the host floor. |
| **`poll_interval_ms` ignored** | Configuring the interval did nothing | Caps `config` key was `poll_interval_ms` but the struct field is `poll_interval_seconds` — different name ⇒ value dropped, struct default (3) used. | **Fixed** — caps key renamed to `poll_interval_seconds`. |
| **First DM in a new buffer swallowed** | First message after a query buffer is created never reaches the agent; the *second* does | A DM/query buffer is created *by* the first message. The **adapter** resolves a line's buffer by `buffer_id` against a cached `buffer_list` that doesn't include the new buffer yet, so it **dropped the first line entirely** — never recorded to `line_buffer` *or* the event log. Nothing downstream (neither the long-poll cursor nor the poll path) can deliver a line the adapter never recorded. (The poll path additionally seed-skipped a new buffer's first batch.) | **Fixed for the normal new-buffer race** — the adapter now refreshes its buffer list **synchronously and retries** before recording, so a resolved new buffer's first line is captured (`record_event`); if the buffer is still unknown after the retry, it is warned and dropped. Long-poll delivers captured lines above the cursor. After a restart with an ahead-of-log cursor, journal alignment skips lines already recorded at or below the cursor; without a journal, the adapter replays from 0 (§3). The poll fallback emits the first batch for new **DM/query** buffers (`is_dm_buffer`). |
| **Mirror loop (long-poll mode)** | Agent answers its own messages endlessly; `event_cursor` climbs steadily with no human input | The `irc_privmsg`/`self_msg`/`no_log` tag filter lived **only** in `poll_buffer`. `do_longpoll` feeds events straight to `handle_inbound_line`, which had no tag check — so in long-poll mode the agent's own `self_msg` replies were ingested and re-answered, each reply becoming the next event. Shipped in the original long-poll commit; not the adapter work. | **Fixed** — tag filter moved into `handle_inbound_line` (`tags_allow_ingest`), the single choke point **both** ingest paths share; `poll_buffer` keeps its pre-filter. Regression test `test_tags_allow_ingest`. |
| **Password is the *second* blocker** | After ports are fixed, or after rotation, the adapter returns 401 | The adapter authenticates incoming WASM requests against the per-tenant `RELAY_PASSWORD` (`check_auth`); a stale per-owner secret formerly overrode the rotated managed value. | **Fixed** — host injection exists, and WI#577 makes the managed value win in setup and per-callback authentication. See [WeeChat operations](../ops/WEECHAT-SERVICES.md) for the coordinated rotation/restart contract. |
| **Stale `setup_fields` shadowing** | Caps/env edits "don't take" | Highest-precedence DB layer (§4). | Documented (§4); see §6 for the proposed precedence redesign. |

### How to actually see what's happening

- Channel logs: set `debug_logging=true` (caps `config`) — now visible at `RUST_LOG=lunarwing=info`.
  For per-poll `Debug` lines, use `RUST_LOG=lunarwing=info,lunarwing::channels::wasm=debug`.
- Adapter health: `curl -s http://127.0.0.1:<base+9>/api/health` → `ws_connected: true` means the
  adapter↔WeeChat WebSocket is live; `event_cursor` is the global long-poll cursor and should climb
  as IRC lines arrive (its presence is also what makes the WASM choose long-poll over polling).
- Raw line tags (bypasses channel logging): `curl` `…/api/buffers/<buf>/lines` with
  `Authorization: Basic base64("plain:"+RELAY_PASSWORD)`.

---

## 6. Recommendations

**Applied in this change (P0/P1):**

- **Long-poll ingestion:** adapter global event log + blocking `GET /api/wait`;
  WASM `do_longpoll` consuming it with a capability probe and automatic fallback to per-buffer
  polling against old adapters (`ws_adapter.py`, `lib.rs`, with a `parse_wait_response` test).
  This replaces per-buffer fan-out with one blocking request. It provides immediate delivery while
  the request is active, but the current 30s host schedule leaves gaps between callbacks (§3).
- Faithful guest-log level mapping (`wrapper.rs`).
- `MissedTickBehavior::Skip` + tightened per-call timeouts (`wrapper.rs`, `lib.rs`) prevent
  catch-up bursts and bound a stalled fallback cycle; the host still enforces a 30s minimum
  interval.
- `network_allowed()` wildcard for `all`/`*` (`lib.rs`, with a regression test).
- `poll_interval_seconds` caps key fix (`weechat.capabilities.json`).
- **First-DM delivery (real fix is at the adapter):** the adapter refreshes its buffer list
  **synchronously and retries** before recording, so a resolved new buffer's first line is captured
  into the event log instead of dropped (`ws_adapter.py`; a still-unknown buffer is warned and
  dropped). Long-poll only returns lines above its effective cursor: journal restore usually
  preserves continuity, but alignment to an ahead-of-log cursor skips lines already recorded
  below or at that cursor. Without a journal, the ahead-of-log case replays the retained backlog
  from 0. The poll fallback still emits the first batch for new **DM/query** buffers
  (`is_dm_buffer`, `lib.rs`, with a regression test).
- **Mirror-loop guard:** the `irc_privmsg`/`self_msg`/`no_log` tag filter now lives in
  `handle_inbound_line` (`tags_allow_ingest`) — the choke point **both** ingest paths share — so the
  long-poll path can no longer re-ingest the agent's own `self_msg` replies (`lib.rs`, with
  `test_tags_allow_ingest`).

**Open / recommended next:**

- **P1 — Reconcile long-poll scheduling with the host minimum.** Either give trusted bundled
  long-poll channels a supervised continuous-wait loop or lower the minimum safely. Until then,
  do not describe the daemon-to-adapter path as continuously near real-time.
- **P2 — Batched "all new lines" endpoint for the fallback path.** `/api/wait` already returns all
  new lines across buffers in one call, so the long-poll path no longer fans out per buffer; only
  the polling fallback still issues N sequential `/lines` fetches. Low priority now.
- **P2 — Config-precedence redesign for ordinary fields:** consider making other `env`-declared
  deployment fields win over a stale `setup_fields` row (or have `mt-admin patch-env`/upgrade
  clear stale WeeChat `setup_fields`), and extend `ic/scripts/lunarwing-weechat-preflight.sh` to
  surface the *effective* value (DB `setup_fields` + workspace state), not just the env file.
  WI#577 deliberately solved only the safety-critical managed relay-password case; do not broaden
  that exception without reviewing every field's ownership.

---

## 7. Rollout note

The channel has three separately deployed artifacts:

- **Daemon binary:** host callback scheduling, log-level mapping, and WASM runtime.
- **WASM channel plus capabilities:** long-poll consumer, mirror-loop filtering,
  HTTP timeouts, network selection, and setup defaults.
- **Tenant-clone adapter:** `ws_adapter.py` owns `/api/wait`, the event log and
  its journal, new-buffer first-line capture, and post-restart journal restore
  with cursor alignment.

Use mt-admin's documented `upgrade-tenant <tenant> --target <reviewed-ref>` flow
for an existing tenant rather than pulling or restarting individual services by
hand. A deliberately staged build uses `build-tenant <tenant> --with-wasm`,
`install-wasm <tenant>`, and `restart-tenant <tenant>` after the tenant source has
been advanced through the supported lifecycle. The same entry point supports
systemd user managers and OpenRC.

Keep adapter and WASM versions coordinated: the guest probes `/api/health` for
`event_cursor` and falls back to polling when absent. Updating this reference
alone changes no deployed artifact.

---

## Cross-references

- `docs/ops/WEECHAT-SERVICES.md` — services, ports, env vars, day-to-day ops, automatic relay
  bootstrap, and recovery.
- `WEECHAT-MULTITENANT-PORT-BUG.md` — the per-tenant port/password fix and the
  env-sourced-fields mechanism (archived to `docs/internal/history/archive/ops/`).
- `docs/proposals/WEECHAT_WS_ADAPTER_SYNC_PROTOCOL.md`,
   `docs/proposals/WEECHAT_WS_ADAPTER_MISSING_DEPENDENCY_AND_AUTOMATION.md` — the adapter sync protocol,
   dependency + automation.
- `ic/scripts/lunarwing-weechat-preflight.sh` — read-only pre-flight that validates the generated
  relay configuration and dedicated minimal env without sourcing either file.
- Code: `ic/channels-src/weechat/src/lib.rs` (symlink target
  `lunarwing_weechat_wss/weechat_relay/src/lib.rs`),
  `lunarwing_weechat_wss/weechat_relay/ws_adapter.py`,
  `ic/src/channels/wasm/{setup,wrapper,runtime,loader}.rs`.
