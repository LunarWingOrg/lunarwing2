# Approval keypad bridge — design sketch

Status: sketch, not a WI. Written 2026-12-10.

Goal: approve/deny agent tool calls from a physical keypad (Mirabox 293S or
similar) instead of switching windows.

## The pieces already exist

LunarWing's gate system is exactly the right shape for this. Nothing needs to be
added to the daemon.

**`GET /api/chat/pending-gates`** — bearer-authenticated, returns
`PendingGatesResponse { gates: Vec<PendingGateView> }`, sorted newest first.
Each view carries:

```
request_id      String (UUID)
thread_id       String
gate_name       String   ("approval", "authentication", ...)
tool_name       String
description     String   (human-readable "what this will do")
parameters      String   (pretty-printed, already redacted via safe_display_parameters)
resume_kind     Approval { allow_always } | Authentication {..} | External {..}
```

**`POST /api/chat/approval`** — bearer-authenticated.

```json
{ "request_id": "<uuid>", "action": "approve" | "always" | "deny",
  "thread_id": "<optional>", "client_turn_id": "<optional>" }
```

Returns `202 Accepted`; the resumed turn's events carry `client_turn_id`.

`thread_id` may be omitted — `resolve_approval_thread` finds the owning thread
server-side (WI#472). Send it when you have it.

### What `POST /api/chat/approval` actually returns

`202` means **queued, not resolved.** The handler parses the body, resolves the
owning thread, pushes an `ExecApproval` submission onto the channel and returns.
It never calls `take_verified` — on the approval path that happens later, in the
agent loop, after the submission is dequeued (`resolve_gate`,
`ic/src/bridge/router.rs`). The HTTP response therefore says nothing about
whether the gate was still live, and a `202` is *not* evidence that the approval
took effect.

The complete status set on this route:

| Status | Meaning | Bridge should |
|---|---|---|
| `202` | Queued for the agent loop. Not resolved. | Hold the lamp amber; wait for `gate_resolved`. |
| `404` | `No pending approval matches this request_id` — no **live** gate owns it. This is the *only* stale signal on the wire. | Treat as "already gone": go inert, clear the key. |
| `400` | Malformed UUID, unknown `action`, blank `thread_id`, invalid `client_turn_id`, or `thread_id does not own this approval request`. All are caller bugs, never staleness. | Log and re-render from a fresh poll. |
| `503` | `Failed to inspect pending approvals`, or the channel has not started. | Retry on the next poll tick. |
| `500` | `Channel closed`, or the approval failed to serialize. | Retry on the next poll tick. |

An expired gate never reaches the handler as a `400`. Expired gates are filtered
out before the lookup — `list_for_user` drops `is_expired()` entries
(`ic/src/gate/store.rs`) and `find_engine_approval_gate_for_request` runs
`filter_live_pending_gates` (`ic/src/bridge/router.rs`) — so the handler sees no
match and answers `404`. Likewise a double press produces two `202`s: the first
press only queues a message and the gate stays in the store, so the second press
still finds it. The loser's `RequestIdMismatch` surfaces as a turn reply string
inside the agent loop and never reaches the HTTP client.

## How the gate resolves internally

`resolve_gate()` takes `take_verified(key, request_id, responding_channel)`,
which atomically checks, in order:

1. **request_id match** — stale/duplicate resolutions are rejected
2. **channel authorization** — `gate.source_channel == responding_channel`
   **OR** `TRUSTED_GATE_CHANNELS.contains(responding_channel)`
3. **expiry** — expired gates are removed and fail closed

`TRUSTED_GATE_CHANNELS = ["web", "gateway"]`.

**This is the key constraint.** The approval handler synthesises an
`IncomingMessage` with channel `"gateway"`, which is trusted. So the HTTP API
can resolve gates that originated on IRC, Discord, or anywhere else — the
channel check passes on the trusted-channel rule, not on origin match.

A keypad driving that HTTP API inherits the same property. It cannot resolve
another *user's* gate (keyed by `user_id` + `thread_id`), and it cannot resolve
a stale one.

**None of those three checks run on the HTTP request.** `chat_approval_handler`
never calls `take_verified`; on the approval path its only production call site
is `resolve_gate` (`ic/src/bridge/router.rs`), reached from the agent loop after
the queued submission is dequeued. The web handler only guarantees that a gate
was *live at queue time* (the `404` above) and that the caller named the right
thread. The atomic request-id / channel / expiry checks land later, off the
request path, and their outcome is reported as a turn reply rather than an HTTP
status.

(The auth-cancel route is the one place a web handler *does* resolve inline:
`POST /api/chat/auth-cancel` calls `take_verified` through
`crate::bridge::router::auth::cancel` and surfaces its failures as
`409 Conflict`. That is an authentication gate, not an approval — the keypad
does not drive it — but it is the contrast that shows the approval route's
`202` is a choice, not a limitation of the gate store.)

## The bridge

A small daemon between the keypad and the gateway. Three responsibilities:

```
poll pending-gates (1s) ──► render keys
key press ──────────────► POST /api/chat/approval
```

### Rendering

Per gate, one key:

| Field | Source |
|---|---|
| label | `tool_name` truncated |
| image | tool-category icon, plus a colour band by `gate_name` |
| lamp | amber = waiting, green = approved (transient), red = denied — **driven by `gate_resolved`, never by the POST status** |
| long-press | `always` (only when `resume_kind.Approval.allow_always`) |

Ordering: gates arrive newest-first from the API. Put the oldest at key 0 —
an approval backlog should be worked in arrival order, not reverse.

Overflow: 15 keys, typically fewer than 15 gates live. If more, page.

### Driving the lamp

The POST response cannot tell you whether the gate resolved, so the lamp must
come from the event stream. Subscribe to `GET /api/chat/events` (SSE; a
`/api/chat/ws` WebSocket carries the same events) and key the lamp off
`gate_resolved`, which carries `request_id`, `gate_name`, `tool_name`,
`resolution` and `thread_id`:

| `resolution` | Lamp |
|---|---|
| `approved`, `approved_always` | green (transient) |
| `denied` | red |
| `expired` | go inert, render "expired" |
| `thread_terminated`, `cancelled` | go inert, render "gone" |

`gate_required` (Engine V2) / `approval_needed` is the matching "a gate is now
waiting" signal — render the key amber on those, not on a poll diff.

Two caveats if you correlate by `client_turn_id` rather than `request_id`:
`gate_resolved` is broadcast with `broadcast_for_user`, so it is **not**
message-correlated and carries no `message_id` / `client_turn_id` — correlate on
`request_id`. And do not derive the lamp from `turn_started` / `turn_finished`
alone: the resumed turn's `client_turn_id` is the one you sent with the
approval, so if you reuse the original message's id there (the gateway's own
correlation fixture does), the first turn's `turn_finished{outcome:"paused"}`
and the resumed turn's completion carry the same id. `outcome` and
`request_id` distinguish them; the id alone does not.

Polling `/api/chat/pending-gates` is still the right way to render the key set
(the SSE stream is best-effort and drops on reconnect), but it is not a
resolution signal: a gate leaves the list when it resolves *and* when it
expires, and the poll cannot tell you which.

### Interaction

- **tap** → `approve`
- **long press** → `deny` (or `always` when offered and configured)
- **tap hub / strip** → refresh now

Deliberate asymmetry: approve is easy, deny is deliberate, `always` is hardest.
This mirrors Orbtile's "hold Allow for 0.6s" reasoning — the irreversible action
needs the deliberate gesture.

### Polling

1 s is fine. The store is in-memory behind a mutex; `list_for_user` is cheap.
No websocket needed, and polling degrades gracefully when the gateway restarts.

**Do not poll `/api/chat/pending-gates` faster than 1 s.** That floor is a
client-side courtesy, not a server-enforced limit: the route carries **no rate
limiter** today. It sits on the auth-only `protected` router, its handler takes
only `AuthenticatedUser` (no `State`), and the gateway has no global
`RateLimitLayer` — so an unthrottled client can drive it at any rate (WI#1119).

What a poll actually costs, per request:

1. `list_engine_pending_gates` takes the engine-state read lock and clones every
   non-expired gate for the user out of the store mutex (`list_for_user`).
2. `filter_live_pending_gates` then runs one `gate_thread_is_live` check per
   gate, so a poll is **O(live gates)** sequential `store.load_thread` calls —
   unbounded in the number of pending gates, and not capped by any limiter.
   Authentication-fallback gates skip the load entirely.
3. Each of those `load_thread` calls is answered from `HybridStore`'s in-memory
   map. The only eviction path (`cleanup_terminal_state`) removes threads in
   `Done`/`Failed`/`Completed` and runs once at engine startup, and boot
   re-reads every thread eagerly — while a gate can only be listed while its
   thread is `Waiting`. So for a gate that survives the filter the load is
   always a memory hit; the workspace read and JSON parse are reached only by
   gates that are about to be filtered out anyway. **A poll is cheap in
   practice — but it is still O(live gates) lock acquisitions and clones, with
   no ceiling, on a route that is authenticated yet unthrottled.**

Do not "fix" this by pointing the route at `chat_rate_limiter`: that bucket is
30 requests per 60 s and is shared with `POST /api/chat/send`, so a 1 s poll
(60 per 60 s) would start failing after 30 s and would spend the user's own
message budget. A poll budget for this route has to be its own bucket.

The poll is the source of truth for *which keys exist*; the SSE stream
(`/api/chat/events`) is the source of truth for *what happened to them*. Keep
both: SSE alone drops on reconnect and leaves stale keys lit, and polling alone
cannot distinguish "resolved" from "expired" — a gate leaves the list either
way, and an expired gate does not even emit `gate_resolved` until the expiry
sweep notices it.

## Where it does *not* fit the keypad model

**Authentication gates.** `ResumeKind::Authentication` wants a *credential*,
not a yes/no. A keypad can't supply it. Render these differently (a distinct
icon, or omit them) and leave them for the web UI.

**Multi-line parameters.** `description` is one line. `parameters` is
pretty-printed JSON, which will not fit on a 64×64 or 480×854 tile. Either
truncate hard, or put the full text on the secondary display / strip.

**The description is the important part.** "Bash: rm -rf /tmp/foo" fits.
A 400-character parameter blob doesn't. Consider rendering `description` alone
and treating `parameters` as optional detail.

## Failure modes worth designing for

> **The one rule.** `POST /api/chat/approval` returns `202` for everything the
> agent loop will look at, and `404` for everything it will not. `202` is
> *accepted, not resolved*; `404` is the only stale signal on the wire; `400`
> is always a bug in the caller. Never drive the lamp from the status code —
> drive it from `gate_resolved`.

**Gateway restart mid-approval.** Gates may be persisted (`GatePersistence`) or
in-memory. On restart, re-poll; the `request_id` is stable so a pending key
re-renders with the same identity. A key whose gate vanished should render
"expired" and go inert, not disappear — otherwise the keypad silently reshuffles
under the user's finger.

**Stale press.** The user presses approve on a gate that expired two seconds
ago. The gate is already filtered out of the lookup, so the handler answers
`404 No pending approval matches this request_id` — **not** `400`, and with no
`Expired` marker in the body. `take_verified`'s `Expired` branch is real but
unreachable from this route: it only fires in `resolve_gate`, for a submission
that was queued while the gate was still live and expired before the agent loop
got to it. Treat `404` as "already gone" and render the key inert. Do not write
`catch 400 -> flash red`: a `400` here is never staleness, and the expired press
that *would* have flashed red returns `404`.

**Double press.** Two presses, two `202`s. The first press only queues a
message; the gate stays in the store until the agent loop dequeues it, so the
second press still finds a live gate and is accepted just as happily. The loser's
`take_verified` failure — `RequestIdMismatch` (→ `engine_err("stale", …)`) or
`Expired` (→ `engine_err("expired", …)`) — is a turn reply produced inside the
agent loop; the POST response was sent before it and says nothing about it. So
the bridge cannot detect the loser from the POST at all. Idempotency has to come
from the bridge: mark a key "submitted" on `202` and ignore further presses
until `gate_resolved` or the gate disappearing from `pending-gates` clears it.

**Resolution that fails after a `202`.** Because the checks run in the agent
loop, a queued approval can still be rejected for channel authorization,
expiry, or a thread that terminated in between. The POST already returned
`202`; the only feedback is the `gate_resolved` event (`expired`,
`thread_terminated`) or an `error` event. A bridge that treats `202` as
"approved" will show green for an approval that never executed.

The narrowest version of this: the gate was live when `resolve_approval_thread`
looked (so no `404`), then the expiry sweep took it before the agent loop
dequeued the submission. `handle_exec_approval` then finds no matching gate and
returns `"No matching pending approval found."` as a *turn reply* — no
`gate_resolved`, no `error` event, and the keypad's key would stay lit forever
if it only ever listens for those two. If `has_matching_engine_approval` is
false at submission-parse time, the approval does not even reach the bridge: it
falls through to the legacy v1 path with a `warn` log. In both cases the poll
is what saves you — the gate is gone from `pending-gates`, so treat "key
disappeared from a poll" as the backstop that clears a key no event ever
cleared.

**Wrong user.** If the keypad runs as a shared device but the token belongs to
one user, only that user's gates appear. That's correct behaviour, worth stating.

## Deployment shape

```
keypad ──USB HID──► deckplate (Python daemon, TOML config)
                         │
                         │ HTTP
                         ▼
                    bridge.py  ──► LunarWing /api/chat/*
                         │
                         └──► local socket the keypad reads
```

Or, if you'd rather not run two daemons: **`mirajazz`** (Rust crate,
`Mirabox 293S`) can drive the deck directly, and the whole bridge becomes one
binary in the LunarWing stack — no Python, no Deckplate, no local web server.

That is the better long-term shape, and it means the keypad becomes a
`lunarwing`-managed component rather than a separate thing to babysit.

## What this does not give you

Orbtile's session list. That's a different feature: it shows *every* session's
state (thinking / writing / tool / done), not just gates. LunarWing has the
session data, but exposing a stable per-session state feed is a separate piece
of work.

Gates are the high-value half. Do that first.
