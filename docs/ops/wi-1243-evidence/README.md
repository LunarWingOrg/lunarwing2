# WI#1243 — v2.2.6.0 feature tests on `ajtest` (2026-12-20)

**Partial result.** The gateway was healthy and six services were running
after restart. The status check also exposed two worker configuration warnings
tracked in [#1257](https://git.lunarwing.org/lunarwing/lunarwing2/-/work_items/1257).
Chat failed before a reply arrived. Keep `ajtest` running and
[#1243](https://git.lunarwing.org/lunarwing/lunarwing2/-/work_items/1243)
open for the remaining live checks.

## Host and tenant

| Item | Recorded value |
| --- | --- |
| Host | `ajhermes-z`, Arch Linux, kernel 6.18.54-2-lts, x86_64, 12 cores, 23 GiB RAM; systemd user units |
| Test branch | `aj/kimi-wi1243-20261220-1200` |
| Tenant | `ajtest`, gateway port 10000, reported left running at the end of testing |
| Tenant checkout | `39fac98a161d451b646a20c71bbdc5da2c07837e` |
| Daemon build | Release with WASM, limited to 12 threads, reported duration 15m25s |

The operator reported provisioning `ajtest` with `mt-admin add-tenant`,
then running `build-tenant ajtest --with-wasm` and `start-tenant ajtest`.
The [environment snapshot](00-environment.txt) already lists `ajtest` at
12:04:50 UTC, before the 12:43 status check. The evidence includes no earlier
tenant list or timestamped creation log to establish the exact creation time.

## Live observations

The numbered links point to redacted captures, excerpts and test summaries.
All times are UTC.

| Check | Result | Evidence and limits |
| --- | --- | --- |
| [05 — Tenant status and capabilities](05-live-tenant-status.txt) | **Warnings** | Healthy gateway, version `2.2.6`, engine `v2`. Six units active. Pebble and OpenCode configuration disagreed with the registry. LunarVoice was disabled and absent. |
| [06 — Installed WASM artifacts](06-wasm-extension-verify.txt) | **Pass** | `verify-extensions` verified 12/12 against release `2.2.6`. This checks artifacts only. |
| [09 — Restart](09-tenant-restart.txt) | **Pass** | `restart-tenant` exited 0. The gateway returned healthy and the six listed units were running. |
| [11 — Chat round-trip](11-chat-roundtrip-blocked.txt) | **Blocked** | The gateway accepted the turn (HTTP 202). History returned `Failed` with `response: null`. A separate host request to the configured upstream timed out. |
| [12 — Gateway API sweep](12-gateway-api-sweep.txt) | **Partial** | Six response bodies were recorded without HTTP status codes. Three were truncated at 900 characters. The status excerpt includes a Multica configuration error. |

**Worker configuration (#1257).** No worker was selected. Missing worker
containers and inactive optional units were expected. The pre-existing defect
was that the daemon still had entries for Pebble and OpenCode. `mt-admin status`
prints the consistency warnings even when the command succeeds
(`ic/scripts/mt-admin-lib/04-tenant-lifecycle.sh:2666–2669`). The reviewer
reproduced the mismatch on `39fac98a1` during initial rendering and re-rendering
in a temporary registry. No live worker dispatch or subsequent repair on
`ajtest` was verified.

**Voice.** The gateway advertised `transcribe`, `stt: true` and `tts: true`
based on configured voice support (`ic/src/channels/web/server.rs:1517–1524,1566–1569`).
The status capture shows `LunarVoice: not created (enabled=false)`. Speech
recognition and synthesis remain unverified.

## Offline tests and CI

| Check | Result | Scope |
| --- | --- | --- |
| [01 — Kawarimi Python suite](01-kawarimi-unittest.txt) | **223 passed** | Mem0 and Enfold readers, pickle APPEND handling (#1247), skills and configuration |
| [02 — Kawarimi volume export/import](02-kawarimi-volume-export-import.txt) | **Pass** | Volume selection, catalog confinement and restored skills |
| [03 — OMEMO-PQ transcripts](03-omemo-pq-transcripts.txt) | **3/3 matched** | Embedded known-answer fixtures only; G7 still requires real-client interoperability |
| [04 — Tenant environment rendering](04-add-tenant-env-flags.txt) | **Pass** | Credential resolution and refusal cases; bridge OMEMO policy preservation, normalization and invalid-value redaction |
| [07 — GitLab tool 0.1.28](07-gitlab-tool-tests.txt) | **88 passed** | Includes `update_issue` assignees (#1241) and string blob IDs in `search_blobs` (#1242) |
| [08 — DarkIRC migration](08-darkirc-migration-safeguards.txt) | **Pass** | Ownership, `--old-stopped`, structured clone rejection and resume safeguards |
| [10 — XMPP bridge](10-xmpp-bridge-tests.txt) | **25 passed** | Fixture router, queue handling, pagination, request limits and status metadata |
| [13 — Kawarimi import/export flags](13-kawarimi-import-flags.txt) | **Pass** | Inherited and explicit worker endpoints and export provenance |

For #1240, check 04 exercises `LUNARWING_OMEMO_KEX_POLICY` across repeated
bridge environment renders. `XMPP_DM_POLICY` controls direct-message admission
separately. Check 10 uses `test_state()` for the version and build assertion.
The running bridge's version and commit are **unverified**. Neither policy
has live readings from before and after restart.

[Release job 273870](https://git.lunarwing.org/lunarwing/lunarwing2/-/jobs/273870)
at `39fac98a1` and [MR job 274122](https://git.lunarwing.org/lunarwing/lunarwing2/-/jobs/274122)
at `67c19ae67` each passed 16 Rust `omemo::pq` policy and profile tests.
[MR pipeline 10356](https://git.lunarwing.org/lunarwing/lunarwing2/-/pipelines/10356)
passed 41/41 jobs at 13:40:08 UTC. It also covered the
[25 bridge cases](https://git.lunarwing.org/lunarwing/lunarwing2/-/jobs/274121),
[223 Kawarimi cases](https://git.lunarwing.org/lunarwing/lunarwing2/-/jobs/274127)
and [all four cited shell harnesses](https://git.lunarwing.org/lunarwing/lunarwing2/-/jobs/274128).

## Remaining live checks for #1243

1. Have the operator restore upstream reachability. Repeat check 11 and count
   it as passed only when history shows a **completed turn with a non-null
   reply**. Thread creation, acceptance and persistence alone are insufficient.
2. Exercise the agent tool loop, routines, runtime skill selection, model-driven
   memory writes and vision/voice tool invocation once the required services
   are available. Record results separately from the fixture tests.
3. Capture the live bridge version and build commit, redacted before/after
   policy observations, and a fresh worker consistency result. For check 12,
   record each HTTP status and validate the complete response before retaining
   only the relevant redacted fields.
