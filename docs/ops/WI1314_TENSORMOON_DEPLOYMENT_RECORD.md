# WI#1314 — TensorMoon deployment comparison: Chat Completions invalid input

Evidence record for [work item #1314](https://git.lunarwing.org/lunarwing/lunarwing2/-/work_items/1314),
the TensorMoon/proxy deployment check for the gateway validation change.
Recorded 2026-12-31 by SweetieBot. `ic/src` is unchanged; this record
observes deployments only.

The gateway fix is on `master` at `c3a465829` and on `490677abd`:
`d593d1d8a` merged !3606, and `412a9880f` added its review fixes. The client-visible contract is in
[`GATEWAY_CHAT_API.md`](../guides/GATEWAY_CHAT_API.md#openai-compatible-chat-completions):
HTTP 400 `invalid_request_error` before provider dispatch or SSE.

## Identified deployments

All three tenants on this host were identified from the daemon startup banner
in `<tenant home>/lunarwing/logs/lunarwing.err` (see
[`DEBUG_LOG.md`](../guides/DEBUG_LOG.md)), the tenant checkout `HEAD` and the
binary timestamp. The package version alone does not identify a build.

| Tenant | Init | Gateway bind | Running revision | Built (UTC) | Per-tenant proxy |
| --- | --- | --- | --- | --- | --- |
| `kawarimi-rehearsal2` | OpenRC | `127.0.0.1:10070` | `e3570c68` (v2.2.6) | 2026-12-21T03:15:00Z | not deployed |
| `kawarimi-rehearsal` | OpenRC | `127.0.0.1:10020` | `39fac98a` (v2.2.6) | 2026-12-20T09:30:14Z | not deployed |
| `scootaloo` | OpenRC | `0.0.0.0:10010` | `bee7c73b` (v2.2.5) | 2026-12-19T18:02:55Z | not deployed |

**None of the deployed gateways contains the fix.** `d593d1d8a` / `412a9880f`
are ancestors of `master` `c3a465829` and of
`aragents/kimil00p/v2.2.7.0` `490677abd`; the latest tag is `v2.2.6.1`, and no
`v2.2.7.0` tag exists. The three deployed revisions are all pre-`d593d1d8a`.

**No LunarWing per-tenant proxy is deployed on this host**, so the
gateway-through-proxy path is `N/A`:

- `/etc/lunarwing/ports.json` records `enable_proxy: false` for all three tenants.
- No tenant has `env/proxy.env`; the proxy ports (10014, 10024, 10074) have no listener.
- No `/etc/init.d/lunarwing-proxy-*` exists; `lunarwing-mt-admin.sh status`
  reports `lunarwing-proxy-<tenant>: unknown` (not installed).
- `GATEWAY_HOST=127.0.0.1` on the tested tenant; no reverse proxy is in front of it.

**TensorMoon upstream.** The tenant's configured LLM endpoint is a TensorMoon
gateway reporting version `2026.6.0` (`/status` and the
`x-tensorzero-gateway-version` response header). Its deployed revision is
**unknown**: no deployment manifest is readable from this host and SSH key
access to the host was refused (`Permission denied (publickey,password)`).
The daemon dials this endpoint directly (`LLM_BASE_URL`); no proxy is in the path.

### Record fields

| Field | Direct gateway | LunarWing proxy |
| --- | --- | --- |
| Target name | `kawarimi-rehearsal2` (loopback gateway) | not deployed |
| Checked at (UTC) | 2026-12-31T06:15Z–06:16Z | 2026-12-31T06:17Z |
| Deployed revision | `e3570c68` | N/A |
| Source of revision | startup banner, checkout `HEAD`, binary mtime | registry, init, listener evidence above |
| Package version | 2.2.6 | N/A |
| Active route | `POST /v1/chat/completions` → daemon → TensorMoon `2026.6.0` | N/A |
| Advertised support | [Gateway Chat API contract](../guides/GATEWAY_CHAT_API.md#openai-compatible-chat-completions) | N/A |

| Field | TensorMoon upstream |
| --- | --- |
| Target name | `kawarimi-rehearsal2`'s configured TensorMoon test upstream (NetBird overlay) |
| Checked at (UTC) | 2026-12-31T06:15Z–06:16Z |
| Deployed revision | **unknown** — only the version `2026.6.0` is readable; no manifest access |
| Package version | `2026.6.0` |
| Routing evidence | `LLM_BASE_URL` in `/home/kawarimi-rehearsal2/lunarwing/env/lunarwing.env`; tenant has no proxy |
| Serving component | TensorMoon itself (`x-tensorzero-gateway-version: 2026.6.0`) |

## Method

Synthetic requests only, no credentials or raw bodies recorded. Every case used
`model: "tensorzero::function_name::lunarwing"` and `max_tokens: 200`, with
`stream: false` and `stream: true`.

- **Gateway path:** `POST http://127.0.0.1:10070/v1/chat/completions` on
  `kawarimi-rehearsal2` with its gateway bearer token.
- **TensorMoon path:** `POST <LLM_BASE_URL>/chat/completions` on the same
  upstream with the tenant's LLM bearer token, bypassing the LunarWing gateway,
  to attribute each rejection to the component that returned it.

Cases:

1. **Malformed arguments** — assistant history tool call with truncated
   `function.arguments` (`{"location": "Paris"`), followed by the matching tool
   result and a user message.
2. **Valid `{}` control** — the same history with `arguments: "{}"`.
3. **Mixed `stop` array** — `stop: ["STOP", 7]`.
4. **Named `tool_choice`** — `{"type":"function","function":{"name":"get_time"}}`
   with two function tools (`get_weather`, `get_time`).
5. **Unsupported `tool_choice`** — `tool_choice: "unsupported"` with the same tools.
6. **Valid control** — `{}` arguments history, both tools, `tool_choice: "auto"`,
   `stop: ["STOP", "END"]`.

## Results

`SSE started` is `yes` only when the response began a `text/event-stream` body.
No gateway case returned HTTP 400 `invalid_request_error`.

| Case | Stream | Gateway (`e3570c68`) | SSE | TensorMoon `2026.6.0` (direct) | SSE |
| --- | --- | --- | --- | --- | --- |
| 1. Malformed arguments | false | 200 JSON, dispatched (`finish_reason=length`) | no | 200 JSON (accepted) | no |
| 2. Valid `{}` control | false | 200 JSON, dispatched (`finish_reason=length`) | no | 200 JSON | no |
| 3. Mixed `stop` | false | 200 JSON, dispatched (`finish_reason=stop`) | no | 400 `stop: data did not match any variant of untagged enum StopSequences` | no |
| 4. Named `tool_choice` | false | 200 JSON, tool call `get_time` | no | 200 JSON, tool call `get_time` | no |
| 5. Unsupported `tool_choice` | false | 200 JSON, tool call `get_time` | no | 400 `tool_choice: Invalid tool choice string: unsupported` | no |
| 6. Valid control | false | 200 JSON, dispatched (`finish_reason=stop`) | no | 200 JSON, tool call `get_weather` | no |
| 1. Malformed arguments | true | 200 SSE (`x-lunarwing-streaming: simulated`) | yes | 200 SSE | yes |
| 2. Valid `{}` control | true | 200 SSE (`x-lunarwing-streaming: simulated`) | yes | 200 SSE | yes |
| 3. Mixed `stop` | true | 200 SSE (`x-lunarwing-streaming: simulated`) | yes | 400 `stop: ...` | no |
| 4. Named `tool_choice` | true | 200 SSE (`x-lunarwing-streaming: simulated`) | yes | 200 SSE | yes |
| 5. Unsupported `tool_choice` | true | 200 SSE (`x-lunarwing-streaming: simulated`) | yes | 400 `tool_choice: ...` | no |
| 6. Valid control | true | 200 SSE (`x-lunarwing-streaming: simulated`) | yes | 200 SSE | yes |

Gateway error responses that were observed are HTTP 500 with
`error.type: "server_error"` and the message
`Provider tensorzero::function_name::lunarwing request failed: ResponseError: Response contained no message or tool call (empty)`.
In the 06:15 sweep this appeared for stream=true cases 1 and 2 after three
`Retrying after transient error provider=tensorzero::function_name::lunarwing`
warnings in the tenant daemon log; a repeat at `max_tokens: 400` returned 200 SSE
for both (twice). It is a provider-side empty completion, not a validation
result, and no SSE had started before it. The initial 24-token sweep hit the same
provider empty-response error on several gateway rows.

## Component attribution

| Observed response | Component | Evidence |
| --- | --- | --- |
| `x-lunarwing-streaming: simulated`, `object: chat.completion` / `chat.completion.chunk`, SSE from loopback `:10070` | LunarWing gateway `e3570c68` | response headers/body; listener pid owned by the tenant daemon |
| 500 `server_error` naming the provider, preceded by retry warnings | LunarWing gateway mapping a provider error after dispatch | tenant daemon log (`lunarwing.err`) retry warnings; latency ~13–14 s |
| 400 `{"error":{"message":"stop: ..."}}` / `{"error":{"message":"tool_choice: ..."}}`, no `type` field, `x-tensorzero-gateway-version: 2026.6.0` | TensorMoon `2026.6.0` itself, before inference | direct request to the upstream; 4–7 ms response |
| 200 JSON/SSE from the upstream endpoint | TensorMoon `2026.6.0` (forwarding to the model provider) | direct request; version header |

No response came from a LunarWing proxy because none is deployed.

## Discrepancies and disposition

1. **Stale deployed gateways.** On `e3570c68` (and the other pre-fix tenants)
   malformed `function.arguments` is accepted and forwarded (pre-fix source
   coerces it to `{}`), the mixed `stop` array is filtered to its string entries,
   a named `tool_choice` becomes `required`, and an unsupported `tool_choice` is
   ignored. This differs from the documented contract (HTTP 400
   `invalid_request_error`). **Owner:** tenant upgrade operator on this host.
   **Disposition:** upgrade the tenant to a build from `c3a465829` or later
   (v2.2.7.0 line), then repeat this matrix and expect gateway 400s before
   dispatch/SSE.
2. **TensorMoon accepts malformed assistant history (200)** and **rejects
   mixed `stop` and unknown `tool_choice` at 400 itself**. This is TensorMoon's
   own validation, not the gateway's; the deployed gateway never sends it those
   shapes because it coerces them first. No `ic/src` change follows from this
   observation; the gateway fix moves the rejection ahead of dispatch.
3. **TensorMoon revision unknown** (version `2026.6.0` only). **Owner:** the
   TensorMoon deployment host operator; leave its revision unknown until a
   manifest is readable.
4. **Proxy path untested (N/A).** No tenant here enables the per-tenant
   LunarWing proxy. If `--enable-proxy` is later enabled, repeat the matrix
   through `gateway → lunarwing-proxy → TensorMoon` and attribute rejections
   separately.
5. Stop-sequence forwarding from the gateway to Rig-backed providers inside the
   daemon is [#1320](https://git.lunarwing.org/lunarwing/lunarwing2/-/work_items/1320)'s
   scope; this record covers only the client-visible response.

Related: [#1319](https://git.lunarwing.org/lunarwing/lunarwing2/-/work_items/1319)
(the closed gateway scope), [#1315](https://git.lunarwing.org/lunarwing/lunarwing2/-/work_items/1315)
(the Responses deployment record template), and
[`GATEWAY_CHAT_API.md`](../guides/GATEWAY_CHAT_API.md#openai-compatible-chat-completions).
