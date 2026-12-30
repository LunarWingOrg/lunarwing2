# Gateway Chat API (chat contract, `api_version` 1)

Normative description of the web gateway's chat surface as a machine client
uses it: Wingtip, the multimodal terminal client (`tui/`), is the reference
consumer, and the web UI uses a subset. Version 1 of the contract is milestone M2a of
the TUI design ("gateway contract in the daemon"): message correlation, turn
lifecycle events, the capabilities document, image validation, Engine V2
generated images and the `/quit` refusal. Client tokens (M2b) are not part of
this version; every authenticated request uses the master credential.

Source anchors (locate by name; line numbers drift):

| Area | Source |
| --- | --- |
| Routes and handlers | `ic/src/channels/web/server.rs`: `chat_send_handler`, `chat_capabilities_handler`, `chat_approval_handler`, `chat_auth_token_handler`, `chat_auth_cancel_handler`, `queue_engine_auth_resume`, `gateway_message_metadata`, `gateway_image_attachments`, `chat_events_handler` |
| Event stream | `ic/src/channels/web/sse.rs`: `SseManager::broadcast_correlated`, `Correlation`, `sse_payload` |
| Wire types | `ic/src/channels/web/types.rs`: `SseEvent`, `SendMessageRequest`, `ApprovalRequest`, `AuthTokenRequest`, `AuthCancelRequest`, `ChatCapabilitiesResponse` |
| Channel mapping | `ic/src/channels/web/mod.rs`: `GatewayChannel::{respond, send_status, message_lifecycle}`, `status_sse_event`, `CHAT_RATE_LIMIT`, `VOICE_RATE_LIMIT` |
| Shared vocabulary | `ic/crates/lunarwing_common/src/client_caps.rs`: `is_valid_client_id`, `TurnOutcome`, `WireLimits`, `FEATURES_CANONICAL` |
| Lifecycle hook | `ic/src/channels/lifecycle.rs`, `ChannelManager::{message_lifecycle, note_turn_outcome}`; semantics in [OUTBOUND-DELIVERY-SEMANTICS.md](../architecture/OUTBOUND-DELIVERY-SEMANTICS.md#message-lifecycle-and-turn-outcomes) |
| Image validation | `ic/src/channels/image_mime.rs`: `decode_images`, `GATEWAY_IMAGE_LIMITS` |
| Golden event file | `ic/src/channels/web/tests/fixtures/sse_current.ndjson` (see [Testing](#testing)) |
| Voice routes | [GATEWAY_VOICE_API.md](GATEWAY_VOICE_API.md) |

Key words: **must**, **must not** and **should** are requirements on clients
unless a sentence names the server.

## Detecting the contract

`GET /api/chat/capabilities` exists exactly on daemons that implement this
contract. A **404** means a daemon without it ("legacy"): no correlation
fields, no `turn_started`/`turn_finished`, invalid images silently dropped
instead of refused, no generated images on Engine V2, and `/quit` from the
gateway stops the daemon. A client must degrade (FIFO matching, settle
heuristics) and must still never send the commands of
[Inputs a client must not send](#inputs-a-client-must-not-send-as-chat).

Evolution is additive. Clients must ignore unknown event types and unknown
fields, must treat an unknown `outcome` as "unknown", and must accept
`features` entries they do not know.

## Authentication and error bodies

- Every route below is protected: `Authorization: Bearer <token>`, scheme
  case-insensitive, compared as a SHA-256 digest in constant time
  (`MultiAuthState::authenticate`). `GatewayChannel::new` installs the owner
  token from `GATEWAY_AUTH_TOKEN` or `channels.gateway_auth_token`, or generates
  one if neither supplies a token.
- `?token=` is accepted only on `GET /api/chat/events`, `/api/logs/events`
  and `/api/chat/ws` (for browsers' `EventSource`). Machine clients must not
  use query tokens: URLs end up in logs and process listings.
- Error bodies:
  - auth middleware: plain-text **401** `Invalid or missing auth token`;
  - `/api/chat` handlers: plain text;
  - [OpenAI-compatible chat completions](#openai-compatible-chat-completions)
    handler: JSON with `error.type` and `error.message`;
  - axum extractor rejections: plain text (**400** malformed JSON, **413**
    body over the limit, **415** missing `Content-Type: application/json`,
    **422** a field of the wrong shape, for example a non-string
    `client_turn_id`);
  - voice handlers: JSON `{"error","message"}` (see the voice guide).

  Clients must branch on `Content-Type` before parsing an error body.

## Shared vocabulary

### Client turn ids

The client generates one id per user turn and per control (`/interrupt`,
`/steer`), normally `crypto.randomUUID()`, and sends it as
`client_turn_id`.

- Syntax: `^[A-Za-z0-9_-]{1,64}$` (`is_valid_client_id`). An invalid id is
  rejected with **400** `invalid client_turn_id`, never rewritten.
- Ids are opaque, never parsed, and not secrets. `message_id` is a server
  UUID (`IncomingMessage::id`), also returned by the 202 of `send` and
  `approval`.

### Correlation rules

1. Every SSE event caused by a message the chat handlers stamped carries
   top-level `message_id` and, when the client sent one, `client_turn_id`,
   after the event's own fields (`type` stays first).
2. The ids are echoed on progress, approval prompts, image events, the
   reply, lifecycle events and errors of that message.
3. An approval decision and a credential resume the **original** turn: the
   client sends the owning turn's `client_turn_id` with the approval or the
   credential, and the continuation's events carry it (with the
   continuation's own `message_id`).
4. An event without message-correlation ids is out of band: proactive `broadcast` replies,
   `message`-tool sends, routine and job notices, `gate_resolved`, extension
   status. Clients show it as a background item and must not FIFO-match it to
   a pending turn. Mission notices carry a separate optional `notice_id` UUID:
   it identifies their standalone history row, never a user turn. Their optional
   `conversation_id` UUID identifies the destination Assistant conversation;
   `thread_id` retains the originating mission thread. For independent responses,
   clients use `conversation_id` (falling back to `thread_id` when absent) for
   display, unread counts and history reconciliation, never the selected view.
5. Events are scoped to the authenticated user (plus global events such as
   `heartbeat`); the client filters by `thread_id`, or the notice destination
   `conversation_id` described above.

### Turn outcomes

`turn_finished.outcome` is `lunarwing_common::TurnOutcome` in snake case:

| `outcome` | Meaning |
| --- | --- |
| `replied` | A non-empty reply was delivered before this event. |
| `no_reply` | Handling ended without a reply: suppressed or silent reply (`NO_REPLY`), a consumed control, a stale or bare approval keyword, a hook rejection (an inbound hook, or an outbound hook that rejected the reply, failed or emptied it). |
| `paused` | The turn stopped at a gate (approval, credential, external callback). A continuation follows the decision with its own `turn_started` and finish. |
| `interrupted` | A running turn was stopped by `/interrupt` (or `/stop`); on Engine V2 also an approval continuation whose approved action was still running. |
| `detached` | The turn outlived its wait budget and continues in the background. Not terminal: exactly one more `turn_finished` follows when it ends. |
| `failed` | The handler returned an error or an `Error: ...` reply or panicked, the engine reported failure (including max iterations), or the input was refused (see [Limits](#limits-wirelimits)). |
| `timed_out` | The agent loop's soft timeout fired; the timeout notice was sent. Terminal. An Engine V2 turn that keeps running can still deliver a late `response`. Clients should ignore duplicate finishes for a sealed turn. [Lifecycle bounds](../architecture/OUTBOUND-DELIVERY-SEMANTICS.md#known-gaps) |
| `cancelled` | The message did not complete: removed from the queue by an interrupt or refused by a full queue (it never ran), or cancelled by daemon shutdown while it ran. |

Readers map any other string to "unknown" (`#[serde(other)] Unknown`;
producers never emit it).

### Limits (`WireLimits`)

| Field | Gateway value |
| --- | --- |
| `max_content_bytes` | 100000 (the safety validator's default maximum) |
| `max_attachments` / `max_attachment_bytes` / `max_total_attachment_bytes` | 5 / 5242880 / 7340032 (decoded bytes) |
| `attachment_mime_types` | `image/png`, `image/jpeg`, `image/gif`, `image/webp` |
| `max_transcribe_b64_bytes` | 25165824 when voice is configured, else 0 |
| `transcribe_formats` | `wav ogg opus mp3 mp4 webm flac m4a aac` when voice is configured, else empty |
| `messages_per_minute` / `transcribes_per_minute` | 30 / 10, per user, shared with the web UI |
| `max_request_bytes` | 10485760 (the global request body limit) |
| `max_frame_bytes`, `max_in_flight`, `idle_timeout_secs` | absent (socket-only fields) |

Content over `max_content_bytes` is not refused by the HTTP layer (only by
the 10 MiB body limit): the agent's input validation rejects it and the turn
finishes `failed`. Engine V1 replies `Error: Input rejected by safety
validation: ...`; Engine V2 replies the same text without the `Error: `
prefix. Input that a blocking safety policy rule or the secret scanner refuses
ends the same way (V1 `Error: <reason>`, V2 the bare reason). On Engine V2 the
validated text includes the `<attachments>` block that describes attached
images, so content just under the limit plus images can still be refused.
Clients enforce the limit before sending.

## `GET /api/chat/capabilities`

Protected, not rate-limited.

```json
{
  "api_version": 1,
  "server_version": "2.2.5",
  "engine": "v2",
  "features": ["status", "attachments", "transcribe", "stream"],
  "limits": {
    "max_content_bytes": 100000,
    "max_attachments": 5,
    "max_attachment_bytes": 5242880,
    "max_total_attachment_bytes": 7340032,
    "attachment_mime_types": ["image/png", "image/jpeg", "image/gif", "image/webp"],
    "max_transcribe_b64_bytes": 25165824,
    "transcribe_formats": ["wav", "ogg", "opus", "mp3", "mp4", "webm", "flac", "m4a", "aac"],
    "messages_per_minute": 30,
    "transcribes_per_minute": 10,
    "max_request_bytes": 10485760
  },
  "voice": {"provider": "lunarvoice", "stt": true, "tts": true},
  "credential": "master"
}
```

- `server_version`: the daemon's package version.
- `engine`: `"v2"` when Engine V2 routing is enabled (`ENGINE_V2`), else
  `"v1"`. Gateway turns route through V2 only when the engine is enabled.
- `features`, always in the canonical order `status, attachments, transcribe,
  stream, client_tokens`: `status` and `attachments` always; `transcribe` when
  the voice API is configured (`TRANSCRIPTION_PROVIDER=lunarvoice` plus
  `VOICE_AUTH_TOKEN`); `stream` when `engine` is `"v2"` (`stream_chunk`
  events are produced only by Engine V2); `client_tokens` only when the daemon
  loads `state/gateway-client-tokens.json` and authenticates the client tokens
  registered there (M2b; never in this version). `mt-admin tui-access` reads
  this document with the master token before minting a client token and
  refuses, writing nothing, when the feature is absent or the route answers
  404.
- `voice.provider`: `"lunarvoice"` when the voice API exists, else `null`, and
  then `stt` and `tts` are `false`.
- `credential`: always `"master"` in this version (M2b adds `"client"`).
- The document's existence implies everything else in this guide.

## Threads

- Create: `POST /api/chat/thread/new` (no body) answers
  `{"id","state","turn_count","created_at","updated_at","thread_type","channel"}`.
- List: `GET /api/chat/threads` answers `{"assistant_thread", "threads",
  "active_thread"}`. `active_thread` is a legacy V1 pointer; clients ignore it.
- There is no server-side "select thread". Clients must use UUID thread ids
  from these endpoints: Engine V2 adopts the UUID as its engine thread id, so
  SSE `thread_id` equals the client's thread id. A non-UUID id makes V2 mint
  its own id, and history answers 400.

## `POST /api/chat/send`

```json
{
  "content": "what is in this screenshot?",
  "thread_id": "5f0e4a52-6a3e-4a8f-9a1e-2b9d6c1e7a10",
  "timezone": "Europe/Berlin",
  "images": [{"media_type": "image/png", "data": "iVBORw0KGgoAAAANSUhEUgAA..."}],
  "client_turn_id": "0193f2a1-7c3e-4d4a-b1e2-6f0c9a8b7d6e"
}
```

- `content` is required (it may be `""` when images are attached).
- `thread_id` is required: **400** `thread_id is required for /api/chat/send`.
- `timezone` is optional; the `X-Timezone` header is the fallback.
- `client_turn_id` is optional; invalid: **400** `invalid client_turn_id`.
- `images` (optional): see [Images](#images).
- Checks run in this order: `thread_id`, `client_turn_id`, rate limit, images.
  A request refused before the rate limit does not consume a slot; a request
  with an invalid image does.
- Response: **202** `{"message_id":"<uuid>","status":"accepted"}`.
- Errors: **400** as above; **429** `Rate limit exceeded. Try again shortly.`
  (30 per 60 s per user, shared with the web UI; controls count too);
  **413**/**422** for images; **503** `Channel not started`; **500**
  `Channel closed`; extractor rejections (400, 413, 415, 422).

The daemon queues `IncomingMessage::new("gateway", user_id, content)` on the
thread with this metadata (`gateway_message_metadata`):

```json
{"user_id": "derpy", "thread_id": "5f0e4a52-…", "message_id": "0b8a6c1e-…", "client_turn_id": "0193f2a1-…"}
```

Scheduling: Engine V2 user input from the gateway runs in parallel lanes
keyed by `(channel, user, thread)`, at most 4 at a time, and messages of one
thread run in order. Everything else (Engine V1, approvals, commands) runs one
message at a time in arrival order, except the priority controls
`/interrupt`, `/stop` and `/steer`, which are handled at once.

### Images

`images[]` carries base64 without a `data:` prefix. The server validates the
whole list with `decode_images(GATEWAY_IMAGE_LIMITS, "web-image")` before the
message is queued, in this order:

1. at most 5 images;
2. the decoded total that the base64 lengths imply (exact for valid,
   padded base64) is at most 7 MiB;
3. per image: the base64 length fits 5 MiB decoded; the declared
   `media_type` starts with `image/` (case-insensitive); the data decodes; it
   is not empty; it is at most 5 MiB; the running total is at most 7 MiB;
4. per image: the type is sniffed from the magic bytes and must be PNG,
   JPEG, GIF (87a/89a) or WebP. SVG, BMP, TIFF, HEIC, AVIF and ICO are
   refused.

The sniffed type replaces the declared one. Attachment ids are
`web-image-<uuid v4>`; file names are `image-<n>.<ext>` (1-based). Any
rejection fails the whole request with a plain-text body naming the image
(1-based):

| Status | Body |
| --- | --- |
| 422 | `image 6 rejected: too many images (6, at most 5)` (names the first image over the limit) |
| 413 | `image 2 rejected: larger than 5242880 bytes` |
| 413 | `images rejected: the images exceed 7340032 bytes in total` |
| 422 | `image 1 rejected: invalid base64` |
| 422 | `image 1 rejected: unsupported image type (allowed: png, jpeg, gif, webp)` |
| 422 | `image 1 rejected: no image data` |

Lengths are checked before decoding, so an oversize payload answers 413 even
when its base64 is also invalid. Clients pre-validate type and sizes with
the advertised limits and should display the body as is. Every image sent is
stored in the tenant workspace (the TUI discloses this); there is no expiry.

## `GET /api/chat/events` (SSE)

- `text/event-stream`. Each frame is `event: <type>` plus one
  `data: <json>` line whose object carries the same `type`. An empty comment
  every 15 s keeps idle streams open; clients should reconnect after about
  45 s without bytes.
- Scope: events for the authenticated user plus global events. One stream
  per client is enough; filter by `thread_id`.
- Cap: 100 connections per gateway, SSE streams and WebSockets together. A
  new SSE stream beyond it answers **503** `Too many connections`; a
  WebSocket beyond it is upgraded (101) and then closed at once.
- Lag: the broadcast buffer holds 256 events. A subscriber that falls behind
  receives `stream_gap {"missed_events": n}` and continues. There is no `id:`
  field and no `Last-Event-ID`; recover by resynchronizing (history and
  pending gates).
- Size: `image_generated` carries a whole data URL (up to 16 MiB). Parsers
  must accept data lines of at least 24 MiB and decode UTF-8 across chunk
  boundaries.
- Open the stream before the first `send`, so that no event of the turn is
  missed.

### Event catalog

"Corr" means the event carries `message_id` and `client_turn_id` when a
stamped message caused it.

| `type` | Fields | Producer | Corr |
| --- | --- | --- | --- |
| `turn_started` | `thread_id` | lifecycle `Started` | yes |
| `turn_finished` | `thread_id`, `outcome` | lifecycle `Finished`, after the reply | yes |
| `response` | `content`, `thread_id`, `emotes?`, `notice_id?`, `conversation_id?` | the reply (`respond`); proactive `broadcast`, mission results | yes for replies, no for proactive |
| `thinking` | `message`, `thread_id?` | V1 and V2 status text | yes |
| `stream_chunk` | `content`, `thread_id?` | V2 only; the final `response.content` is canonical | yes |
| `tool_started` / `tool_result` / `tool_completed` | `name` / `name, preview` / `name, success, error?, parameters?` | V1 and V2 (V2 previews at most 1000 bytes; on V2 `parameters` is the duration, for example `"8123ms"`) | yes |
| `image_generated` | `data_url`, `path?`, `thread_id?` | V1 and V2 image tools; replaces the tool's `tool_result` | yes |
| `reasoning_update` | `narrative`, `decisions[{tool_name, rationale}]`, `thread_id?` | V1/V2 tool summaries; opted-in V2 live provider snapshots with `decisions: []` | yes |
| `status` | `message`, `thread_id?` | progress and misc (skills, external waits); an empty `message` must be ignored | yes |
| `approval_needed` | `request_id`, `tool_name`, `description`, `parameters` (redacted, pretty JSON), `thread_id?`, `allow_always` | V1, V2 | yes |
| `gate_required` | `request_id`, `gate_name`, `tool_name`, `description`, `parameters`, `resume_kind`, `thread_id?` | V2; deduplicate with `approval_needed` by `request_id` | yes |
| `gate_resolved` | `request_id`, `gate_name`, `tool_name`, `resolution`, `message`, `thread_id?` | V2 | no |
| `auth_required` / `auth_completed` | `extension_name`, `instructions?`, `auth_url?`, `setup_url?` / `extension_name`, `success`, `message` | agent status: correlated; the `auth-token` handler: not correlated | partly |
| `turn_cost`, `suggestions` | as named | V1 only | yes |
| `thread_state_changed`, `turn_recovery`, `child_thread_spawned` | as named | V2 | yes |
| `job_started` | `job_id`, `title`, `browse_url` | defined by the wire schema and exercised by the fixture; no current production emitter | — |
| `job_message`, `job_tool_use`, `job_tool_result`, `job_status`, `job_result` | `job_id`, `event_id?`, event-specific fields | the owner-scoped job event bus | no |
| `extension_status`, `skill_activated`, `error`, `heartbeat`, `stream_gap` | as named | extensions, unused, unused, global, lag | no |

Jobs → Activity merges live events with `GET /api/jobs/{id}/events`. Within
the authenticated owner's job, compare the top-level `event_id` strings in
lexicographic order. The daemon assigns this ID before the asynchronous write;
the numeric history `id` still identifies the database row. A container's
result and matching completion report share an ID. Each ACP prompt result has
its own, even when the session and text repeat. Legacy rows without an
`event_id` retain database order before the stamped events. Equal text alone
never establishes a match. The browser retains 500 live events per job and
clears the buffer after 60 seconds of inactivity following a result. The
visible rows keep their IDs until the view is replaced.

`GET /api/jobs/{id}/events` serves **one bounded page** per request, not the
job's whole persisted history: a long-running job stores one row per streamed
delta, so an unbounded read would size the gateway's memory by the job's
lifetime. The response is `{"job_id", "events", "has_more", "next_before"}`.
`events` is the most recent page, ascending by row `id`; `limit` (default
`500`, clamped to `1..=1000`) sizes it. When `has_more` is true, older rows
exist and `next_before` is the **smallest row `id` of this page** — an
exclusive cursor on the database row id, never on `event_id`. Repeat the
request with `?before=<next_before>` to walk backwards; `limit` may be
combined with it. `has_more` is exact, not inferred from the page length: the
handler reads one row past the page and reports `true` only when that row
exists, so a final page that happens to be full reports `has_more: false`
instead of promising an empty follow-up request.
The cursor is exclusive and independent of display order, because a terminal
result can be persisted before rows that display earlier: a silent cutoff by
row id would hide it from a returning user. Ownership is re-checked on every
page, so a cursor cannot be replayed against another user's job. The browser
shows the newest page and offers **Load older events** when `has_more` is set.
Stamped events display in `event_id` order. Each run of unstamped events
stays in database order immediately after its preceding saved stamp. Until
that stamp loads, the run appears before the next saved stamp. While an older
page loads, live events still render, but auto-scroll pauses so the first
visible row matching the current filter keeps its position.

For `job_result` and `job_tool_result`, an explicit `success` boolean takes
precedence over `status`. Missing or unrecognized outcomes display as unknown.
External-worker results persist `content`, `status` and `success` together.
When history and a live result share an `event_id`, Activity shows one row
with the stored detail, whichever arrives first.

Live provider reasoning is off by default. Set `ENGINE_V2_STREAM_REASONING=true`
(or `1`) to emit it on the gateway only; browser and TUI clients then receive
an immediate snapshot followed by at most one snapshot every 300 ms per LLM
stream, with pending reasoning flushed before answer text and at stream end.
Each `narrative` is the trailing **16 KiB** of cumulative reasoning, cut at a
UTF-8 boundary, so clients replace rather than append it and may no longer show
the earlier prefix. These events are live-only, never enter durable thread
history, and are not forwarded to WASM channels, XMPP, or the local REPL.
Tool-selection summaries keep the same event shape and are not affected by the
opt-in flag.

Wingtip maps `decisions: []` to a replacement `turn.reasoning` snapshot, keeps
the latest sanitized multiline tail on the correlated turn, and hides that
block when the turn is sealed. Non-empty tool decisions still produce activity
entries. Operator setup and the unscoped-routine restriction are in
[tenant configuration](../ops/TENANT-CONFIGURATION.md#live-provider-reasoning-wi546).

Typical Engine V2 turn with one image tool call:

```text
event: turn_started          data: {"type":"turn_started","thread_id":"T","message_id":"M","client_turn_id":"C"}
event: thinking              data: {"type":"thinking","message":"Processing...","thread_id":"T","message_id":"M","client_turn_id":"C"}
event: thread_state_changed  data: {"type":"thread_state_changed","thread_id":"T","from_state":"Created","to_state":"Running",…corr}
event: stream_chunk          data: {"type":"stream_chunk","content":"Let me draw","thread_id":"T",…corr}
event: tool_started          data: {"type":"tool_started","name":"image_generate","thread_id":"T",…corr}
event: image_generated       data: {"type":"image_generated","data_url":"data:image/png;base64,iVBOR…","thread_id":"T",…corr}
event: tool_completed        data: {"type":"tool_completed","name":"image_generate","success":true,"parameters":"8123ms","thread_id":"T",…corr}
event: response              data: {"type":"response","content":"Here is the image.","thread_id":"T",…corr}
event: turn_finished         data: {"type":"turn_finished","thread_id":"T","outcome":"replied","message_id":"M","client_turn_id":"C"}
```

Generated images: the data URL starts with
`data:image/{png|jpeg|gif|webp};base64,` (the prefix is lowercased by the
server), has a non-empty body and is at most 16 MiB in total. The server does
not sniff generated bytes; clients must decode and sniff them before
rendering, and must never load `path` (a caption, not a source). Both engines
parse the image tools' output with one parser (`parse_image_sentinel`).
Before this contract, Engine V1 never recognised the real tool output (it
arrives JSON-encoded) and showed it as a `tool_result` preview, and Engine V2
had no `image_generated` at all; now both send `image_generated` and no
preview. Exception: actions run through the engine's parallel batch path
(CodeAct `__execute_actions_parallel__`) still show the preview.

### Turn lifecycle

`turn_started` and `turn_finished` are emitted only for messages that carry
a `message_id` from the chat handlers (`send`, `approval`, the V2 credential
resume) and a thread. Internal messages (job monitor, routines) and
WebSocket sends emit neither. The rules (the daemon-side contract is in
[OUTBOUND-DELIVERY-SEMANTICS.md](../architecture/OUTBOUND-DELIVERY-SEMANTICS.md#message-lifecycle-and-turn-outcomes)):

1. `turn_started` when the agent dequeues the message (immediately for
   priority controls), then progress, then the `response` if any, then
   exactly one `turn_finished`. The reply is always broadcast before the
   finish of its message.
2. `detached` is followed by exactly one more `turn_finished` (the late
   result); a client keeps the turn open in the background until then.
   `timed_out` is never followed by another finish: when an Engine V2 turn
   outlives the soft timeout, its late reply arrives as a correlated
   `response` only.
3. `paused` is followed, after the decision, by the continuation's
   `turn_started` (new `message_id`, the original `client_turn_id`) and its
   own finish. On Engine V2 the uncorrelated `gate_resolved` of the decision
   comes after that `turn_started`.
4. Some messages finish without starting: queued prompts removed by an
   interrupt (`cancelled`), and a message refused because the deferred queue
   (256 messages) is full (`response` "Agent is busy and its deferred message
   queue is full. Try again after the active turn finishes." then
   `cancelled`).
5. Messages still queued when the daemon exits get no finish; a client
   resynchronizes on reconnect.
6. Clients should still tolerate a finish before the reply and a duplicate
   finish for a sealed turn (legacy or racing producers).

When a `wait=true` worker releases the chat turn, its later result arrives
as an independent `response` on the original `thread_id`. It carries neither
`message_id` nor `client_turn_id` and emits no additional lifecycle events.
Keep the response for that thread across view switches: chat history contains
the original turn and has no separate row for the live result.

## Approvals and gates

- Prompts: `approval_needed` (always) and `gate_required` (Engine V2).
  After a reconnect, `GET /api/chat/pending-gates` answers
  `{"gates":[{"request_id","thread_id","gate_name","tool_name","description","parameters","resume_kind"}]}`,
  and history carries `pending_approval`.
- Decide with `POST /api/chat/approval`:

```json
{"request_id": "6c0f2a8e-1f9b-4d3e-a1c2-7b5e9d0f4a21", "action": "approve",
 "thread_id": "5f0e4a52-6a3e-4a8f-9a1e-2b9d6c1e7a10", "client_turn_id": "0193f2a1-7c3e-4d4a-b1e2-6f0c9a8b7d6e"}
```

  - `action`: `approve`, `always` or `deny`. `client_turn_id` is the
    **owning turn's** id. Answer: **202** `{"message_id","status":"accepted"}`.
  - The approval is queued as a message with the same metadata as a send, so
    the continuation's events are user-scoped and correlated to the owning
    turn, with their own lifecycle events.
  - Errors (plain text): **400** `Unknown action: <action>`,
    `Invalid request_id (expected UUID)`, `invalid client_turn_id`,
    `thread_id must not be blank when supplied`,
    `thread_id does not own this approval request`; **404**
    `No pending approval matches this request_id`; **503**
    `Failed to inspect pending approvals`. Not rate-limited.
- Approvals resolve against the authenticated owner's gates only. A client
  holds the same approval authority as the web UI.

## Credentials (`auth-token`, `auth-cancel`)

- For Engine V2 tools the pending authentication gate provides the credential
  name and setup instructions. Its `gate_required` and `auth_required` events
  describe one prompt. A failed `tool_completed` event is diagnostic only:
  never open credential entry or derive an extension name from its text.
- `POST /api/chat/auth-token`
  `{"extension_name","token","request_id?","thread_id?","client_turn_id?"}`
  and `POST /api/chat/auth-cancel`
  `{"extension_name","request_id?","thread_id?","client_turn_id?"}`.
  `request_id` and `thread_id` are UUIDs and go together (**400**
  `request_id and thread_id must be supplied together`); a named gate that is
  no longer pending answers **409**
  `Authentication request is stale or no longer available`.
- `client_turn_id` is the owning turn's id, validated like `send`. When an
  Engine V2 authentication gate for the extension is pending, a successful
  `auth-token` queues a resume message carrying the gateway metadata (its own
  `message_id`, the sent `client_turn_id`), so the resumed turn's events and
  its `turn_started`/`turn_finished` belong to the owning turn.
- Otherwise (Engine V1, or no V2 gate), and for `auth-cancel` on both
  engines, the request is handled outside the agent loop: no lifecycle
  events. The handler announces the result with an uncorrelated
  `auth_completed` (or `auth_required` to retry); on V2 a cancelled gate is
  announced by `gate_resolved{"resolution":"cancelled"}`. A client seals the
  owning turn when the POST returns 2xx.
- The credential travels only in this request body; it is never echoed in an
  event. Answers are `{"success","message",...}` with 200, also when
  `success` is false.

## Interrupt and steer

There is no cancel endpoint. Interrupt with `POST /api/chat/send
{"content":"/interrupt","thread_id":"T","client_turn_id":"<new id>"}`
(`/stop` is equivalent). It is a priority control handled at once; on Engine
V2 it stops every running thread of the conversation. The control gets
`response` "Interrupted." or "Nothing to interrupt." and
`turn_finished{replied}` under its own id; the interrupted turn finishes
`interrupted` (on V1 it also gets a `response` "Interrupted."); queued prompts
of the lane removed by the interrupt finish `cancelled`. On Engine V2 an
approval continuation whose approved action is still running is interrupted
too: the action's effects stand, the thread is not resumed, and the
continuation finishes `interrupted`. Steer with
`/steer <note>`; its acknowledgement is a `response` under the steer's id.
Both count against the chat rate limit.

On V1, an idle or interrupted note is drained while the next turn is constructed
and inserted immediately before the new user request with explicit pre-turn
framing, so the first provider request contains it in the correct order
(WI#584). A live V1 turn instead receives it at the next iteration boundary.
V2 persists idle notes on the conversation for its next foreground turn. After
a V1 soft timeout, what happens to queued input depends on how the turn ends.
If the timed-out turn still completes with a response, suppressed-response
cleanup discards both pending messages and steer notes. If it hangs past the
hard-kill grace and is aborted, both queues are kept and delivered to the next
turn. A client cannot tell the two cases apart from the timeout alone, so it
must not replay those notes automatically: after a hard abort a replayed note
would arrive twice.

## History

`GET /api/chat/history?thread_id=<uuid>&limit=50&before=<rfc3339>&before_id=<uuid>`
returns `thread_id`, `turns`, and `has_more`. `oldest_timestamp` and
`oldest_message_id` (the pagination cursor) and `pending_approval` are omitted
when absent.

When `has_more` is true, send `oldest_timestamp` as `before` and
`oldest_message_id` as `before_id` on the next request. The server looks up
the message's write order within that conversation and timestamp. This keeps
equal-time messages in order, including tools written just before their answer.
Legacy requests with `before` alone return only rows strictly earlier than the
timestamp and can skip older rows tied with it (WI#1211).

`limit` targets a number of stored rows (default 50, clamped to 1–1000).
The server reads additional batches as needed to keep the oldest turn's
question, recovery markers, tools and answer together. Standalone assistant
rows can start a page. Each page is chronological; prepend older pages.
Each turn includes `turn_number`,
`user_input`, `response`, `state`, `started_at`, `completed_at`, and `tool_calls`.
`response` and `completed_at` can be `null`; `reasoning` and the flattened
recovery fields (`failure_kind`, `recovery_state`, `recovery_attempt`, `error`)
are omitted when absent. Each tool call includes `name`, `has_result`, and
`has_error`; it only includes `result_preview` or `error` when present.
Durable V2 history shows an in-flight turn as `Failed`; `user_input` is the
effective content (with an `<attachment>` block for images); history carries
no `message_id` or `client_turn_id`.

The browser reconciles foreground progress from the newest question's server
state, independently of reply deduplication. The known pre-send question cannot
settle a queued local send. A different question, or an observed transition of
the same server question, restores pending progress or clears terminal progress
even when server clocks differ or attachments augment the submitted text.

If the newest page contains only notices and `has_more` is true, the browser
keeps any live text until an older page reveals the question. That page can
restore progress only if the foreground turn has stayed unchanged since the
newest page loaded. A reply, terminal event, or new send in that conversation
supersedes an older pending marker. Scrolling still prepends history and
reconciles notice IDs.

A local send's ID alone cannot associate it with a history answer. Reply
deduplication requires matching response text plus either the submitted question
with a new `started_at` at or after the local send, or an observed
pending-to-answered transition of the same question (excluding the known
pre-send question). Without that evidence SSE is rendered rather than discarded.

Uncorrelated notices neither finish foreground progress nor consume a pending
reply's deduplication guard. Since notices can be broadcast before persistence,
the browser retains each live occurrence across history refreshes until its
standalone row arrives. Mission-notice rows include `notice_id`, the same UUID
allocated before the live broadcast and used for persistence after acceptance.
The first accepting channel determines the Assistant history destination. The
gateway resolves that destination before its live push and carries it in
`conversation_id`; external-channel deliveries use the same field on the
fallback web push. A gateway that accepts later in the channel list uses the
already chosen destination and prevents a second fallback push. No notice row
is written until delivery is accepted. Without a resolvable database destination,
delivery retains its originating thread and no durable destination is claimed.
This also deduplicates history-before-event delivery without confusing older
equal-text notices, including on the first page. Other rows omit `notice_id`.
For legacy events without identity, the first observed page establishes a
baseline; only subsequently observed new rows can account for the overlay.
An ambiguous legacy event is retained rather than silently lost.

## Inputs a client must not send as chat

- `/quit`, `/exit`, `/shutdown`: refused by the daemon for the `gateway` (and
  `unix_socket_repl`) channel. The turn gets `response` "Error: /quit, /exit
  and /shutdown cannot stop the LunarWing daemon from this channel. Close the
  client instead; operators use the service manager
  (lunarwing-mt-admin.sh stop-tenant)." and `turn_finished{failed}`; the
  daemon keeps running. Legacy daemons stop on these commands, so clients
  intercept them locally on every daemon.
- A silent reply (a V1 reply that `is_silent_reply` reads as silent:
  `NO_REPLY`, optionally followed by up to four whitespace or ASCII
  punctuation characters, for example `NO_REPLY.`; or Engine V2
  `Completed{response: None}`) finishes `no_reply` on every channel (WI#550).
  Both producers use the empty-response suppression sentinel, so the daemon
  keeps running and nothing is sent. V2 writes no assistant compatibility-history
  row; V1 keeps the literal `NO_REPLY` response in its in-memory thread history and
  database as before, since persistence precedes outbound suppression. The DEC-1
  guard on the two client channels remains as a backstop for any other `Ok(None)`.
- `/restart`: an operator action (`lunarwing-mt-admin.sh restart-tenant`); the
  TUI refuses it locally.
- Bare approval keywords (for example `yes`, `ok`, `no`, `deny`, `always`;
  the full list is in `SubmissionParser::parse`) with no prompt pending: the
  daemon consumes them as a control and answers `turn_finished{no_reply}`.
  Clients confirm before sending them.

## WebSocket (`/api/chat/ws`)

The WebSocket path serves browser-origin clients; the bundled web UI does not
use it (it uses SSE and `fetch`), and machine clients use SSE plus
`POST /api/chat/send`. The upgrade must carry an `Origin` header whose host
is `localhost`, `127.0.0.1` or `[::1]`: without one the gateway answers
**403** `WebSocket Origin header required`, with another host **403**
`WebSocket origin not allowed`. Over the connection cap the upgrade still
succeeds (101) and the socket is closed at once; there is no 503. It has no
rate limit, its messages carry no correlation metadata (so no lifecycle
events), and its events never carry `message_id`/`client_turn_id`. Images
sent over it are validated like `send`; a rejection answers a WebSocket
`error` frame with the same text and the message is not forwarded.

## OpenAI-compatible chat completions

`POST /v1/chat/completions` proxies a completion directly to the configured
LLM provider. These rules apply to every client, with or without streaming.
The gateway returns HTTP **400** with `error.type: "invalid_request_error"`
for the following input errors before calling the provider or opening an SSE
stream:

- **Assistant history:** Each `tool_calls[].function.arguments` string must
  contain valid JSON. A literal `"{}"` is valid. Malformed JSON now fails with
  the message and tool-call indices. These calls describe past interactions;
  the gateway forwards them as history and does not execute them on a worker.
- **`tool_choice`:** Use `"auto"`, `"required"` or `"none"`. The gateway also
  accepts a single-key object such as `{"type":"none"}` for these modes.
  Omission or `null` leaves the provider default in effect. `"auto"` and
  `"required"` need at least one function tool. Unknown modes, extra keys
  and named function selections are rejected. A named choice previously
  became `"required"`, which allowed any listed function.
- **`stop`:** Use a string or an array of strings. A mixed array fails at
  the first non-string entry. Omission, `null` and `[]` leave stops unset.

## Testing

- Golden event file: `ic/src/channels/web/tests/fixtures/sse_current.ndjson`,
  one `{"event": <name>, "data": <payload>}` line per frame, with the payload
  bytes exactly as sent on the `data:` line. It is produced by the real
  channel methods and read back from a real SSE response body, covers every
  `SseEvent` variant, and fails `sse_current_fixture_matches_server_output`
  when the server output changes. Regenerate and review the diff with
  `LW_REGEN_FIXTURES=1 taskset -c 0-11 cargo test -j12 --lib -- channels::web::tests::correlation`.
  `tui/test/transport/sse-fixture.test.ts` replays the fixture through the
  client's SSE parser and `parseGatewayEvent` / `mapGatewayEvent` decoders.
  It runs as part of `bun test` in the `tui-ts` CI job (`.gitlab/ci/validate.yml`).
- Server tests: `cargo test --lib -- channels::web` (correlation, lifecycle,
  images, capabilities, voice), `--test e2e_turn_lifecycle` and
  `--test e2e_quit_refusal` (`--features libsql`).
- Chat completions: `taskset -c 0-11 cargo test --test openai_compat_integration`
  from `ic/` exercises both stream settings with a mock provider.
- Client tests: `cd tui && bun test` runs the mock gateway in `legacy` and
  `current` modes.
