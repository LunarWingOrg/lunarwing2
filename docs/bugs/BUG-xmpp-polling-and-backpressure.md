# XMPP/WASM polling can stop delivering messages

> **Status: PARTIALLY-FIXED (2026-12-20).**
>
> **Severity: Medium — [WI#1260](https://git.lunarwing.org/lunarwing/lunarwing2/-/work_items/1260).**
> The supervisor restarts an exited poll loop. Each attempt to reserve queue
> capacity now times out after five seconds. The poll loop retains the served
> page and retries it before asking the channel for more messages.
> Delivery can still stall if the consumer never drains the queue.
> The original live outage remains unverified.

This is the consolidated, current form of `BUG-daemon-stops-polling-xmpp-bridge.md`.

## Original symptoms and reproduction

1. The XMPP bridge remains healthy and reports queued messages.
2. The LunarWing daemon process remains alive, but no messages are consumed.
3. Restarting the daemon restores delivery.

The original report recorded healthy bridge status for two tenants:

`noko`:

```json
{"configured":true,"running":true,"current_cursor":6,"queued_messages":6,
 "omemo_enabled":true,"bundle_published":true,"prekeys_available":99,
 "last_omemo_error":null}
```

`ono`:

```json
{"configured":true,"running":true,"current_cursor":5,"queued_messages":5,
 "omemo_enabled":true,"bundle_published":true,"prekeys_available":99,
 "last_omemo_error":null}
```

The original reproduction said both daemons and bridges were alive while no
messages were observed as consumed, and that restarting a tenant restored
delivery. Those observations are not, by themselves, proof of an undelivered
message: `queued_messages` counts the entire replay buffer. The bridge now
also reports `pending_messages` (`ic/bridges/xmpp-bridge/src/main.rs:391-406,628-634`).
`messages_handler` reads by cursor and `enqueue_message` appends and trims
the buffer (`:544-596,765-797`). Acknowledged entries can remain in it.
The live outage is therefore **unverified** from the recorded fields alone.
The old proposed-fix section is no longer a plan: most of its implementation is
present below.

A valid current repro must correlate a bridge cursor that advances with no
corresponding emitted-message/agent log, inspect channel health, and show the
WASM delivery task blocked or exited. Nonzero replay-buffer depth alone is not
a failure criterion.

## WI#850: bounded pages replace the whole-backlog read

`messages_handler` used to return every buffered message past the caller's
cursor together with the bridge's newest cursor. Once a backlog exceeded the
WASM host's per-callback emit limit (`MAX_EMITS_PER_EXECUTION`, 100 in
`ic/src/channels/wasm/host.rs:24`), the host rejected the whole batch and dropped
the guest's pending cursor write with it, so each tick re-fetched the same
set: a self-sustaining livelock, first seen as a 60-emit burst followed by
`on_poll exceeded the per-callback emit limit` after the 2026-11-22 upgrade.

The livelock and the replay behind it are now closed:

- `GET /v1/messages` takes `limit` (default 64, clamped to 100) and reports the
  cursor of the last message actually returned, so a poller drains a backlog in
  pages; a poller cursor above the bridge's current cursor (bridge restart) is
  resynchronized instead of waiting forever
  (`ic/bridges/xmpp-bridge/src/main.rs:42-47,544-596,695-714`).
- Both the polling loop and `finish_poll_callback` dispatch the accepted
  page and commit pending workspace writes, including the guest cursor,
  before marking a tick as failed for overflow. This lets the poller advance
  (`finish_poll_callback` and `run_poll_tick` in `ic/src/channels/wasm/wrapper.rs`).
- The replay itself: the guest keeps its cursor only in the channel's
  in-memory workspace store, so a daemon-side reset polled again from zero
  while the bridge still held its ring of delivered messages. The bridge now
  records the cursor the poller acknowledges (a request echoing the previous
  response cursor) and serves a lower request cursor from the acknowledged one,
  so a reset resumes after the last delivered message instead of replaying the
  ring as new turns (`ic/bridges/xmpp-bridge/src/main.rs:664-693`).

Raising `MAX_EMITS_PER_EXECUTION` was explicitly rejected: the failure was an
all-or-nothing batch reject, so a larger cap only moves the backlog size at
which a channel wedges.

## WI#854: bridge discard controls do not resolve D3

The [WI#854 merge note](https://git.lunarwing.org/lunarwing/lunarwing2/-/work_items/854#note_22029)
left a separate question (D3): can a daemon restart lose acknowledged
messages still queued in memory? WI#854 has closed, but the bridge controls
alone cannot establish delivery across a daemon restart.

The [bridge discard controls](../reference/custom_bridges/XMPP.md#post-v1messagesdrain)
are separate: status distinguishes pending entries from the retained replay
ring; drain requires an explicit discard mode; default-on expiry runs only after
a long poll gap. Expiry and age-based drains discard only pending, never-served
messages. The bridge can re-serve an unacknowledged page **only while it
remains in the ring**. An explicit full drain (`--all`) discards the bridge's
copy, and new arrivals can evict the
oldest entries when the ring fills (`ic/bridges/xmpp-bridge/src/main.rs:644-677,789-796`).
These controls cannot recover acknowledged messages in the daemon queue. WI#970
independently drops old XEP-0203 delayed deliveries before agent processing and
bounds MUC join history; those replay guards do not change the D3 conclusion.

Manual discard is relevant only when the bridge survives a daemon-only stop
(for example, on OpenRC), while polling is stopped and before it resumes.
Stock systemd service coupling and managed tenant upgrades stop the bridge,
which clears its in-memory ring without a drain.

## Current implementation

- `WasmChannel::start_polling` spawns `supervise_polling`. An unexpected exit
  or panic triggers a restart with exponential backoff. An authentication
  failure waits for a credential change or a retry timer
  (`ic/src/channels/wasm/wrapper.rs`, `supervise_polling`).
- The callback timeout applies to `execute_poll`. The subsequent queue
  reservation has its own deadline in `dispatch_emitted_messages`.
- `health_check()` checks for a finished supervisor and, once a healthy
  tick has been recorded, a stale poll timestamp. Tests in `wrapper.rs`
  cover an exited poll task, stale timestamp and shutdown.
- Channel health is aggregated by `ChannelManager`
  (`health_check_all` in `ic/src/channels/manager.rs`) and exposed by the gateway
  (`ic/src/channels/web/server.rs:3444-3466`).
- The watchdog has optional deep channel-health checks on systemd and OpenRC
  (`ic/scripts/lunarwing-watchdog.sh:83-102` and
  `ic/scripts/lunarwing-watchdog-openrc.sh:75-94`).

## WI#1260: the queue reservation is bounded

At `39fac98a1`, `dispatch_emitted_messages` could wait indefinitely for
`tx.reserve_many(message_count)` even when the 256-message queue was only
partly full. The entire batch has to fit. The supervisor saw a live task
throughout that wait.

`DISPATCH_QUEUE_RESERVE_TIMEOUT` now limits each reservation to five seconds
(`ic/src/channels/wasm/wrapper.rs`). On expiry, dispatch returns
`WasmChannelError::DispatchQueueBackpressure`. It enqueues nothing, consumes
no emit budget and leaves the guest cursor and poll timestamp unchanged.
Shutdown can cancel the wait. This deadline covers queue capacity only.

The bridge marks a page served before host dispatch. Fetching again from
the uncommitted cursor could skip entries evicted from the ring. On a
reservation timeout, `run_polling_loop` keeps one `PollExecution` in memory.
On the next tick, `run_poll_tick` retries the same batch before invoking
the guest again. It commits pending workspace writes, including the cursor,
only after the entire batch enters the queue (`wrapper.rs:3376-3443,3499-3512`).
The retained copy survives bridge eviction but is lost when the loop exits.
The restart question in WI#854 remains open.

This also protects a one-shot source: Multica claims a task and calls
`/start` before emitting it (`ic/channels-src/multica/src/lib.rs`). Retrying
the pending batch prevents a second claim while the first is waiting.
Message preparation runs before each reservation, so a batch with different
owner routing targets can repeat metadata writes (`wrapper.rs:3002-3010,3111-3121`).

The poll loop counts each expiry toward the three consecutive failures
needed to report `PollQueueBackpressure` (“agent queue backpressure”).
This signal works even before the first healthy tick. The separate stall
check requires a previous healthy tick and a nonzero threshold. It fires
after `max(3 × poll interval, 30 seconds)` without a fresh `last_poll_epoch_ms`.
Only a clean tick (including an empty one) refreshes that timestamp.
Neither check guarantees recovery if the consumer never drains the queue.

The agent continues reading the merged stream during synchronous worker
turns. It defers ordinary messages and rejects overflow explicitly
(`Agent::run` and `defer_message` in `ic/src/agent/agent_loop.rs`,
`MessageScheduler` in `ic/src/agent/dispatch.rs`). `wait=true` alone
therefore does not explain a stopped consumer.

The original operator workaround was `lunarwing-mt-admin.sh restart-tenant
<name>`. That may restore a blocked delivery path but also restarts bridge state,
so it is a recovery action rather than proof of root cause.

## Separate OMEMO report

The historical claim that the first few encrypted MUC messages after a
bridge/daemon restart are an expected plaintext-fallback warmup is not verified
in this tree. It is tracked separately, with the concrete cross-JID fallback
evidence and required live reproduction, in
[`BUG-xmpp-omemo-warmup-and-processing.md`](BUG-xmpp-omemo-warmup-and-processing.md).
Neither replay-buffer depth nor a polling restart proves that OMEMO symptom is
resolved.

## Verification record

The August 2026 checks (`7e813db4`, `2d10832a`, `57e8a36f`) identified the
queue wait. The 2026-11-22 WI#850 check confirmed the paging fix. On
2026-12-20 (`39fac98a1`), source inspection of the bridge, poll loop, tests
and watchdog scripts confirmed the unbounded wait, the prior-tick condition
and shutdown cancellation. WI#1260 adds regression tests for reservation
expiry, recovery when capacity returns, cursor and timestamp preservation,
health reporting and cancellation. The retry tests also change the bridge
ring and simulate a one-shot claim (`wrapper.rs:6196,6320,6395`). No live
bridge or upgrade test ran.
