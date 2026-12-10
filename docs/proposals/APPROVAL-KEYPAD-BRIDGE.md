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
| lamp | amber = waiting, green = approved (transient), red = denied |
| long-press | `always` (only when `resume_kind.Approval.allow_always`) |

Ordering: gates arrive newest-first from the API. Put the oldest at key 0 —
an approval backlog should be worked in arrival order, not reverse.

Overflow: 15 keys, typically fewer than 15 gates live. If more, page.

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
