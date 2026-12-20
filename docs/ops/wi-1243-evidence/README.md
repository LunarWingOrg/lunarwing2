# WI#1243 — v2.2.6.0 new-feature test pass (AJ)

Work item: https://git.lunarwing.org/lunarwing/lunarwing2/-/work_items/1243
"test 2.2.6.0 new features - AJ"

Acceptance (from the 2026-12-20 close-out audit note on the WI): provision a
**retained** v2.2.6.0 tenant, keep it alive after testing, exercise the features
and fixes merged for v2.2.6.0, and record host/tenant, build SHA, checks run,
pass/fail results and follow-up defects.

## Host and tenant

| Item | Value |
| --- | --- |
| Host | `ajhermes-z`, Arch Linux, kernel 6.18.54-2-lts, x86_64, 12 cores, 23 GiB RAM |
| Init system | systemd (tenant units run under `systemctl --user`) |
| Operator checkout | `/home/applejack/lunarwing2_gitlab` |
| Test branch | `aj/kimi-wi1243-20261220-1200` |
| Tenant | **`ajtest`** (retained, left running) |
| Tenant base port | 10000 (gateway 10000, http 10001, bridge 10002, pg 10003, weechat 10005, adapter 10009) |
| Tenant checkout HEAD | `39fac98a161d451b646a20c71bbdc5da2c07837e` |
| Daemon build | release, `taskset`-limited to 12 threads, 15m25s |
| Build SHA reported by running bridge | `39fac98a`, version `2.2.6` |
| Tenant user | `ajtest` (uid from `/etc/lunarwing/ports.json`) |
| Pre-existing tenant (untouched) | `hermes` |

Provisioned with:

```
sudo LUNARWING_MT_SOURCE_REPO=/home/applejack/lunarwing2_gitlab \
  ic/scripts/lunarwing-mt-admin.sh add-tenant ajtest \
  --llm-base-url http://192.168.1.157:3000/openai/v1 --no-weechat-bootstrap
sudo ic/scripts/lunarwing-mt-admin.sh build-tenant ajtest --with-wasm
sudo ic/scripts/lunarwing-mt-admin.sh start-tenant ajtest
```

## Checks run and results

| # | Check | Command | Result |
| --- | --- | --- | --- |
| 01 | kawarimi Python suite (Mem0/Enfold readers, hardened pickle APPEND, skills) | `python3 -m unittest discover -s hermes_kawarimi -p '*_tests.py' -t .` | **PASS** — 223 tests |
| 02 | kawarimi volume export/import (WI#312 follow-on) | `bash ic/scripts/tests/test-kawarimi-volume-export-import.sh` | **PASS** — ALL TESTS PASSED |
| 03 | OMEMO-PQ transcript known-answer vectors (WI#1240) | `python3 ic/scripts/verify-omemo-pq-transcripts.py` | **PASS** — 3/3 vectors match (fixture-only; does **not** discharge gate G7) |
| 04 | add-tenant env-flag / tenant credential resolution | `bash ic/scripts/tests/test-add-tenant-env-flags.sh` | **PASS** — ALL TESTS PASSED |
| 05 | Live tenant status + gateway capability probe | `mt-admin status ajtest`, `GET /api/health`, `GET /api/chat/capabilities` | **PASS** — all services active; gateway healthy; server_version 2.2.6, engine v2 |
| 06 | Installed WASM extension verification (WI#1085 gate) | `mt-admin verify-extensions ajtest` | **PASS** — 12/12 verified against release 2.2.6 |
| 07 | gitlab-tool unit tests (WI#1241 assignee_ids, WI#1242 blob-SHA search hit) | `cd ic/tools-src/gitlab && taskset -c 0-11 cargo test -j12` | **PASS** — 88 tests |
| 08 | DarkIRC migration safeguards | `bash ic/scripts/tests/test-darkirc-migration-safeguards.sh` | **PASS** — ALL TESTS PASSED |
| 09 | Tenant restart resilience | `mt-admin restart-tenant ajtest` | **PASS** — EXIT=0, gateway healthy after restart |
| 10 | xmpp-bridge unit tests (WI#1240 OMEMO policy preservation) | `cd ic/bridges/xmpp-bridge && taskset -c 0-11 cargo test -j12` | **PASS** — 25 tests |
| 11 | Live chat round-trip through the gateway | `POST /api/chat/thread/new`, `POST /api/chat/send`, `GET /api/chat/history` | **BLOCKED** — gateway path OK; LLM upstream unreachable (see below) |
| 12 | Gateway API surface sweep | `GET /api/gateway/status`, `/api/extensions`, `/api/memory/tree`, `/api/estimates/llm`, `/api/chat/pending-gates` | **PASS** — all respond correctly |
| 13 | kawarimi import/export worker-endpoint flags | `bash ic/scripts/tests/test-kawarimi-import-flags.sh` | **PASS** — ALL TESTS PASSED |

**No v2.2.6.0 defect was found by any check in this pass.**

## v2.2.6.0 features exercised

- **Kawarimi memory-provider readers** — Mem0 and Enfold store reads, plus the
  WI#1247-hardened `read_pickle_safely` single-APPEND handling (223 tests).
- **Kawarimi skills install/verify** — extract, mapper, install write path.
- **Kawarimi volume export/import** — catalog confinement, traversal refusal,
  unknown-volume refusal, tenant ownership of restored skills.
- **Kawarimi worker-endpoint flags** — inherited vs explicit OPENCODE /
  OPENCODE2 / KIMI endpoints and provenance markers on export.
- **gitlab-tool 0.1.28** — WI#1241 `update_issue` `assignee_ids` (schema,
  params, dispatch, PUT payload) and WI#1242 `search_blobs` accepting a blob
  SHA string in `SearchHitFields.id` (88 tests).
- **OMEMO policy preservation (WI#1240)** — bridge Unicode-whitespace / ASCII
  case-fold normalization, invalid-policy redaction, policy preserved across
  tenant re-renders; live tenant kept `XMPP_DM_POLICY=allowlist` across
  `add-tenant`, `start-tenant` and `restart-tenant`.
- **OMEMO-PQ transcript vectors** — 3 known-answer vectors reproduce.
- **DarkIRC migration safeguards** — bundle-ownership gates, `--old-stopped`
  enforcement, structured-clone rejection, resume preconditions.
- **Tenant provisioning/credential path** — scoped worker tokens, study-notes
  home reads, JID resolution, `pg.secret` refusals, WI#423 foreign-env refusals.
- **WASM extension baseline** — 12 extensions verified against release 2.2.6,
  including cavepony-tool 0.4.20 (CI version-check alignment).
- **Engine v2 gateway** — live tenant serves engine v2 with `status`,
  `attachments`, `transcribe`, `stream` features advertised.

## Blocker: LLM upstream unreachable (environment, not a v2.2.6.0 defect)

The tenant's configured `LLM_BASE_URL` upstream `http://192.168.1.157:3000`
is **unreachable from this host** — TCP connect times out after 15 s and the
host does not answer ICMP. The daemon log shows:

```
WARN Retrying stream before first chunk (tools)
  provider=tensorzero::function_name::lunarwing attempt=1 max_retries=3
  error=ProviderError: Http client error: error sending request for url
  (http://192.168.1.157:3000/openai/v1/chat/completions)
```

Verified working up to the LLM call: `POST /api/chat/thread/new` → 200,
`POST /api/chat/send` → 202 `{"status":"accepted"}`, `GET /api/chat/history`
→ 200 with turn 0 persisted and `state: "Failed"`, `response: null`.
`/api/estimates/llm` shows `calls_started=1, completions=0`.

**Consequence:** any v2.2.6.0 feature check that needs a live LLM completion
(agent tool loop, routines, skill selection at runtime, memory-write
inference, vision/voice tool invocation through the model) could **not** be
exercised in this pass. Every check above is LLM-independent.

### Follow-up needed to close the WI fully

1. Restore reachability to the TensorZero upstream (`192.168.1.157:3000`) or
   repoint `ajtest` at a reachable LLM endpoint
   (`mt-admin patch-env ajtest` / `--llm-base-url`), then re-run the
   LLM-dependent feature checks.
2. Re-run the chat round-trip to confirm `state: "Idle"` → completed turn with
   a non-null response.

## Tenant retention

`ajtest` is **deliberately left running** per the WI requirement. It is a
retained v2.2.6.0 tenant on base port 10000; the pre-existing `hermes` tenant
was not modified. Do not remove `ajtest` without checking this report first —
closing WI#1243 depends on it remaining alive.

## Evidence files

Raw outputs for each numbered check are in this directory:

```
00-environment.txt                     host, kernel, init, toolchain, tenant list
01-kawarimi-unittest.txt               223 tests OK
02-kawarimi-volume-export-import.txt   ALL TESTS PASSED
03-omemo-pq-transcripts.txt            3/3 vectors match
04-add-tenant-env-flags.txt            ALL TESTS PASSED
05-live-tenant-status.txt              mt-admin status + health + capabilities
06-wasm-extension-verify.txt           12/12 verified
07-gitlab-tool-tests.txt               88 tests
08-darkirc-migration-safeguards.txt    ALL TESTS PASSED
09-tenant-restart.txt                  restart EXIT=0, healthy
10-xmpp-bridge-tests.txt               25 tests
11-chat-roundtrip-blocked.txt          gateway OK, LLM unreachable
12-gateway-api-sweep.txt               API surfaces respond
13-kawarimi-import-flags.txt           ALL TESTS PASSED
```
