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
It never calls `take_verified` — that happens later, in the agent loop, after
the submission is dequeued (`resolve_gate`, `ic/src/bridge/router.rs`). The HTTP
response therefore says nothing about whether the gate was still live, and a
`202` is *not* evidence that the approval took effect.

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

**None of those three checks run on the HTTP request.** `take_verified` has a
single production call site — `resolve_gate`, reached from the agent loop after
the queued submission is dequeued. The web handler only guarantees that a gate
was *live at queue time* (the `404` above) and that the caller named the right
thread. The atomic request-id / channel / expiry checks land later, off the
request path, and their outcome is reported as a turn reply rather than an HTTP
status.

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
approval, not the original paused turn's, so a `turn_finished{outcome:"paused"}`
belonging to the *first* turn can be mistaken for the resumed turn finishing.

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

**Do not poll `/api/chat/pending-gates` faster than 1 s.** It is on the same
rate-limited path as everything else on the web gateway.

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

**Gateway restart mid-approval.** Gates may be persisted (`GatePersistence`) or
in-memory. On restart, re-poll; the `request_id` is stable so a pending key
re-renders with the same identity. A key whose gate vanished should render
"expired" and go inert, not disappear — otherwise the keypad silently reshuffles
under the user's finger.

**Stale press.** The user presses approve on a gate that expired two seconds
ago. `take_verified` returns `Expired`, the handler 400s. The bridge should
catch that and flash red rather than surface a stack trace.

**Double press.** `take_verified` is atomic — the second press gets
`RequestIdMismatch`. Also benign. Treat both errors as "already gone."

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
