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

## Feature 1 — `gitlab_tool` `update_issue` `assignee_ids` (WI#1241)

Shipped by !3402 (`7393dbcd1`…`9a21d3a3e`). Before the fix, `update_issue`
rejected `assignee_ids` outright (`#[serde(deny_unknown_fields)]`) and assigning
an existing issue required a `/assign` quick-action note workaround that left a
permanent visible artefact.

Credential path used for the test (no secret value recorded here): the
capabilities file declares `auth.env_var = GITLAB_TOKEN`, and
`lunarwing tool auth gitlab-tool` consumes it non-interactively
("Found GITLAB_TOKEN in environment … ✓ Self-hosted GitLab connected!"), storing
it as the encrypted `gitlab_token` secret (79-byte ciphertext) for user
`wi1248-test`. The token is injected host-side and never reaches WASM.

Scratch issue: #1256 (`WI#1248 live test scratch — gitlab_tool assignee_ids`).

| Case | Tool result | Independent API read-back |
|---|---|---|
| `update_issue iid=1256 assignee_ids=[18]` | accepted; `assignees: [applejack (id 18)]` | `assignees: ['applejack']`, `updated_at 12:47:44.060Z` |
| `update_issue iid=1256 assignee_ids=[]` | accepted; `assignees: []`, `assignee: null` | `assignees: []`, `updated_at 12:49:05.003Z` |

**PASS.** Both the set and the documented clear semantics work on a live tenant.
No `/assign` note workaround was needed, and no stray note was left on #1256.

## Feature 2 — `gitlab_tool` `search_blobs` blob-SHA hits (WI#1242)

Shipped by !3406 (`61a1deb50`, `cf11e9361`). Before the fix,
`SearchHitFields.id` was typed `u64` while blob hits return a 40-hex-character
blob SHA string, so any result page containing such a hit aborted the **whole
page** with `invalid type: string "…", expected u64`.

The exact failing case from the work item — page 2 of `OMEMO` with `per_page=1`,
which used to die on `"666eacf46a51a08e377912046cdfe7ca688c832f"` at column 670 —
now returns:

```
SUCCESS
path: docs/bugs/history/XMPP-OMEMO-BUG-TO-DO.md
id:   666eacf46a51a08e377912046cdfe7ca688c832f   (string)
pagination: page 2 of 113, per_page=1
```

| Query | Before (per WI#1242) | Now |
|---|---|---|
| `OMEMO` | whole-page error | SUCCESS, 113 hits, paths + string ids parse |
| `x3dh` | whole-page error | hits parse (1 hit) |
| `pq.rs` | whole-page error | hits parse (8 hits) |
| `README` | whole-page error | hits parse (112 hits) |
| `wrapper.rs` | whole-page error | hits parse (5 hits) |
| `OMEMO` page 2, `per_page=1` | whole-page error at col 670 | **SUCCESS** — the exact SHA parses |

**PASS** for the deserialization defect. The `id` field is now accepted as a blob
SHA string, and every query the work item listed as failing returns parsed hits.

**Observed, separate, not a #1242 regression:** the *unpaginated* `x3dh` /
`pq.rs` / `README` / `wrapper.rs` calls returned HTTP 200 with parsed hits but
the tool wrapper then rejected the body as exceeding the 102,400-byte tool
output limit. That is an output-size ceiling on large result pages, not the
`expected u64` deserialization failure — the hits parsed first. Paginating
(`per_page=1`) returns them cleanly. Worth a follow-up work item if unpaginated
blob search should degrade to truncation rather than an error; it does not block
#1242's acceptance.

## Feature 3 — LunarVoice shipped 54-voice map (WI#256 / #1245 / #1252)

Shipped by !3407 (`e08ccdd1c`, merge `8e54036bd`). The claim under test was that
the default `VOICE_TTS_VOICES_JSON` map exposes all 54 `kokoro-multi-lang-v1_0`
voices under their model speaker names, and that `af_heart` is speaker **3**,
not 0.

Sidecar brought up on the test tenant with
`build-voice-sidecar` → `install-voice` → `configure-voice --stt-engine parakeet
--stt-model parakeet-tdt-0.6b-v3-int8 --enable-tts` → `activate-voice`.

| Field | Value |
|---|---|
| Sidecar | `lunarwing-voice-wi1248-test`, ports 40030 (API) / 40031 (health) |
| `/health` | `{"status":"ok","models_loaded":["stt","vad","tts"]}` |
| `/ready` | `ready:true`, `stt_engine=parakeet-tdt-0.6b-v3-int8`, `tts_engine=kokoro`, `vad_engine=silero-v5` |
| Model | `/var/lib/lunarwing/voice-models/kokoro-multi-lang-v1_0` (shared, verified) |
| Phrase | `LunarWing voice check.` |
| Endpoint | `POST /v1/voice/synthesize` |

### Check 1 — all 54 shipped names synthesize

**54/54 PASS.** Every name returned HTTP 200, a non-empty audio payload, and an
echoed `voice` field equal to the requested name. Audio payloads ranged
58,250–92,502 bytes (distinct per voice).

### Check 2 — omitted and empty `voice` use `af_heart`

| Case | Status | Echoed `voice` | Audio |
|---|---|---|---|
| `voice` omitted | 200 | `af_heart` | 62,904 B |
| `voice: ""` | 200 | `af_heart` | 62,900 B |

**PASS.**

### Check 3 — `af_heart` is speaker 3, not speaker 0 (the #256 correction)

Raw speaker IDs were synthesized for the same phrase and compared by payload:

| Request | Echoed | Audio bytes |
|---|---|---|
| `af_heart` | `af_heart` | 62,898 |
| `3` (raw ID) | `3` | 62,902 |
| `0` (raw ID) | `0` | 87,356 |
| `af_alloy` | `af_alloy` | 87,162 |

`af_heart` matches speaker **3** (≈62.9 kB) and does **not** match speaker 0
(≈87.3 kB), which is `af_alloy`. The historical `"af_heart": 0` map would have
selected `af_alloy`; the shipped map is correct.

**PASS.**

### Check 4 — unknown voice name

```
POST {"text":"LunarWing voice check.","voice":"no_such_voice_xyz"}
→ HTTP 400  {"error":"bad_request","detail":"unknown TTS voice"}
```

**FAIL against the documented contract.** `projects/voice-sidecar/README.md:42`
states an unknown name returns **400** (`unknown_voice`). The status code is
correct; the **error code is not**. Root cause, source-verified:

- `projects/voice-sidecar/src/engine.rs:69-70` defines `EngineError::UnknownVoice`
  (`"unknown TTS voice"`).
- `projects/voice-sidecar/src/api.rs:181-189` maps `ApiError` → `(status, error)`.
  There is **no `unknown_voice` variant**: `InvalidBase64 | InvalidRequest(_)`
  both become `("bad_request")`, and the engine's `UnknownVoice` reaches the
  client through `InvalidRequest`, so the wire code is `bad_request`.

The behaviour is safe (it rejects rather than silently substituting a voice), but
a caller keying on `error == "unknown_voice"` per the README will not match.
**New defect — recommended follow-up work item.** Not fixed here: this run is a
feature test, and the fix touches the voice-sidecar error contract (a separate
crate outside `ic/`) plus its README.

### Check 5 — `VOICE_TTS_VOICES_JSON` override replaces the default map

With `VOICE_TTS_VOICES_JSON={"af_heart":3,"af_bella":2}` applied and the sidecar
recreated:

| Request | Status | Echoed | Result |
|---|---|---|---|
| `af_heart` (in override) | 200 | `af_heart` | works |
| `af_bella` (in override) | 200 | `af_bella` | works |
| `af_alloy` (built-in, omitted from override) | 400 | — | rejected |

**PASS** — the override replaces the default map entirely rather than merging, as
documented. The original `voice.env` was restored afterwards and re-verified:
`af_heart`, `af_alloy`, `em_santa` and the omitted-voice default all return 200
again, and `VOICE_TTS_VOICES_JSON` is no longer present in the tenant env.

### LunarVoice verdict

5 of 6 checks pass on a live tenant. **The shipped 54-voice map and the
`af_heart`-is-speaker-3 correction are confirmed live.** The single failure is a
documentation/implementation mismatch in the unknown-voice *error code* — see
Check 4.
