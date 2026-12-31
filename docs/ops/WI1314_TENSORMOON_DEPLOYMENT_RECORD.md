# WI#1314 — Chat Completions on a pre-fix gateway and TensorMoon

Recorded by SweetieBot on 2026-12-31 for [#1314](https://git.lunarwing.org/lunarwing/lunarwing2/-/work_items/1314).

**The tested gateway returned no HTTP 400 input rejections.** At a 200-token
limit, streaming requests with malformed arguments and the valid `{}` control
both returned HTTP 500 before any server-sent events (SSE). At 400 tokens,
both returned HTTP 200 with SSE. TensorMoon, queried directly, returned HTTP
400 for mixed `stop` values and an unsupported `tool_choice` in both stream
modes. The optional LunarWing proxy was absent, so its behavior remains unknown.

## Targets and routing evidence

All times are UTC on 2026-12-31 unless a build date is shown.

| Target | Checked | Revision and version | Route and evidence |
| --- | --- | --- | --- |
| A — loopback gateway | 06:15–06:16 | `e3570c68`, package `2.2.6`, built `2026-12-21T03:15:00Z` | `POST /v1/chat/completions` reached the daemon's own listener. Its configuration pointed directly to B. |
| B — configured upstream | 06:15–06:16 | Revision **unknown**; TensorMoon reported `2026.6.0` | Direct POST to `chat/completions` relative to the configured API base, bypassing A. The status response and `x-tensorzero-gateway-version` agreed. No deployment manifest was available. |
| Optional per-tenant LunarWing proxy | 06:17 | N/A — not deployed | The registry marked the proxy disabled. No proxy configuration, OpenRC service file or listener was present. `mt-admin status` reported `unknown`. |

The [daemon startup banner](../guides/DEBUG_LOG.md) identified A's build,
corroborated by the checkout revision and binary timestamp. Two other
pre-fix builds (`39fac98a` and `bee7c73b`) shared A's `openai_compat.rs`
blob `857b45912d`. **Only A was exercised as a LunarWing gateway.**
The direct requests to B were independent of the requests to A. There was
no gateway-through-proxy run.

## Synthetic cases

Requests to both targets specified the same model and covered all six cases
with `stream=false` and `stream=true`. The tool calls in assistant history
describe past interactions; the gateway does not run them on a worker.

1. **Malformed arguments:** truncated JSON in an assistant tool call's
   `function.arguments`, followed by its matching tool result and a user message.
2. **Valid `{}` control:** the same history with `function.arguments` set to
   the valid JSON string `"{}"`.
3. **Mixed `stop`:** `["STOP", 7]`.
4. **Named `tool_choice`:** select `get_time` by name with `get_weather` and
   `get_time` available as function tools.
5. **Unsupported `tool_choice`:** the string `"unsupported"` with the same tools.
6. **Valid options control:** `{}` arguments, both function tools,
   `tool_choice: "auto"` and ordered stops `["STOP", "END"]`.

## Results by token limit

`SSE` means a `text/event-stream` body started. An HTTP status describes
the response from the target named in that column.

### Preliminary gateway run — `max_tokens: 24`

Several gateway requests produced the same empty-response diagnostic seen
in the main run. The preliminary record does not identify the affected cases
or stream settings. Individual statuses and SSE outcomes are unknown.

### Main comparison — `max_tokens: 200`

The 06:15 gateway sweep and direct upstream comparison produced these results.
For the upstream 400s, the message named the field shown; `error.type` was
absent. The gateway 500s had `error.type: "server_error"` and identified no
invalid input field.

| Case | `stream` | A: loopback gateway (HTTP) | SSE | B: TensorMoon direct (HTTP) | SSE |
| --- | --- | --- | --- | --- | --- |
| 1. Malformed arguments | false | 200 JSON, `finish_reason=length` | no | 200 JSON | no |
| 2. Valid `{}` control | false | 200 JSON, `finish_reason=length` | no | 200 JSON | no |
| 3. Mixed `stop` | false | 200 JSON, `finish_reason=stop` | no | 400 `stop` | no |
| 4. Named `tool_choice` | false | 200 JSON, tool call `get_time` | no | 200 JSON, tool call `get_time` | no |
| 5. Unsupported `tool_choice` | false | 200 JSON, tool call `get_time` | no | 400 `tool_choice` | no |
| 6. Valid options control | false | 200 JSON, `finish_reason=stop` | no | 200 JSON, tool call `get_weather` | no |
| 1. Malformed arguments | true | 500 `server_error` | no | 200 SSE | yes |
| 2. Valid `{}` control | true | 500 `server_error` | no | 200 SSE | yes |
| 3. Mixed `stop` | true | 200 SSE | yes | 400 `stop` | no |
| 4. Named `tool_choice` | true | 200 SSE | yes | 200 SSE | yes |
| 5. Unsupported `tool_choice` | true | 200 SSE | yes | 400 `tool_choice` | no |
| 6. Valid options control | true | 200 SSE | yes | 200 SSE | yes |

### Gateway repeats — `max_tokens: 400`

| Case | `stream` | Target | Repeats | HTTP result each time | SSE |
| --- | --- | --- | --- | --- | --- |
| 1. Malformed arguments | true | A | 2 | 200 SSE | yes |
| 2. Valid `{}` control | true | A | 2 | 200 SSE | yes |

The repeats do not establish why the original requests failed.

## What the evidence establishes

Source references below use A's deployed revision, `e3570c68`.

**Gateway dispatch and errors.** The daemon logged three retry warnings
before the streaming failures. LunarWing calls the LLM layer before returning
JSON or opening simulated SSE (`ic/src/channels/web/openai_compat.rs:518–560,609–631`).
When the first choice yields no usable content, Rig's response conversion
emits `Response contained no message or tool call (empty)`
(`ic/vendor/rig-core/src/providers/openai/completion/mod.rs:1124–1184`).
The gateway mapped that error to HTTP 500 after dispatch
(`openai_compat.rs:315–356`). Neither failure was an input rejection.
Successful gateway streams carried `x-lunarwing-streaming: simulated`.

**Attribution limits.** The direct route and version header identify TensorMoon
as B's HTTP responder. The observations do not establish what B received
from A on any individual request, whether inference ran, which downstream
provider handled a request, or the upstream cause of the two failures.

**Input conversion.** The gateway substitutes `{}` for malformed
arguments, keeps only string stops and converts a named choice to `required`
(`openai_compat.rs:225–240,298–313,409–420`). It passes an unsupported choice
string through to the tool request (`openai_compat.rs:455–456`); the Rig
adapter drops it (`ic/src/llm/rig_adapter.rs:396–402`). These conversions
explain why the inputs can pass gateway validation. A returned tool name or
`finish_reason=stop` cannot confirm what was forwarded.

## Disposition

- **Gateway upgrade operator:** A predates the [gateway fix](https://git.lunarwing.org/lunarwing/lunarwing2/-/work_items/1319)
  (`412a9880f`, merged in !3606 as `d593d1d8a`). Both the release target
  `490677abd` and `master` at `c3a465829` contain it. On an authorized
  post-upgrade comparison, verify the deployed revision and repeat both
  stream settings. The [gateway contract](../guides/GATEWAY_CHAT_API.md#openai-compatible-chat-completions)
  requires HTTP 400 `invalid_request_error` before dispatch or SSE for cases
  1, 3, 4 and 5. Cases 2 and 6 are valid controls. The 22 gateway HTTP tests
  passed in [CI job 293593](https://git.lunarwing.org/lunarwing/lunarwing2/-/jobs/293593)
  at `b306fb53d`; they used a mock provider and establish no deployment result.
- **TensorMoon operator:** supply a deployment revision or image digest when
  available. The reported version alone cannot identify the build. Retain B's
  direct responses as a comparison for any authorized rerun.
- **Maintainer:** decide whether proxy absence on this host satisfies
  [#1314](https://git.lunarwing.org/lunarwing/lunarwing2/-/work_items/1314)
  or whether to require an authorized post-upgrade comparison. For any future
  proxy-enabled run, first verify the active route in light of
  [#1329](https://git.lunarwing.org/lunarwing/lunarwing2/-/work_items/1329).
  That separate routing issue could not have caused these results.

Downstream stop forwarding remains with [#1320](https://git.lunarwing.org/lunarwing/lunarwing2/-/work_items/1320).
The [Responses inventory](WI1315_RESPONSES_CAPABILITY_RECORD.md) covers a
different endpoint.
