# WI#1249 — Kawarimi end-to-end migration rehearsal

> Run 2026-12-20 by SweetieBot (autonomous), branch
> `sweetiebot/kimi-wi252-20261220-0905`. Links from
> [#252](https://git.lunarwing.org/lunarwing/lunarwing2/-/work_items/252).

## What was rehearsed

A **real Hermes installation** was initialised in an isolated `HERMES_HOME`,
used, then migrated into a **fresh LunarWing PostgreSQL tenant** with
`hermes_kawarimi`, and exercised after a restart. No mock database, no
hand-built directory, no file-comparison-only result.

| Item | Value |
|---|---|
| Hermes | `v0.21.5+6841.g8b66a51 (2026.9.24)`, upstream `fe9a4b58`, Python 3.14.7 |
| Adapter SHA | `39fac98a161d451b646a20c71bbdc5da2c07837e` (contains !3424 `526bef992`, the #1247 fix) |
| Adapter tests | 223/223 pass at that SHA |
| Source home | `/home/sweetiebot/kaw-rehearsal/hermes-home` (isolated, disposable) |
| Destination | tenant `kawarimi-rehearsal` (fresh; base port 10020), owner scope `kawarimi-rehearsal` |
| LLM | `http://100.88.232.146:3000` (`tensorzero::function_name::lunarwing`) |
| Init system | OpenRC |

## 1. Source setup (real Hermes, real use)

Three real multi-turn sessions were run against the isolated home
(`hermes -z ... --cli`), producing persisted `state.db` rows:

| Session | Messages | Content |
|---|---|---|
| `20261220_091545_fc891a` | 2 | smoke check |
| `20261220_091612_4bf62b` | 4 | memory write + recall of the canonical phrase |
| `20261220_091634_10fcb4` | 4 | second session, cross-session recall |

The agent wrote two facts through its own memory tool and recalled
`KESTREL-ANCHOR-7741` from `MEMORY.md`. Persona, user preferences and a
non-default setting were set in `SOUL.md` / `memories/USER.md` / `config.yaml`.

Two skills were installed and one was exercised live:

| Skill | Source | Notes |
|---|---|---|
| `qmd` | `hermes skills install official/research/qmd` (real hub install) | nested at `skills/research/qmd/` |
| `kestrel-runbook` | local, nested at `skills/rehearsal/kestrel-runbook/` | explicit `activation` block, exclusion, version `1.4.2`, budget `4096`, sidecar `references/runbook.md` |

A live source session selected `kestrel-runbook`, read its sidecar and
returned the marker `KESTREL-RUNBOOK-SIDECAR-3390`.

## 2. Memory providers (real stores, real libraries)

| Provider | How it was written | Read back by the adapter |
|---|---|---|
| Mem0 OSS | real `mem0` 2.0.10 + `qdrant_client`, local Qdrant at `<home>/mem0_qdrant`, real embedder `qwen3-embedding-4b-q8` @ 2560 dims | **3/3 facts, no warnings** |
| Enfold | real `enfold` plugin `core_store.insert_fact` + `temporal.supersede` into `<home>/memory_store.db` | **2 active facts; the superseded row excluded** |

The three-point Mem0 collection covers the #1247 singleton case: point 2 has a
two-element tag list, point 3 a **single-element** tag list. On this adapter
revision all three decode with no unreadable-point warning.

## 3. Migration

`inspect` and a dry-run `import` were run first; the dry run changed nothing in
the source. The real run was:

```
python -m hermes_kawarimi import --source <home> --tenant kawarimi-rehearsal \
  --tensorzero-url http://100.88.232.146:3000 --apply --start
```

The source home was checksummed before and after: **33/33 files unchanged**.

## 4. Reconciled counts (source → plan → destination)

| Data | Source | Destination | Match |
|---|---|---|---|
| Memory documents (imported paths + `MEMORY.md`/`SOUL.md`/`USER.md`) | 9 | 9 | yes |
| Mem0 facts | 3 | 3 | yes |
| Enfold active facts | 2 | 2 | yes |
| Conversations (imported) | 4 | 4 | yes |
| Messages (imported, ordered) | 16 | 16 | yes |
| Settings (`hermes.*`) | 1 | 1 | yes |
| Skills | 2 | 2 | yes |
| Skill files | 3 | 3 | yes |
| Secrets | 3 | 3 | yes |

Message order is preserved: the `kestrel-runbook` session replays as
user → assistant(tool call) → tool → assistant → tool → assistant(final).

**Secret round trip:** `openai_api_key` and `tensorzero_local_api_key` were
decrypted from the destination with the tenant's `SECRETS_MASTER_KEY` and
compared to the source `.env` — both match. Only the pass/fail comparison is
recorded here; no values are reproduced.

## 5. Live destination checks

| Check | Result |
|---|---|
| Tenant health | started, `PostgreSQL: running (lunarwing-pg-kawarimi-rehearsal)` |
| Owner scope | all imported rows under `kawarimi-rehearsal` |
| Imported history visible | 4 imported threads listed by `/api/chat/threads` |
| Mem0 recall (not in prompt) | search `OTTER-SIGNAL-5512` → 1 hit, `imported/hermes-memory/mem0/87ecf26a-…` |
| Enfold recall | search `HERON-FACT-8823` → 2 hits, `imported/hermes-memory/enfold/1` and `/3` |
| Superseded fact absent | search `STALE-WRONG-0000` → 0 hits under any `imported/` path |
| Skills discoverable | `/api/skills` lists `kestrel-runbook` v1.4.2 budget 4096 and `qmd` v1.0.0 budget 2000, both from the tenant state dir |
| Sidecar carried | `state/skills/kestrel-runbook/references/runbook.md` present, marker `KESTREL-RUNBOOK-SIDECAR-3390` |
| Selection (live) | prompt "use the kestrel runbook skill" → the agent issued a tool call against `…/state/skills/kestrel-runbook/references/runbook.md` |
| Veto (live) | the same request containing `forbidden-rehearsal` → **0 tool calls**, skill never invoked |
| Installed-file scorer | positive prompt scores 5, exclusion prompt scores 0, unrelated prompt scores 0 |
| After restart | `restart-tenant` via mt-admin; skills, Mem0 recall, Enfold recall and imported threads all still resolve |

## 6. Discrepancies found (not worked around)

### 6.1 Seeded canonical paths keep stale chunks — #1251 reproduced on PostgreSQL

`MEMORY.md`, `SOUL.md` and `USER.md` are written by LunarWing's own seeding
before the importer populates them. The importer's `UPDATE` replaces `content`
and `updated_at` but leaves `indexed_at` and `memory_chunks` untouched:

| path | `updated_at` | `indexed_at` | chunk text |
|---|---|---|---|
| `MEMORY.md` | 09:49:14 | 09:48:12 | seed text, no imported phrase |
| `SOUL.md` | 09:49:14 | 09:48:12 | seed text |
| `USER.md` | 09:49:14 | 09:48:12 | seed text |
| `imported/hermes-memory/mem0/87ecf26a-…` | 09:49:22 | 09:49:22 | imported text (correct) |

Observed consequence: a direct read of `MEMORY.md` returns the imported body
including `KESTREL-ANCHOR-7741`, while a workspace **search** for that phrase
does not return `MEMORY.md` at all. The provider facts under `imported/…` are
inserted fresh, so they are indexed correctly and searchable.

This is the mechanism described in
[#1251](https://git.lunarwing.org/lunarwing/lunarwing2/-/work_items/1251),
now confirmed on a live PostgreSQL tenant rather than an in-memory replay. No
manual repair and no `--force` were used; the mismatch is left intact for
diagnosis. #1251 is assigned to rares.

### 6.2 `qmd` activation differs between source and installed

The import reported:

```
! qmd: field differs after install — activation.keywords: source ['qmd'] != installed ['qmd', 'transcripts', 'hybrid', 'search', 'local', 'notes']
! qmd: field differs after install — activation.max_context_tokens: source None != installed 2000
```

`qmd` has no `triggers`/`activation` in its Hermes frontmatter, so the mapper
synthesises keywords and defaults the budget. The installer correctly reports
the difference rather than claiming fidelity. `kestrel-runbook`, which carries
an explicit `activation` block, round-trips exactly.

### 6.3 The live sidecar read is sandbox-bound

The agent's shell runs inside the sandbox, which cannot see the tenant state
dir, so a live turn that tries to `cat` the installed sidecar pauses at the
approval gate and cannot complete the file read. The **selection** is proven
(the tool call targets the installed skill path); the **content read** is
proven by the source-side session, the installed-file comparison and the
scorer. A full live marker read would need the sandbox policy adjusted.

## 7. Warnings and unsupported data

| Reported | Meaning |
|---|---|
| `skipped archived skills directory: .hub/` | Hermes hub metadata, correctly not imported |
| `dropped Hermes-only keys: author, license, platforms` | not LunarWing frontmatter |
| `flattened … category dropped` | by design; LunarWing discovers one level deep |
| Mem0 API modes (`platform`, `MEM0_HOST`) | not importable; reported, not silently skipped |
| Embeddings | regenerated in-runtime, not carried |

## 8. Cleanup status

The source home and evidence are preserved for reconciliation. The destination
tenant `kawarimi-rehearsal` is disposable and is left running for inspection;
teardown is `sudo ic/scripts/lunarwing-mt-admin.sh remove-tenant kawarimi-rehearsal`.
No production tenant was touched; `scootaloo`, `antelope` and the #1248 feature
tenant were not modified.

## 9. Environment notes for reruns

- `/tmp` is mounted `noexec`, which breaks the Hermes dependency venv; the
  rehearsal home must live on `/home`.
- `hermes_kawarimi`'s preflight needs `cryptography`, `psycopg2` and `pyyaml`;
  a dedicated venv was used.
- `add-tenant` has no built-in LLM default (WI#330), so `--tensorzero-url` is
  required.
- `Memory.from_config` takes the `oss` block, not the whole `mem0.json`, and
  `MEM0_DIR` must point inside the isolated home or the telemetry store
  collides with a running Hermes.
