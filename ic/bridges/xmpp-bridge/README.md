# xmpp-bridge

`xmpp-bridge` is the local sidecar used by the installable LunarWing `xmpp` WASM channel.

It owns the real XMPP connection, OMEMO state, room membership, and outbound delivery.
The WASM channel talks to it over loopback HTTP.

## Build

```bash
cd bridges/xmpp-bridge
./build.sh
```

## Run

```bash
XMPP_BRIDGE_BIND=127.0.0.1:8787 \
XMPP_BRIDGE_TOKEN=change-me \
./target/release/xmpp-bridge
```

For an isolated LunarWing/XMPP bridge test harness, including local API smoke
tests, live configuration wrappers, and generated user-systemd units, see
[`docs/LUNARWING_XMPP_TESTING.md`](../../docs/LUNARWING_XMPP_TESTING.md).

## Services

On Linux, `lunarwing service install` detects the host service manager:

- systemd: installs `lunarwing.service` and, when available, a companion
  `xmpp-bridge.service` user unit under `~/.config/systemd/user/`
- OpenRC: installs `/etc/init.d/lunarwing` and `/etc/init.d/xmpp-bridge`

`lunarwing service start` and `lunarwing service stop` manage both services
together when the bridge binary is available.

If you run LunarWing as a system service instead of a user service, use the
production templates in:

- `systemd/lunarwing.service`
- `systemd/xmpp-bridge.service`

The main daemon unit declares `Wants=` / `After=` on `xmpp-bridge.service` so
the bridge starts before `lunarwing run`. The bridge unit declares
`PartOf=lunarwing.service` so service stops and restarts are coupled.

For managed multi-tenant starts and upgrades, mt-admin additionally verifies
that the sole process on the registered port is the managed service's bridge
child (systemd `MainPID` or OpenRC `child_pid`), that its executable is the
checkout's current binary rather than a `(deleted)` old one, and that
`/v1/status` reports the commit recorded by the `build-tenant` run that
compiled the bridge. The expected commit is what was built, not the checkout
HEAD at start time, so the WI#527 recovery restart of the previous build
verifies cleanly; the recovery also returns the clone to the previous commit
first. The record is root-owned and persistent (under
`/var/lib/lunarwing/xmpp-bridge-builds`), deleted before each bridge build and
rewritten after a successful one, so a failed build or record step falls back
to the checkout HEAD rather than trusting an older commit. A bridge built from
a checkout that predates these fields reports no identity, and is verified by
the pid and executable checks only. The check runs on both init systems and
fails the start or upgrade with the listener/managed PIDs, executables, and
expected/reported commits when an old process survives; on failure it also
stops the tenant daemon so it cannot poll the unverified bridge, and that stop
fires even when nothing is listening on the port (a crashed bridge).

## API

- `POST /v1/configure`
- `GET /v1/status`
- `POST /v1/outbound-rate-limit`
- `GET /v1/messages?cursor=<n>&limit=<n>`
- `POST /v1/messages/send`

`GET /v1/messages` returns a bounded page: `limit` defaults to 64 and is
clamped to 100 so one page always fits inside the daemon's per-callback emit
limit. The response `cursor` is the cursor of the last message in the page (or
the cursor the page started after when it is empty), so pollers must persist it verbatim
and poll again to drain the rest of a larger backlog. Returning the newest
cursor instead parked the channel on a backlog larger than one page and left
inbound XMPP wedged after an upgrade (WI#850).

The cursor sequence is per bridge process. If a poller presents a cursor above
the bridge's current cursor (a bridge restart reset the sequence), the response
carries the bridge's current cursor so the poller resynchronizes instead of
waiting forever behind a cursor that can never be reached.

A request that echoes the previous response cursor acknowledges every message
up to it. The daemon keeps its cursor in memory, so after a daemon-only restart
(OpenRC restarts the daemon without this bridge) or a re-activated channel it
polls from zero while this process still holds up to `XMPP_BRIDGE_MAX_MESSAGES`
delivered messages. A request cursor below the acknowledged one is therefore
read as such a reset: the page starts after the acknowledged cursor, so nothing
already delivered comes back as a new inbound turn, and messages that arrived
while the daemon was down are served unless discarded. A retained page that
was handed out but not acknowledged is served again, so delivery stays
at-least-once (WI#850) up to the daemon's in-memory queue: the poller
acknowledges a page once it has handed it to the agent's queue, so messages
still waiting in that queue when the daemon restarts are not served again.

Upgrade order does not matter for delivery. An older bridge ignores `limit`
and returns its whole backlog with its newest cursor; the XMPP guest then
processes at most one page (64 messages) and persists the cursor of the last
one it processed, computed from the consecutive cursor sequence, so the rest
comes back on the next poll instead of being dropped by the host's emit limit.
An older guest against this bridge gets the default page of 64.

When `XMPP_BRIDGE_TOKEN` is set, requests must include `Authorization: Bearer <token>`.
The server also rejects non-loopback clients.

`GET /v1/status` includes the configured plain-room list in `configured_rooms`,
rooms that have produced MUC presence in `rooms_with_presence`, and the active
OMEMO `device_id` and `fingerprint` so you can verify or trust the LunarWing
device from clients like Gajim. It also reports the configured outbound XMPP
hourly cap (`configured_max_messages_per_hour`), the live active cap
(`active_max_messages_per_hour`), and how many outbound messages are still
counted in the current rolling hour (`outbound_messages_last_hour`). Build
identity is available as `version` and `build_commit`; the drain helper's
`status` command prints both, making an old pre-upgrade process visible without
probing for routes it may not implement.

`POST /v1/outbound-rate-limit` lets you change the active outbound XMPP hourly
cap without restarting the bridge or LunarWing. Example:

```bash
curl -sS -X POST "$BASE/v1/outbound-rate-limit" \
  -H "Authorization: Bearer $XMPP_BRIDGE_TOKEN" \
  -H 'Content-Type: application/json' \
  -d '{"max_messages_per_hour":0}' | jq
```

Set `reset_counter` to `true` if you want to clear the current rolling-hour
usage at the same time.

## OMEMO key-establishment policy

Set `LUNARWING_OMEMO_KEX_POLICY` in the **bridge process environment**.
The bridge reads it when creating an OMEMO manager, including on reconnect.
It is independent of the daemon's `lunarwing.env` and `POST /v1/configure`.
For managed tenants, both systemd and OpenRC use
`/home/<tenant>/lunarwing/env/xmpp-bridge.env`. Apply edits at the next
`lunarwing-mt-admin.sh restart-tenant <tenant>`.

The shipped stack is classical. `hybrid-first` (default, alias
`hybrid-preferred`) accepts that result and logs the fallback.
`classical-only` also accepts it. `hybrid-required` rejects each OMEMO
encryption attempt. The channel's plaintext DM fallback is separate and
can apply before encryption is attempted.

When mt-admin regenerates `xmpp-bridge.env`, it preserves recognized names
using the bridge's rules: trim surrounding Unicode whitespace and lowercase
ASCII letters, independent of the host locale. Blank or unset values stay
unconfigured. Invalid input triggers a warning without its value and is
omitted on regeneration. If normalization itself fails, mt-admin leaves the
file untouched. The bridge itself also warns on invalid input and uses
`hybrid-first`.

## Delayed deliveries and MUC history

The channel's `max_delayed_message_age_secs` setting (from `lunarwing.env` as
`XMPP_MAX_DELAYED_MESSAGE_AGE_SECS`, also accepted by
`ic/scripts/xmpp-configure.sh`) defaults to `3600`. Neither key is read by the
bridge from its own environment file: both reach it only through
`POST /v1/configure`, and mt-admin's bridge env does not carry them. An inbound
stanza carrying an XEP-0203 `<delay stamp=…>` older than that age is dropped
before pairing, decryption, attachment processing, or agent delivery, so
server-redelivered offline messages and old room history cannot become new
instructions merely because this bridge just received them. Set the value to
`0` to allow delayed deliveries of any age. Future stamps are not old.

The channel's `muc_history_max_stanzas` setting
(`XMPP_MUC_HISTORY_MAX_STANZAS`, likewise `lunarwing.env` only) defaults to `0`.
Configured-room joins and reconnect joins always include XEP-0045
`<history maxstanzas=…>`, so the default requests no room history; a positive
value requests at most that many stanzas. Both settings are forwarded in
`POST /v1/configure`. Native XMPP configuration uses the same environment names,
and native-to-WASM migration preserves them, including an explicit zero.

## Pending inbound messages and optional discard

`GET /v1/status` reports `pending_messages` and `oldest_queued_age_secs`
(`null` when none are pending). Pending means unacknowledged by the poller;
it can include a page already served but not yet acknowledged.
`queued_messages` still counts the entire replay ring.

`POST /v1/messages/drain` requires a JSON body with exactly one mode:
`{"all":true}` or `{"older_than_secs":n}` (age at least `n` seconds).
An age-based drain discards only pending messages that have never been served,
leaving any unacknowledged page available for retry. `all` discards all pending
messages, including any unacknowledged page, and gives up that retry. Both modes
report `drained`, `remaining`, and `oldest_queued_age_secs`. Nonzero drops are
logged.

```bash
BASE=http://127.0.0.1:8787 ic/scripts/xmpp-drain-queue.sh status
# Only if you intend to discard messages:
BASE=http://127.0.0.1:8787 ic/scripts/xmpp-drain-queue.sh drain 3600
```

Supply `XMPP_BRIDGE_TOKEN` through the environment and use the tenant's
registered bridge port on multi-tenant hosts. Use `drain --all` only for an
intentional full discard of pending messages.

Use a manual drain only while the daemon is not polling and the bridge is
still running, before the daemon resumes. This can apply to a daemon-only
restart that leaves a separate bridge running (for example, on OpenRC).
The stock systemd `PartOf=lunarwing.service` coupling and a managed
`upgrade-tenant` on either init stop the bridge, so its memory-only ring
does not survive those stops.

`XMPP_BRIDGE_STALE_QUEUE_SECS` defaults to `3600` (one hour); `0` disables
expiry. A nonzero value of at least 120 enables expiry on the first poll after
a gap of at least that many seconds. Only never-served pending messages at
least that old are dropped; a served but unacknowledged page remains available
for retry. The first poll of a new bridge process and normal successive polls
do not expire messages when their gap is below the threshold. Choose a
threshold above the configured poll interval and expected processing delays;
a long processing stall is indistinguishable from poller downtime here.
Missing values use the one-hour default; unreadable or invalid values also warn.
A managed upgrade rewrites the historical generated default of `0` to `3600`
(the old value is indistinguishable from an untended render); to keep expiry
off, set `XMPP_BRIDGE_STALE_QUEUE_SECS=0` together with
`XMPP_BRIDGE_STALE_QUEUE_SECS_PINNED=1`, which re-renders preserve. Delay-stamp
filtering is independent and also covers the first poll after a bridge restart,
which queue-age expiry intentionally does not expire.

Neither drains nor queue expiry protects acknowledged messages already queued
in the daemon at restart. That durability gap (WI#854 D3) remains open.
