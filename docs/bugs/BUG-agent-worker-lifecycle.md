# Agent and worker lifecycle bugs

> **Overall status: PARTIALLY-FIXED (verified against current source on
> 2026-12-20).** The fire-and-forget completion race is fixed, one earlier
> notification-task report is invalidated, priority interrupts are handled
> during active turns, and distinct scoped Engine V2 gateway threads no longer
> head-of-line block each other. A `wait=true` worker call can release its
> originating thread when it has a route and a reserved reply slot.
> Explicit harness write-back waits stay inline through promotion. `wait=true`
> is the default for plain Docker workers; harness and external jobs default
> to `wait=false`.
>
> **Severity: Medium — [WI#1259](https://git.lunarwing.org/lunarwing/lunarwing2/-/work_items/1259).**
> Inline waits still defer ordinary messages on the same thread.

This document consolidates `BUG-agent-loop-blocks-on-worker-jobs.md`,
`BUG-subagent-worker-hang.md`, and `BUG-unbounded-mpsc-recv-in-spawned-tasks.md`.
The original reports were written against pre-v2 paths and are retained here
with their distinct reproducers and current evidence.

## 1. Synchronous worker jobs (built-in and external)

**Status: FIXED for routed waits with reply capacity (WI#1259).** Inline
fallbacks and delivery limits are described below.

### Symptoms and reproduction

1. Call the `create_job` tool with the built-in Docker sandbox (`mode: worker`)
   or an external worker (`opencode`, `kimi`, or `pebble`) and `wait=true`.
2. Use a task that takes several minutes, such as a repository analysis.
3. With a deliverable route and a reserved slot, the tool returns `started`.
   Send another ordinary message on that thread. It can run as soon as the
   original turn ends, while the worker continues. A later reply contains the
   worker's result. An inline wait keeps later same-thread messages queued.
   Exact `/interrupt` and `/stop` submissions still run while the turn is
   active. A distinct scoped Engine V2 gateway thread for the same authenticated
   user may run in parallel.

The old report's claim that no parallel tool work is possible is too broad: the
dispatcher can run independent tools already emitted in one turn in a `JoinSet`
(`ic/src/agent/dispatcher.rs:864`). Its stronger claim that the merged
channel stream stops being polled is also stale. `Agent::run` continuously
selects from `message_stream` and a supervised task set. Interrupts and
steer notes bypass the ordinary queue (`ic/src/agent/agent_loop.rs:1276-1347,1473-1505`).
The scheduler permits up to four distinct scoped Engine V2 gateway threads
for one `(channel, user)` group while serializing the same thread and other
channels (`ic/src/agent/dispatch.rs:6-34,156-198`). Queue overflow receives
an explicit busy response (`agent_loop.rs:1523-1533`). This addresses the
cross-thread blocking observed in v2.0.9.0 stress finding F3.

### Current implementation evidence

`create_job` has three relevant paths in `ic/src/tools/builtin/job.rs`.
The monitor column applies only to asynchronous dispatch (`wait=false`).

| Mode | Default `wait` | Completion monitor timeout |
|---|---|---|
| Plain Docker (`worker`) | `true` (`:2357`) | 630 seconds (`SANDBOX_MONITOR_TIMEOUT`, `:50,1363-1369`) |
| Docker harness (`harness`) | `false` (`:2239-2244`) | Same sandbox monitor |
| Named external worker | `false` (`external_job_wait`, `:327-331,2301`) | Configured `timeout_ms` plus 60 seconds (`:47,747-748,1734-1740`) |

For an inline `wait=true`, `finish_sandbox_wait` uses a 600-second deadline
for a creating or running container and continues polling through `Finalizing`
(`job.rs:171-189,1394-1415`). `execute_external` uses the worker's configured
timeout (`:1621-1632`). The agent's separate 630-second default **message
soft timeout** (`ic/src/settings.rs:663-665,730-732`) can suppress the reply
while the handler continues (`ic/src/agent/agent_loop.rs:1426-1447,1663-1676`).

With `wait=false`, a `started` response supplies a job ID. When both event
and injection channels are available, a notification route selects a monitor
that forwards progress and completion to the conversation. Without a route,
a completion watcher updates state silently. If either channel is absent,
neither watcher starts (`job.rs:766-798,1310-1314,1363-1369,1708-1741`).
Dispatch alone cannot establish final delivery.

### WI#1259 fix — releasing the turn with a routed deferred result

`CreateJobTool::reserve_reply` (`job.rs:753-763,1301-1305,1593`) reserves one
of 64 result slots before dispatch (`ic/src/channels/manager.rs:148`).
`DeferredReply` captures the job owner,
actor, original channel, thread, conversation scope and adapter metadata.
The gateway requires an explicit thread for that owner. Other channels need
the original reply metadata. Calls without routing information, HTTP requests
with a one-shot response, and calls made when all slots are in use wait
inline. A harness `wait=true` with `write_back` also waits inline: the
worker can post a result before `/complete`, and the
handle remains `Finalizing` until promotion records and rejections are ready
for the tool's `write_back` response.

The worker's final output comes from the same sources as an inline wait:

- Docker: `wait_for_container` reads the retained handle, including on its
  last poll. `deliver_sandbox_result` checks ownership and reads the completion
  message. A stop claims the handle before teardown, so the waiter allows
  cancellation to finish updating the job state. If the handle is gone or
  still running at the 630-second observation deadline, the waiter checks the
  owner's stored job and in-memory state. It reports an unknown outcome as
  unconfirmed and leaves a running job intact.
- External: a background task awaits `execute_task` with `wait=true`, including
  the configured worker timeout and endpoint failover. It uses the returned
  output or error.

`DeferredReply::send` (`ic/src/agent/job_monitor.rs`) consumes the reservation
once. The worker paths scrub granted secrets, and the reply checks for credential
leaks before limiting the rendered reply to 4,096 bytes. The agent forwards the
rendered internal message through the usual outbound hooks and channel adapter.
Worker text never starts a new user turn or tool call.

### Ordering and delivery limits

`Agent::run` leaves results in their reserved slots while all 256 scheduler
positions are occupied. Ingress stays live, and excess ordinary prompts still
receive a busy response. When a slot opens, the result joins the queue behind
earlier same-thread messages. An interrupt can cancel queued prompts without
discarding an already rendered reply. Use `cancel_job` to stop the worker.

The queue is in memory. Daemon shutdown, outbound hook suppression, a
disconnected client or a channel error can still prevent a reply from reaching
the user. Job status and events remain available through the existing tools.

Regression coverage includes a loopback worker and an intervening same-thread
turn in `ic/tests/external_worker_integration.rs`, a saturated scheduler in
`ic/src/agent/agent_loop.rs`, and stored results, missed broadcasts, routing,
redaction and delayed promotion in `job.rs` and `job_monitor.rs`.
Other tests cover the named-worker default and override (`job.rs:3765-3767`),
same-thread serialization and cross-thread progress (`ic/src/agent/dispatch.rs:448-504`),
interrupts, overflow and soft timeout (`ic/tests/engine_v2_interrupt_ingress.rs:271,396,443,481,521,587`).

## 2. Fire-and-forget worker completion race

**Status: FIXED (static verification; the original live outage symptom was
not reproduced).**

The original report described a cleanly exiting sandbox container leaving an
`InProgress` job in memory, followed by a supposedly unresponsive daemon. The
stale in-memory job state was real; the stronger claim that one worker exit
stopped all XMPP/gateway responses was not established and was conflated with
the separate polling issue in `BUG-xmpp-polling-and-backpressure.md`.

### Original failure chain

The worker could report `/complete` after a monitor subscribed too late. The
completion event could be missed, leaving a job slot occupied in the in-memory
`ContextManager`. Restarting the daemon cleared that state.

### Current fix evidence

- `report_complete` persists the result, broadcasts `SseEvent::JobResult`, and
  directly transitions `ContextManager` out of `InProgress`
  (`ic/src/orchestrator/api.rs:245-366`).
- The container watcher also transitions the context when a container exits
  without a completion report and broadcasts a failure event
  (`ic/src/orchestrator/job_manager.rs:1228-1289`).
- Asynchronous jobs subscribe to the event channel, when available, before
  dispatch (`ic/src/tools/builtin/job.rs:1310-1314,1708-1718`).
  Monitors and completion watchers use the mode-specific deadlines above
  and update state on completion, channel closure or timeout
  (`ic/src/agent/job_monitor.rs:83-204,310-383`).
- Regression coverage exercises the context transition and timeout paths
  (`ic/src/agent/job_monitor.rs:467-804,852-876`).

`complete_job` handles the terminal claim and container cleanup
(`ic/src/orchestrator/job_manager.rs:1393-1503`); the API and watcher paths
above update the agent context.

## 3. Notification receiver report

**Status: FIXED / INVALIDATED (not a current bug).**

The old report treated every `while let Some(response) = recv().await` as an
unbounded leak. In the current tree the channels are bounded and normal Tokio
`mpsc` semantics end the loop when all senders are dropped:

- Heartbeat uses a 16-message channel at `ic/src/agent/agent_loop.rs:995-996`
  and the forwarder receives at `:1010`.
- Routine notifications use `mpsc::channel(32)` at
  `ic/src/agent/agent_loop.rs:1150-1151` and the forwarder receives at `:1178`.
- The owning heartbeat/routine tasks retain the sender while active
  (`ic/src/agent/heartbeat.rs:194`,
  `ic/src/agent/routine_engine.rs:239,270-282`) and the agent aborts their
  handles during shutdown (`ic/src/agent/agent_loop.rs:1353-1371`).
- The previously cited relay channel no longer exists in v2.

Waiting while a live producer remains active is expected notification-forwarder
behavior; there is no evidence of a task leak from a dropped sender. If a new
forwarder is added, it should still close its sender on shutdown and log a
closed-channel exit.

## Verification record

The August 2026 passes (`7e813db4`, `2d10832a`, `57e8a36f`) checked source,
regression tests and Git history. On 2026-12-20 (`39fac98a1`), source
inspection confirmed that the scheduler still serialized ordinary turns on
the same thread. The mode defaults, monitoring paths and message timeout
above were checked separately. No live worker run was performed.

WI#1259 (2026-12-20): section 1 describes the routed wait and inline
fallbacks. The regression tests use a loopback external worker, simulated
container handles and an embedded database. They do not measure live worker
latency or exercise a deployed Docker runtime.
