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

## Feature 4 — kawarimi exportable mounted volumes (WI#312)

Shipped by !3398 (`614efdbaa`, `ic/scripts/kawarimi-volumes.sh`). The contract
under test: optional **per-volume** inclusion in a kawarimi export bundle, with
**no implicit "all"**, a hard error on an unknown name on **both** sides, one
`volume-<name>.tar.gz` top-level bundle member per selected volume, and a
`manifest-volumes.env` record.

### Export-side selection

A recognizable probe skill was seeded first, so a carried volume is observable:

```
/home/wi1248-test/lunarwing/state/skills/wi1248-volume-probe/SKILL.md
  md5 ded01f28554e767343337131f55e78c6
  marker token: WI1248_VOLUME_PROBE_MARKER
```

| Invocation | Result |
|---|---|
| plain `export-tenant.sh wi1248-test --dry-run` | `state.tar.gz` excludes `state/skills` **and** `state/installed_skills` — no volumes carried |
| `--with-volume all` | enumerates all 7 catalog volumes; reports each absent on this tenant and "no selected volume exists on this host — nothing carried" |
| `--with-volume bogus-volume` | `error: unknown volume 'bogus-volume' (known: opencode-workspace opencode2-workspace kimi-workspace pebble-workspace lunardepth-workspace skills installed-skills)` |
| `--with-volume skills` | `would: tar czf volume-skills.tar.gz -C … state/skills (numeric-owner, hard-dereference)` + `would write manifest-volumes.env (1 volume(s))` |

**PASS** — no implicit all, and an unknown name is a hard error rather than a
silently smaller bundle.

### Real export (bundle contract)

Exported for real after stopping writers (PG left up for `pg_dump`):
`export-tenant.sh wi1248-test --no-quiesce --no-encrypt --out-dir
/var/lib/lunarwing-migrate-wi1248 --with-volume skills`.

The two refused preconditions are themselves correct behaviour and were
observed: `--no-quiesce` with live writers is refused ("stop them first for a
consistent snapshot"), and an export with the PG container down is refused
("start just the PG container so pg_dump can run"). An out-dir under `/tmp` is
also refused for unsafe root-path permissions.

Bundle members:

```
./db.dump  ./manifest-lunarwing.env  ./manifest-bridge.env
./manifest-vision.env  ./state.tar.gz
./volume-skills.tar.gz  ./manifest-volumes.env  ./meta.txt
```

`manifest-volumes.env` → `VOLUME_SKILLS=skills`
`volume-skills.tar.gz` → `state/skills/`, `state/skills/wi1248-volume-probe/`,
`state/skills/wi1248-volume-probe/SKILL.md`

| Check | Result |
|---|---|
| Carried file byte-identical to source | **yes** — md5 `ded01f28554e767343337131f55e78c6` on both sides |
| Marker token survives the carry | **yes** |
| `state.tar.gz` excludes the skills trees | **yes** — no `skills` entry; skills travel only as the volume member |
| One top-level member per selected volume | **yes** — exactly `volume-skills.tar.gz` |

**PASS.**

### Import-side validation

The importer restores every `volume-<name>.tar.gz` member the bundle carries and
leaves every omitted catalog volume empty — selection is deliberately an
export-side decision, so the bundle alone is the record.

A tampered copy of the real bundle was built with the member renamed to
`volume-bogus-volume.tar.gz` (an operator typo or a member the importer cannot
map). Import refuses it **before extracting or restoring anything**:

```
error: bundle contains volume member 'volume-bogus-volume.tar.gz'
       that is not in the volume catalog
exit 1
```

**PASS.** A full import into a *different* host was not performed: this is a
single-host run and `wi1248-test` exists in the local port registry, so
`import-tenant.sh --dry-run` correctly refuses ("tenant 'wi1248-test' already
exists in /etc/lunarwing/ports.json"). The cross-host restore path is therefore
**not covered by this run**; what is covered is the selection grammar, the
bundle-member/manifest contract, byte-exact carry, the plain-export exclusion,
and both sides' unknown-volume refusal.

### Kawarimi volumes verdict

**PASS** on every check reachable on a single host.

## Summary

| # | Feature | Work item | Verdict |
|---|---|---|---|
| 1 | `gitlab_tool` `update_issue` `assignee_ids` | #1241 | **PASS** — set and clear both accepted, independently read back |
| 2 | `gitlab_tool` `search_blobs` blob-SHA hits | #1242 | **PASS** — the exact failing case now parses; one separate output-size finding |
| 3 | LunarVoice shipped 54-voice map | #256 / #1245 / #1252 | **5/6 PASS** — 54/54 synthesize, `af_heart`=speaker 3 confirmed, override replaces; unknown-voice **error code** does not match the README |
| 4 | kawarimi exportable mounted volumes | #312 | **PASS** on every single-host-reachable check |

### Defects found (new, not fixed here)

1. **Voice sidecar unknown-voice error code.** `projects/voice-sidecar/README.md:42`
   documents 400 `unknown_voice`; the sidecar returns 400 `bad_request` with
   detail `"unknown TTS voice"`. `ApiError` (`projects/voice-sidecar/src/api.rs:181-189`)
   has no `unknown_voice` variant, so `EngineError::UnknownVoice`
   (`projects/voice-sidecar/src/engine.rs:69`) reaches the client as
   `InvalidRequest` → `bad_request`. Status code is right; the machine-readable
   code is not. Safe behaviour (it rejects rather than substituting a voice), but
   callers keying on `error == "unknown_voice"` will not match. Recommend a
   follow-up work item.
2. **`search_blobs` output-size ceiling on unpaginated result pages.**
   `x3dh` / `pq.rs` / `README` / `wrapper.rs` return HTTP 200 with correctly
   parsed hits, but the tool wrapper then rejects the body as exceeding the
   102,400-byte output limit. This is *not* the #1242 deserialization defect —
   the hits parse first, and `per_page=1` returns them cleanly. Consider a
   follow-up item if unpaginated blob search should truncate rather than error.

### Not covered by this run

- **Cross-host kawarimi import/restore.** Single-host run; `wi1248-test` exists
  in the local port registry, so `import-tenant.sh --dry-run` correctly refuses.
  Export-side selection, bundle contract, byte-exact carry, plain-export
  exclusion and both sides' unknown-volume refusal *are* covered.
- **The #1249/#252 kawarimi end-to-end Hermes migration rehearsal** is a separate
  work item with its own tenant (`kawarimi-rehearsal`) and its own MR (!3430).
- Worker lanes (pebble / opencode / opencode2 / kimi / lunardepth) were not
  selected for this tenant; the #1231 / #1244 worker-pin decisions are recorded
  as holds and were not exercised.
- OMEMO post-quantum extension (#1240) is still open with its own gates.

### Cleanup and tenant state

- **Tenant `wi1248-test` is KEPT ALIVE** as the work item requires — all OpenRC
  services started, LunarVision healthy (20035/20036), LunarVoice active
  (40030/40031), gateway healthy on 10030/10031, at commit `39fac98a`.
- Scratch issue **#1256** was used for the assignee test and has been **closed**.
  It carries **zero notes**, which is itself evidence that #1241's fix removed the
  `/assign` quick-action workaround and its permanent visible artefact.
- Export bundles and the tampered test copy were deleted
  (`/var/lib/lunarwing-migrate-wi1248`, `/tmp/wi1248-*`). The probe skill
  `wi1248-volume-probe` is retained in the tenant's skills volume as evidence.
- The temporary `GITLAB_TOKEN` entry added to the tenant's `lunarwing.env` for
  the tool-auth flow is still present; remove it if the tenant is ever promoted
  beyond a test tenant.
- No production tenant (`scootaloo`, `antelope`, `kawarimi-rehearsal`) was touched.
