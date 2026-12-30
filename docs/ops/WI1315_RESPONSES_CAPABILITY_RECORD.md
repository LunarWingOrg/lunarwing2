# WI#1315 — Responses API (`/v1/responses`) deployment capability record

Record contract for [work item #1315](https://git.lunarwing.org/lunarwing/lunarwing2/-/work_items/1315)
(INFO, TensorMoon compat lane, roadmap slot v2.3.6.0). Recorded 2026-12-30.

**This item changes no `ic/src` code.** It is a deployment-side observation
record. The feature ask to actually build Responses support is
[#1297](https://git.lunarwing.org/lunarwing/lunarwing2/-/work_items/1297);
implementation stays there.

## Why this exists

The stub-anchor prep-map does not register `/v1/responses`, so the advertised
"responses support" is a dead stub. That is a *source* fact and is verified
below. What it does **not** settle is what a given **deployment** exposes: a
proxy in front of the gateway may serve Responses on its own, or may normalize
unknown paths. This document defines how to record that separately, so a
proxy's capability is never mistaken for gateway support.

## Source-side route inventory (verified)

Verified at branch `rarity/kimi-wi1315-20261230-1800` @ `cf879f440`
(master `b963cb502`), 2026-12-30:

| Fact | Evidence |
| --- | --- |
| `responses_api.rs` is a 4-line module doc, no code | `ic/src/channels/web/responses_api.rs` |
| Its only tree-wide reference is the module declaration | `ic/src/channels/web/mod.rs:22` |
| The OpenAI-compat router registers exactly two routes | `ic/src/channels/web/server.rs:637-643` — `POST /v1/chat/completions`, `GET /v1/models` |
| There is no `/v1/responses` handler to register | no `v1/responses` match anywhere under `ic/src` |

Both registered OpenAI-compat routes sit behind `auth_middleware` (bearer) and
the 10 MB body limit. A `POST /v1/responses` reaches the router's 404 fallback.

## No deployment advertises Responses support

Crucible's review asked for the specific claim a deployment makes, if any.
A tree-wide sweep of the root `README.md`, `docs/ops/`, `docs/guides/`,
`docs/proposals/` and `ic/src` found **no user-facing claim of Responses
support on the gateway**:

- The only "Responses API" prose in operator-facing docs is
  `ic/src/setup/README.md:480`, which describes the **outbound** LunarWing Cloud
  Chat provider — a client-side mode, not a gateway route. It is not a gateway
  support claim.
- The remaining hits are archived port analyses under
  `docs/proposals/OLDPROJECT_PORT_ANALYSES/` and `docs/internal/history/`,
  which state the stub status rather than advertise support.

**If a deployment does advertise it, link that specific claim on #1315.**
Nothing found in-tree today.

## How to record a deployment

```bash
ic/scripts/lunarwing-responses-capability-probe.sh --url <base-url> --label direct-gateway
ic/scripts/lunarwing-responses-capability-probe.sh --url <base-url> --label proxy
```

Run it **once per target** and keep the two records apart. The probe is
read-only and GET-only: an axum router answers a known path with a different
method `405` and an unknown path with the `404` fallback, so GET discriminates
registration without dispatching a handler — no LLM call, no token spend, no
side effects on the tenant.

Supply the bearer token through `LW_PROBE_TOKEN` rather than `--token` (a
`--token` value is visible in `ps`). With a token, `gateway_version` records
the tested revision from `/api/gateway/status`; without one the field reads
`unavailable-no-token` and **the revision must be recorded by hand**, because
an unversioned record is not evidence.

### Record fields

| Field | Meaning |
| --- | --- |
| `probe_label` | Which surface this record is for — `direct-gateway` vs `proxy`. Attribution is the point of the record. |
| `target_url` | Sanitized base URL (userinfo and query stripped). |
| `tested_at` | UTC timestamp of the run. |
| `gateway_version` | Tested revision, from `/api/gateway/status` when a token was supplied. |
| `health_status` | `/api/health` — a public route, so this works without a token. |
| `models_get_status` | `GET /v1/models` — should be `200` on a healthy gateway with a token, `401` without. |
| `chat_completions_get_status` | `GET` on a POST-only route — `405` proves registration. |
| `responses_get_status` | `GET /v1/responses` — the route under test. |
| `control_get_status` | `GET /v1/__wi1315_absent_control__` — an obviously absent path. |
| `responses_route_state` | The verdict, derived from the two statuses above. |
| `responses_body_shape` | `empty` / `openai-error` / `other` — body bytes are never emitted. |
| `note` | Free-text attribution, e.g. "proxy offers Responses independently". |

### Reading `responses_route_state`

| Value | Meaning |
| --- | --- |
| `unregistered` | `/v1/responses` returned `404` while the absent-path control did not normalize it away. The documented dead-stub state. |
| `registered` | `2xx` on `/v1/responses` while the control path behaved differently — a real Responses surface on *this* target. Check `probe_label` before attributing it to the gateway. |
| `registered-method-mismatch` | `405` — the path exists but rejects GET. Treat as registered. |
| `auth-blocked-inconclusive` | `401`/`403`. Cannot prove a route exists: a proxy may enforce auth globally. Re-run with a token. |
| `inconclusive-proxy-normalized` | `/v1/responses` and the absent-path control answered identically with a non-404 status, so the target cannot distinguish the route from a nonexistent one. Only a `404` pair is trustworthy. |
| `unreachable` | The probe could not connect. Exit status `3`. |
| `other` | Anything else — read the raw statuses. |

The verdict is deliberately not a pass/fail on Responses being present:
`unregistered` **is** the expected documented state today. The probe's exit
status reports whether the probe ran, never whether Responses exists.

- `0` — probe completed, record emitted
- `1` — `--self-test` classifier check failed
- `2` — usage or safety refusal
- `3` — target unreachable

### Secret handling

The bearer token is read from `LW_PROBE_TOKEN` or `--token`, never printed and
never written to the record. Sending a token over plain `http` to a
non-loopback host is refused unless `--allow-insecure-token` is passed, so a
token cannot leak onto an untrusted hop by accident. Response bodies are
reduced to a shape token (`empty` / `openai-error` / `other`) so no operator-
or proxy-controlled bytes reach the record.

## What this record does not do

- It does not build Responses support — that is #1297.
- It does not change the router. No `/v1/responses` route is added.
- It does not treat a proxy's independent Responses surface as gateway support.
  A `registered` verdict on a `proxy`-labelled record is a statement about the
  proxy only.
