# WI#1315 — Responses API (`/v1/responses`) deployment capability record

**The gateway at `cf879f440` has no `POST /v1/responses` route.** A proxy can
provide Responses independently. [#1315](https://git.lunarwing.org/lunarwing/lunarwing2/-/work_items/1315)
tracks that distinction for TensorMoon deployments. Gateway implementation
belongs to [#1297](https://git.lunarwing.org/lunarwing/lunarwing2/-/work_items/1297).

## Verified gateway routes

On 2026-12-30 the following files were identical at `cf879f440` and on
`master` at `b963cb502`:

| Source | Finding |
| --- | --- |
| [`responses_api.rs:1–4`](https://git.lunarwing.org/lunarwing/lunarwing2/-/blob/cf879f440cbc7482fb0426f3bc589ab94a7d00b5/ic/src/channels/web/responses_api.rs#L1-4) | Four lines of module documentation. There is no handler. |
| [`mod.rs:22`](https://git.lunarwing.org/lunarwing/lunarwing2/-/blob/cf879f440cbc7482fb0426f3bc589ab94a7d00b5/ic/src/channels/web/mod.rs#L22) | `pub mod responses_api;` declares the module. |
| [`server.rs:637–646`](https://git.lunarwing.org/lunarwing/lunarwing2/-/blob/cf879f440cbc7482fb0426f3bc589ab94a7d00b5/ic/src/channels/web/server.rs#L637-646) | The OpenAI-compatible router registers only `POST /v1/chat/completions` and `GET /v1/models`, both behind bearer authentication. |

The gateway applies a 10 MiB body limit (`server.rs:96,723`). No path in
`ic/src/` registers `/v1/responses`. This inventory covers source code only.

## No gateway support claim found in the reviewed sources

At `cf879f440`, the root `README.md`, `docs/ops/`, `docs/guides/`,
`docs/proposals/` and `ic/src/` contained no user-facing claim that the gateway
serves Responses. The [setup guide](../../ic/src/setup/README.md) describes
LunarWing Cloud Chat **calling** an upstream Responses API. A deployment may
make its own claim; link the specific advertisement on #1315 if you find one.

## Manual deployment record

Copy this table into #1315 for each deployment. Use existing deployment records,
active routing configuration and prior test results. No live requests or
credentials are needed. Use non-sensitive target names and omit headers, tokens,
request and response bodies, and raw logs.

| Field | Direct gateway | Proxy |
| --- | --- | --- |
| Target name | — | — |
| Checked at (UTC) | — | — |
| Deployed revision (commit or image digest) | unknown | unknown |
| Source of revision | — | — |
| Package version, if known | — | — |
| Advertised support (link to claim) | — | — |
| `POST /v1/responses` support | unknown | unknown |
| Evidence for this revision (link or redacted summary) | — | — |
| Proxy provides Responses independently of the gateway? | N/A | unknown |
| Routing evidence (rule or configuration revision) | N/A | — |

**Identify each build separately.** Read the running daemon's
[startup banner](../guides/DEBUG_LOG.md) for the gateway commit. Use the
proxy's own deployment manifest for its revision. The `version` field in
`/api/gateway/status` is the gateway's `CARGO_PKG_VERSION` (`server.rs:3437`).
Different builds can share that version, and a proxy can forward it unchanged.
Leave the result `unknown` if you cannot identify the deployed revision.

**Classify each target separately.**

- `supported`: an existing functional test verified a Responses POST on that
  target and revision.
- `absent`: the deployed code and active routing configuration establish that
  the target has no Responses route.
- `unknown`: evidence is missing, incomplete or conflicting.

**Attribute proxy behavior.** Record `yes` if the routing evidence shows the
proxy serves Responses itself or through a different backend, `no` if it only
forwards to the gateway, and `unknown` if attribution is unclear. Mark a
missing proxy `N/A`. A successful request through a proxy alone cannot identify
the serving component.

GET statuses describe routing only. Even a pair of `404` responses can reflect
a proxy's fallback. A `405` or `2xx` on GET cannot confirm a working POST API.
Keep partial comparisons, timeouts, authorization failures and upstream errors
inconclusive. Avoid extra requests for this record: `GET /v1/models` can
contact the provider and renew a session, and `GET /api/gateway/status` can
run channel health checks.
