# WI#1252 — LunarVoice live 54-voice synthesis and selection checks

Live evidence for the shipped `kokoro-multi-lang-v1_0` 54-voice map (!3407,
`e08ccdd1c`) on a running sidecar. Supersedes the partial evidence from #1248
(`e68a221bd`) with decoded-audio verdicts, audio-level speaker identity, and the
corrected unknown-name result.

## Environment

| Field | Value |
|---|---|
| Host | `lunarwing2` dev/test machine (single-node, rootless podman 6.1.4) |
| Tenant | `wi1248-test` (kept alive after the run) |
| Container | `lunarwing-voice-wi1248-test` |
| Ports | `127.0.0.1:40030` (API) / `127.0.0.1:40031` (health) |
| Sidecar image | `localhost/lunarwing/voice-service:latest` = `f32af2db587e…` |
| Sidecar source | branch `sweetiebot/kimi-wi1252-20261220-1805`, `f39835eeb` (built from this branch) |
| Model path | `/var/lib/lunarwing/voice-models/kokoro-multi-lang-v1_0` (mounted `/models`), shared verified store |
| `/health` | `{"status":"ok","models_loaded":["stt","vad","tts"]}` |
| `/ready` | `ready:true`, `stt_engine=parakeet-tdt-0.6b-v3-int8`, `tts_engine=kokoro`, `vad_engine=silero-v5` |
| Endpoint | `POST /v1/voice/synthesize` |
| Phrase | `LunarWing voice check.` |
| Harness | `projects/voice-sidecar/scripts/live-voice-check.py` |

## Verdict: 5 of 5 numbered checks PASS

The #1248 report counted "5 of 6" because it split the default-voice check into
two (echoed name, and speaker-3 identity). #1252 lists **five** checks, and the
speaker-identity question is the audio-level evidence inside check 2. No check
is dropped; every claim from #1248 is preserved and re-measured here.

## What changed in evidence quality vs #1248

#1248 judged audio by **payload byte length** only. Crucible correctly noted
that close byte lengths neither identify a speaker nor demonstrate playback.
This run:

1. **Decodes every response.** Base64 is decoded in-process and the WAV is
   structurally validated: `RIFF`/`WAVE` magic, mono, 16-bit, positive sample
   rate, declared `data` length equal to the actual payload, and non-silent PCM
   (non-zero sample count and peak amplitude recorded per name).
2. **Identifies speakers by audio content.** Kokoro synthesis is stochastic —
   two `af_heart` requests are *not* byte-identical (raw PCM correlation
   0.87–0.94). The checker computes the mean absolute amplitude in each 20 ms
   frame and correlates the resulting envelopes. In this run the same voice
   scored ≥ 0.9997 and different voices scored 0.48–0.60.
3. **Distinguishes source-verified mapping from live audio.** The map is
   verified in source (`config.rs` unit tests, 32 lib tests pass); the audio
   checks below are separate live observations.

## Check 1 — all 54 shipped names synthesize with playable audio

**54/54 PASS.** Every name returned HTTP 200, an echoed `voice` equal to the
requested name, and a decodable non-silent WAV. Durations 1213–1927 ms; payloads
58,270–92,566 bytes. Every row below was decoded, not merely length-checked.

| id | requested | echoed | status | dur ms | rate | ch/bits | bytes | nonzero samples | peak | verdict |
|---|---|---|---|---|---|---|---|---|---|---|
| 0 | `af_alloy` | `af_alloy` | 200 | 1818 | 24000 | 1/16 | 87352 | 42250 | 17605 | PASS |
| 1 | `af_aoede` | `af_aoede` | 200 | 1265 | 24000 | 1/16 | 60806 | 29159 | 16503 | PASS |
| 2 | `af_bella` | `af_bella` | 200 | 1292 | 24000 | 1/16 | 62074 | 28792 | 12769 | PASS |
| 3 | `af_heart` | `af_heart` | 200 | 1309 | 24000 | 1/16 | 62894 | 29768 | 11785 | PASS |
| 4 | `af_jessica` | `af_jessica` | 200 | 1536 | 24000 | 1/16 | 73788 | 35617 | 14233 | PASS |
| 5 | `af_kore` | `af_kore` | 200 | 1242 | 24000 | 1/16 | 59688 | 28690 | 14874 | PASS |
| 6 | `af_nicole` | `af_nicole` | 200 | 1801 | 24000 | 1/16 | 86520 | 41585 | 17116 | PASS |
| 7 | `af_nova` | `af_nova` | 200 | 1731 | 24000 | 1/16 | 83150 | 40193 | 6243 | PASS |
| 8 | `af_river` | `af_river` | 200 | 1508 | 24000 | 1/16 | 72458 | 35062 | 14385 | PASS |
| 9 | `af_sarah` | `af_sarah` | 200 | 1361 | 24000 | 1/16 | 65400 | 30280 | 19603 | PASS |
| 10 | `af_sky` | `af_sky` | 200 | 1500 | 24000 | 1/16 | 72060 | 34091 | 12021 | PASS |
| 11 | `am_adam` | `am_adam` | 200 | 1406 | 24000 | 1/16 | 67578 | 32236 | 24217 | PASS |
| 12 | `am_echo` | `am_echo` | 200 | 1757 | 24000 | 1/16 | 84390 | 40837 | 14105 | PASS |
| 13 | `am_eric` | `am_eric` | 200 | 1410 | 24000 | 1/16 | 67724 | 32619 | 10034 | PASS |
| 14 | `am_fenrir` | `am_fenrir` | 200 | 1267 | 24000 | 1/16 | 60860 | 29067 | 24421 | PASS |
| 15 | `am_liam` | `am_liam` | 200 | 1556 | 24000 | 1/16 | 74746 | 36200 | 14912 | PASS |
| 16 | `am_michael` | `am_michael` | 200 | 1507 | 24000 | 1/16 | 72380 | 34083 | 8733 | PASS |
| 17 | `am_onyx` | `am_onyx` | 200 | 1690 | 24000 | 1/16 | 81200 | 39350 | 11737 | PASS |
| 18 | `am_puck` | `am_puck` | 200 | 1213 | 24000 | 1/16 | 58270 | 28003 | 19720 | PASS |
| 19 | `am_santa` | `am_santa` | 200 | 1514 | 24000 | 1/16 | 72756 | 35304 | 17835 | PASS |
| 20 | `bf_alice` | `bf_alice` | 200 | 1840 | 24000 | 1/16 | 88380 | 42975 | 16543 | PASS |
| 21 | `bf_emma` | `bf_emma` | 200 | 1530 | 24000 | 1/16 | 73494 | 35446 | 14760 | PASS |
| 22 | `bf_isabella` | `bf_isabella` | 200 | 1579 | 24000 | 1/16 | 75854 | 36705 | 19796 | PASS |
| 23 | `bf_lily` | `bf_lily` | 200 | 1849 | 24000 | 1/16 | 88836 | 43149 | 13402 | PASS |
| 24 | `bm_daniel` | `bm_daniel` | 200 | 1679 | 24000 | 1/16 | 80660 | 39047 | 14031 | PASS |
| 25 | `bm_fable` | `bm_fable` | 200 | 1927 | 24000 | 1/16 | 92566 | 45077 | 12229 | PASS |
| 26 | `bm_george` | `bm_george` | 200 | 1774 | 24000 | 1/16 | 85234 | 41266 | 10814 | PASS |
| 27 | `bm_lewis` | `bm_lewis` | 200 | 1648 | 24000 | 1/16 | 79184 | 36617 | 15363 | PASS |
| 28 | `ef_dora` | `ef_dora` | 200 | 1450 | 24000 | 1/16 | 69644 | 27121 | 10547 | PASS |
| 29 | `em_alex` | `em_alex` | 200 | 1525 | 24000 | 1/16 | 73244 | 28898 | 11915 | PASS |
| 30 | `ff_siwis` | `ff_siwis` | 200 | 1475 | 24000 | 1/16 | 70850 | 33469 | 16139 | PASS |
| 31 | `hf_alpha` | `hf_alpha` | 200 | 1705 | 24000 | 1/16 | 81896 | 38070 | 23384 | PASS |
| 32 | `hf_beta` | `hf_beta` | 200 | 1566 | 24000 | 1/16 | 75212 | 33912 | 22710 | PASS |
| 33 | `hm_omega` | `hm_omega` | 200 | 1721 | 24000 | 1/16 | 82656 | 38462 | 25930 | PASS |
| 34 | `hm_psi` | `hm_psi` | 200 | 1660 | 24000 | 1/16 | 79770 | 37191 | 21166 | PASS |
| 35 | `if_sara` | `if_sara` | 200 | 1393 | 24000 | 1/16 | 66942 | 32340 | 23819 | PASS |
| 36 | `im_nicola` | `im_nicola` | 200 | 1432 | 24000 | 1/16 | 68824 | 33236 | 16723 | PASS |
| 37 | `jf_alpha` | `jf_alpha` | 200 | 1467 | 24000 | 1/16 | 70500 | 33698 | 11777 | PASS |
| 38 | `jf_gongitsune` | `jf_gongitsune` | 200 | 1617 | 24000 | 1/16 | 77686 | 36556 | 10863 | PASS |
| 39 | `jf_nezumi` | `jf_nezumi` | 200 | 1466 | 24000 | 1/16 | 70424 | 32823 | 11933 | PASS |
| 40 | `jf_tebukuro` | `jf_tebukuro` | 200 | 1344 | 24000 | 1/16 | 64564 | 30453 | 12991 | PASS |
| 41 | `jm_kumo` | `jm_kumo` | 200 | 1482 | 24000 | 1/16 | 71184 | 33853 | 18320 | PASS |
| 42 | `pf_dora` | `pf_dora` | 200 | 1550 | 24000 | 1/16 | 74444 | 29483 | 10074 | PASS |
| 43 | `pm_alex` | `pm_alex` | 200 | 1625 | 24000 | 1/16 | 78044 | 30923 | 12003 | PASS |
| 44 | `pm_santa` | `pm_santa` | 200 | 1500 | 24000 | 1/16 | 72060 | 31516 | 11744 | PASS |
| 45 | `zf_xiaobei` | `zf_xiaobei` | 200 | 1704 | 24000 | 1/16 | 81862 | 38825 | 11380 | PASS |
| 46 | `zf_xiaoni` | `zf_xiaoni` | 200 | 1559 | 24000 | 1/16 | 74894 | 32621 | 15059 | PASS |
| 47 | `zf_xiaoxiao` | `zf_xiaoxiao` | 200 | 1483 | 24000 | 1/16 | 71254 | 33068 | 16284 | PASS |
| 48 | `zf_xiaoyi` | `zf_xiaoyi` | 200 | 1421 | 24000 | 1/16 | 68270 | 30995 | 10618 | PASS |
| 49 | `zm_yunjian` | `zm_yunjian` | 200 | 1504 | 24000 | 1/16 | 72280 | 33040 | 15553 | PASS |
| 50 | `zm_yunxi` | `zm_yunxi` | 200 | 1382 | 24000 | 1/16 | 66410 | 30861 | 18441 | PASS |
| 51 | `zm_yunxia` | `zm_yunxia` | 200 | 1454 | 24000 | 1/16 | 69876 | 32761 | 10826 | PASS |
| 52 | `zm_yunyang` | `zm_yunyang` | 200 | 1435 | 24000 | 1/16 | 68948 | 32148 | 15535 | PASS |
| 53 | `em_santa` | `em_santa` | 200 | 1429 | 24000 | 1/16 | 68682 | 29886 | 12193 | PASS |

Representative sample: an `af_heart` response was decoded to disk and
independently verified with `ffprobe` (`pcm_s16le`, 24000 Hz, mono, 16-bit,
1.309542 s) and a full `ffmpeg -i … -f null -` decode pass (no errors).

## Check 2 — omitted and empty `voice` use `af_heart`, and `af_heart` is speaker 3

| Case | Status | Echoed `voice` | Decoded audio |
|---|---|---|---|
| `voice` omitted | 200 | `af_heart` | 62,778 B, playable |
| `voice: ""` | 200 | `af_heart` | 62,898 B, playable |

**PASS.** Both resolve to `af_heart` (the configured
`VOICE_TTS_DEFAULT_VOICE`). In the original [misc.json](wi1252/misc.json),
`case` distinguishes the two requests; the checker recorded `requested` as
`"<omitted>"` for both. New runs preserve the empty string.

### Audio-level speaker identity (`--mode speaker`, threshold 0.99)

| Pair | Envelope correlation |
|---|---|
| `af_heart_vs_af_heart_repeat` | 0.9999 |
| `af_heart_vs_id_3` | 0.9999 |
| `af_heart_vs_id_0` | 0.597 |
| `af_alloy_vs_id_0` | 0.9997 |
| `af_alloy_vs_id_2` | 0.479 |
| `af_bella_vs_id_2` | 0.9999 |
| `em_santa_vs_id_53` | 0.9997 |

`af_heart` matches raw speaker **3** (0.9999) and is nowhere near speaker 0
(0.597); `af_alloy` matches speaker **0** (0.9997) and not speaker 2 (0.479);
`af_bella` matches 2 and `em_santa` matches 53. A same-voice repeat scores
0.9999, confirming the threshold separates same from different voices. The
historical `"af_heart": 0` map would have selected `af_alloy`; the shipped map
is correct. **PASS.**

## Check 3 — unknown name returns HTTP 400 `unknown_voice`

Against the corrected build:

```
POST {"text":"LunarWing voice check.","voice":"no_such_voice_xyz"}
→ HTTP 400  {"error":"unknown_voice","detail":"unknown TTS voice"}
```

**PASS (previously FAIL).** #1248 measured `error: "bad_request"`, which is
filed as #1258. This run fixes the sidecar so the documented code is returned,
adds route-level regressions, and re-measures live.

Fix: `projects/voice-sidecar/src/api.rs` gained a dedicated
`ApiError::UnknownVoice` variant mapped from `EngineError::UnknownVoice`, keeping
HTTP 400 while exposing the machine-readable code. Ordinary validation errors
(oversized text, out-of-range `speed`, undecodable audio) stay on `bad_request`.
An unknown name is still rejected, never silently substituted.

Regressions added (`src/api.rs` tests, 32 lib tests pass, clippy clean, fmt
clean): unknown name → `unknown_voice`; override-omitted built-in →
`unknown_voice`; HTTP status stays 400; valid named and numeric voices still
resolve; omitted/empty still use the default; a validation error stays
`bad_request`. Numeric speaker-ID behaviour and the gateway's separate generic
error boundary (`ic/src/channels/web/voice.rs`) are unchanged — the gateway does
not forward this code.

## Check 4 — `VOICE_TTS_VOICES_JSON` override replaces the default map

A temporary override `{"af_heart":3,"af_bella":2}` was applied to the tenant
`voice.env` and the sidecar recreated via `mt-admin activate-voice`:

| Request | Override relation | Status | Echoed | dur ms | Verdict |
|---|---|---|---|---|---|
| `af_heart` | in override | 200 | af_heart | 1309 | PASS |
| `af_bella` | in override | 200 | af_bella | 1292 | PASS |
| `af_alloy` | built-in, omitted | 400 | — | — | PASS (rejected, unknown_voice) |
| `em_santa` | built-in, omitted | 400 | — | — | PASS (rejected, unknown_voice) |
| `no_such_voice_xyz` | unknown name | 400 | — | — | PASS (rejected, unknown_voice) |

**PASS.** Names in the override work; built-in names omitted from it are
rejected wholesale (not merged); the default voice still resolves; an unknown
name is rejected with `unknown_voice`.

### Restoration

The original `voice.env` was restored byte-identically and verified by
SHA-256 (`97232a7808ab714b8a88cbaa53590d01993eb681aa57e39946932b66dcdccda5`,
mode 600, tenant-owned), `VOICE_TTS_VOICES_JSON` is absent again, the auth token
is unchanged, and post-restore requests for `af_heart`, `af_alloy`, `af_bella`
and `em_santa` all return 200 with the correct echoed voice while an unknown
name still returns 400 `unknown_voice`.

## Check 5 — host, build, model and evidence

Recorded above. Harness:
`projects/voice-sidecar/scripts/live-voice-check.py` (modes `names`, `misc`,
`speaker`). Per-name raw results are reproducible by rerunning it against a
tenant.

## Reproduction

```bash
python3 projects/voice-sidecar/scripts/live-voice-check.py \
  --base-url http://127.0.0.1:40030 --token-file <tenant token file> \
  --voices-json <names json> --out results.json --mode all
```

The token is read from a file so it never appears in argv or the artifact.
`--mode all` runs `names` and `misc`, reports each group's pass count and
exits with status 1 if any case fails. `misc` expects playable HTTP 200 audio
echoing `af_heart` for both default requests and HTTP 400 `unknown_voice`
for the unknown name. Run `--mode speaker` separately for the audio comparisons.

## Scope note

#1252's five checks are all satisfied. The unknown-name defect (#1258) was
fixed as part of obtaining live evidence for check 3, because the check could
not pass without it.
