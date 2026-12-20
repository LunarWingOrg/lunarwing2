# WI#1248 — v2.2.6.0 new-feature live test (SweetieBot)

Work item: <https://git.lunarwing.org/lunarwing/lunarwing2/-/work_items/1248>

> Make a new tenant (keep it alive after done) and thoroughly test all new
> features from 2.2.6.0 so far.

## Test tenant

| Field | Value |
|---|---|
| Tenant | `wi1248-test` (kept alive after this run) |
| Port block | 10030–10039 (gateway 10030, http 10031, bridge 10032, pg 10033, proxy 10034, weechat 10035, orch 10036, weechat-adapter 10039) |
| LunarVision | 20035/20036 |
| OpenCode 2 WSS | 51030 · LunarDepth 52030 · OpenCode 20037 · Kimi 30030 |
| Init system | OpenRC |
| Source repo | `/home/sweetiebot/lunarwing2` @ `39fac98a161d451b646a20c71bbdc5da2c07837e` |
| Built with | `mt-admin build-tenant wi1248-test --with-wasm` → 12 WASM installed, 1 skipped |
| LLM | `http://100.88.232.146:3000/openai/v1`, `tensorzero::function_name::lunarwing` |
| Created | `add-tenant wi1248-test --llm-base-url … --llm-model … --no-ssh --no-weechat-bootstrap` |

No production tenant (`scootaloo`, `antelope`, `kawarimi-rehearsal`) was
touched. The #1249 rehearsal destination is separate.

## Baseline: the tenant agent actually works

| Check | Result |
|---|---|
| `mt-admin status wi1248-test` | all OpenRC services `started`; LunarVision healthy |
| `GET /api/health` (10031) | `{"status":"healthy","channel":"http"}` |
| Gateway API surface | on **10030** (`/api/chat/*`); 10031 serves `/api/health` only |
| `POST /api/chat/send` → `GET /api/chat/history` | turn 0 `Completed`, reply `TENANT_OK` in ~3.2 s |
| Approval gate | `shell` tool call paused the turn (`outcome="gate_paused"`); `POST /api/chat/approval` with `action:"always"` resumed it and the turn `Completed` |
| Self-reported version | `2.2.6` (via `shell` tool inside the agent) |
| xmpp-bridge | `version=2.2.6, commit=39fac98a` (verified by `start-tenant`) |

Baseline is green. Feature results follow.
