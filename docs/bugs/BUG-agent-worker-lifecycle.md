# Agent and worker lifecycle bugs

> **Overall status: PARTIALLY-FIXED (verified against current source on
> 2026-12-20).** The fire-and-forget completion race is fixed, one earlier
> notification-task report is invalidated, priority interrupts are handled
> during active turns, and distinct scoped Engine V2 gateway threads no longer
> head-of-line block each other. A routed `wait=true` worker call can release
> its originating turn. Plain Docker jobs default to `wait=true`;
> harness jobs and named external workers default to `wait=false`.
>
> **Severity: Medium — [WI#1259](https://git.lunarwing.org/lunarwing/lunarwing2/-/work_items/1259).**
> Calls without a result route still wait inline.

This document consolidates `BUG-agent-loop-blocks-on-worker-jobs.md`,
`BUG-subagent-worker-hang.md`, and `BUG-unbounded-mpsc-recv-in-spawned-tasks.md`.
The original reports were written against pre-v2 paths and are retained here
with their distinct reproducers and current evidence.

## 1. Synchronous worker jobs (built-in and external)

**Status: FIXED where a result route exists (WI#1259).**

### Symptoms and reproduction

1. Call the `create_job` tool with the built-in Docker sandbox (`mode: worker`)
   or an external worker (`opencode`, `kimi`, or `pebble`) and `wait=true`.
2. Use a task that takes several minutes, such as a repository analysis.
3. Without a route the originating turn waits for the result, subject to timeout or interruption.
   Exact `/interrupt` and `/stop` submissions are handled while it is active.
   A later message on that same thread remains deferred; a distinct scoped
   Engine V2 gateway thread for the same authenticated user may run in parallel.

The old report's claim that no parallel tool work is possible is too broad: the
dispatcher can run independent tools already emitted in one turn in a `JoinSet`
(`ic/src/agent/dispatcher.rs:864`). Its stronger claim that the merged
channel stream stops being polled is also stale. `Agent::run` continuously
selects from `message_stream` and a supervised task set. Interrupts and
steer notes bypass the ordinary queue (`ic/src/agent/agent_loop.rs:1275-1340,1466-1498`).
The scheduler permits up to four distinct scoped Engine V2 gateway threads
for one `(channel, user)` group while serializing the same thread and other
channels (`ic/src/agent/dispatch.rs:6-34,156-198`). Queue overflow receives
an explicit busy response (`agent_loop.rs:1518-1527`). This addresses the
cross-thread blocking observed in v2.0.9.0 stress finding F3.

### WI#1259 fix — releasing the turn with a routed deferred result

`CreateJobTool::can_release_wait_turn` checks the event subscriber, injection
channel and notification route before returning `started` for a `wait=true`
call. The tool subscribes before dispatch. `spawn_deferred_result_watcher`
in `ic/src/agent/job_monitor.rs` waits for completion, channel closure or
timeout and injects a notice asking the model to retrieve the result.
With no route the tool still waits inline. The worker continues if the
originating chat turn is interrupted.

### Evidence before WI#1259

`create_job` at `39fac98a1` has three relevant paths. References in this table
are to `ic/src/tools/builtin/job.rs`. The monitor column applies only to
asynchronous dispatch (`wait=false`).

| Mode | Default `wait` | Completion monitor timeout |
|---|---|---|
| Plain Docker (`worker`) | `true` (`:2215`) | 630 seconds in `execute_sandbox` (`:1143-1163`) |
| Docker harness (`harness`) | `false` (`:2095-2102`) | Same sandbox monitor (`:2121`, `:1144`) |
| Named external worker | `false` (`external_job_wait`, `:174-179,2159`) | Configured `timeout_ms` plus 60 seconds (`:45,592-594,1380,1593`) |

With `wait=true`, the sandbox polls container state with a 600-second
deadline and continues polling while the container is `Finalizing`
(`job.rs:1177-1191`). `execute_external` awaits the worker result
using that worker's configured timeout (`:1501-1513`). The agent has its own
630-second default **message soft timeout** (`ic/src/settings.rs:663-665,730-732`).
It can suppress the reply while the handler continues
(`ic/src/agent/agent_loop.rs:1418-1440,1656-1669`).

With `wait=false`, a `started` response confirms dispatch and supplies a job
ID. When both event and injection channels are available, `notify_channel`
selects a monitor that forwards assistant messages and a completion status
to the conversation. Without that route, a completion watcher updates state
silently. If either channel is absent, neither watcher starts
(`job.rs:1143-1175,1593-1624,1778-1806`; `ic/src/agent/job_monitor.rs:83-154,209-283`).
Dispatch alone cannot establish final delivery.

Regression coverage includes the named-worker default and explicit override
(`job.rs:3621-3626`), same-thread serialization and cross-thread progress
(`ic/src/agent/dispatch.rs:425-483`), interrupts, queue overflow and soft
timeout (`ic/tests/engine_v2_interrupt_ingress.rs:271,396,443,481,521,587`).

### Impact

The agent keeps ingesting messages; same-thread and exclusive
work remains serialized, while eligible independent gateway threads can use the
other bounded lanes. After 256 waiting messages, further messages receive a busy
response. This is now a thread-local interaction limitation, not a daemon-wide
throughput stall or evidence that the worker protocol itself is broken.

### Earlier workaround

Use `wait=false`, then inspect `job_events` or job status from a later turn. The
priority-interrupt path can cancel a matching active thread, and an independent
Engine V2 gateway thread can proceed concurrently.

## 2. Fire-and-forget worker completion race

**Status: FIXED (static verification; the original live outage symptom is not
reproduced in this documentation-only pass).**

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
  dispatch (`ic/src/tools/builtin/job.rs:1099-1106,1469-1473`).
  Monitors and completion watchers use the mode-specific deadlines above
  and update state on completion, channel closure or timeout
  (`ic/src/agent/job_monitor.rs:83-207,209-283`).
- Regression coverage exercises the context transition and timeout paths
  (`ic/src/agent/job_monitor.rs:478-726`).

`complete_job` handles the terminal claim and container cleanup
(`ic/src/orchestrator/job_manager.rs:1393-1503`); the API and watcher paths
above update the agent context.

## 3. Notification receiver report

**Status: FIXED / INVALIDATED (not a current bug).**

The old report treated every `while let Some(response) = recv().await` as an
unbounded leak. In the current tree the channels are bounded and normal Tokio
`mpsc` semantics end the loop when all senders are dropped:

- Heartbeat uses a 16-message channel at `ic/src/agent/agent_loop.rs:994-995`
  and the forwarder receives at `:1009`.
- Routine notifications use `mpsc::channel(32)` at
  `ic/src/agent/agent_loop.rs:1149-1150` and the forwarder receives at `:1177`.
- The owning heartbeat/routine tasks retain the sender while active
  (`ic/src/agent/heartbeat.rs:194`,
  `ic/src/agent/routine_engine.rs:239,270-282`) and the agent aborts their
  handles during shutdown (`ic/src/agent/agent_loop.rs:1347-1363`).
- The previously cited relay channel no longer exists in v2.

Waiting while a live producer remains active is expected notification-forwarder
behavior; there is no evidence of a task leak from a dropped sender. If a new
forwarder is added, it should still close its sender on shutdown and log a
closed-channel exit.

## Verification record

The August 2026 passes (`7e813db4`, `2d10832a`, `57e8a36f`) checked source,
regression tests and Git history. On 2026-12-20 (`39fac98a1`), source
inspection confirmed that the scheduler still serializes ordinary turns on
the same thread. The mode defaults, monitoring paths and message timeout
above were checked separately. No live worker run was performed.
