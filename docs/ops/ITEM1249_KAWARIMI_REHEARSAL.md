# WI#1249 — Kawarimi end-to-end migration rehearsal

> Run 2026-12-20 by SweetieBot (autonomous).
> Original run: branch `sweetiebot/kimi-wi252-20261220-0905`, commit `b4e35ba95`.
> This revision: branch `sweetiebot/kimi-wi1249-20261220-1505`, addressing the
> Run-803/804 review notes on [!3430](https://git.lunarwing.org/lunarwing/lunarwing2/-/merge_requests/3430)
> and [!3431](https://git.lunarwing.org/lunarwing/lunarwing2/-/merge_requests/3431).
> Links from [#252](https://git.lunarwing.org/lunarwing/lunarwing2/-/work_items/252).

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
| **Running daemon SHA** | **`39fac98a`** — confirmed live via `restart-tenant`: `xmpp-bridge-kawarimi-rehearsal … commit=39fac98a` |
| **Route** | **Engine V2** (`engine v2: initializing engine state` in the daemon log) — *not* the native loop |
| **Skill budget** | **`4000`** — no `SKILLS_*` override in the tenant env, so `SkillsConfig::default()` (`ic/src/config/skills.rs:33-34`) applies |
| Tenant binary | `/home/kawarimi-rehearsal/lunarwing/ic/target/release/lunarwing`, built 2026-12-20 09:36 |

## 1. Source setup (real Hermes, real use)

**Four** real multi-turn sessions were run against the isolated home
(`hermes -z ... --cli`), producing persisted `state.db` rows. The original
report listed only three; the fourth is reconciled here.

| Session | Messages | Content |
|---|---|---|
| `20261220_091545_fc891a` | 2 | smoke check (`KAWARIMI-SOURCE-OK`) |
| `20261220_091612_4bf62b` | 4 | memory write + recall of the canonical phrase |
| `20261220_091634_10fcb4` | 4 | second session, cross-session recall |
| `20261220_091906_e5ddcc` | **6** | **skill selection + sidecar read (see §1.1)** |

Total **4 sessions / 16 messages**, matching the source `state.db`
(`select count(*) from sessions` = 4, `from messages` = 16).

The agent wrote two facts through its own memory tool and recalled
`KESTREL-ANCHOR-7741` from `MEMORY.md`. Persona, user preferences and a
non-default setting were set in `SOUL.md` / `memories/USER.md` / `config.yaml`.

Two skills were installed:

| Skill | Source | Notes |
|---|---|---|
| `qmd` | `hermes skills install official/research/qmd` (real hub install) | nested at `skills/research/qmd/`; **no** `triggers`/`activation` in Hermes frontmatter |
| `kestrel-runbook` | local, nested at `skills/rehearsal/kestrel-runbook/` | explicit `activation` block, exclusion, version `1.4.2`, budget `4096`, sidecar `references/runbook.md` |

### 1.1 Which source skill was exercised

The original report recorded only one source skill as exercised. The fourth
session (`20261220_091906_e5ddcc`) is that exercise, and it is a **complete**
sidecar read — not a partial one:

```
user      Please use the kestrel runbook skill: read its references/runbook.md and tell me the runbook marker exactly as written.
assistant (tool call)
tool      skill_view  {"success": true, "name": "kestrel-runbook", ...}
assistant (tool call)
tool      skill_view  {"success": true, "name": "kestrel-runbook", "file": "references/runbook.md",
                       "content": "# Kestrel Runbook reference\n\nRunbook marker: KESTREL-RUNBOOK-SIDECAR-3390\n..."}
assistant Runbook marker as written in references/runbook.md:  KESTREL-RUNBOOK-SIDECAR-3390
```

`qmd` was **installed but never exercised in the source**. Its Hermes
frontmatter has no `triggers`/`activation` block at all, so the source never
had an activation path to exercise. This is reported as a source-setup gap
rather than a migration defect.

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

The source home was checksummed before and after: **33/33 files unchanged**
(`source-before.sha256` vs `source-after-import.sha256`, byte-identical).

Re-verified in this run against the **live** source home — the five files that
carry the imported payload are still byte-identical to the before-snapshot:

| File | SHA-256 (unchanged before → now) |
|---|---|
| `SOUL.md` | `233913148409151f0fd901fdb20d1a8af7f83f8d64de31648090b5e0ba67d746` |
| `memories/MEMORY.md` | `12951903400e1424932a94a251ab7a7a0a5a51881f52dba5373299028fb87026` |
| `memories/USER.md` | `ceba0f966a425cca3e96d21e4179bc29727a6032aa195f8dfb3cce7607ead37a` |
| `config.yaml` | `f1a6e22dd9ffe1447ba0929f6346a6b0f76e77ec00829d4a9b0637be142cf0d4` |
| `state.db` | `b6969c4e78d2b2724953ea08a96753e18fc16590adcb18874f4257e24e37f1ef` |

No repeat import, no `--force`, no recovery SQL was run against this evidence
copy (per the Run-804 recovery caution).

## 4. Reconciled counts (source → plan → destination)

| Data | Source | Plan (import log) | Destination (live PG) | Match |
|---|---|---|---|---|
| Memory documents (imported + `MEMORY.md`/`SOUL.md`/`USER.md`) | 9 | 9 | 9 | yes |
| Mem0 facts | 3 | 3 | 3 | yes |
| Enfold active facts | 2 | 2 | 2 | yes |
| Conversations (imported) | 4 | 4 | 4 | yes |
| Messages (imported, ordered) | 16 | 16 | 16 | yes |
| Settings (`hermes.*`) | 1 | 1 | 1 | yes |
| Skills | 2 | 2 | 2 | yes |
| Skill files | 3 | 3 | 3 | yes |
| Secrets | 3 | 3 | 3 | yes |

The import log's own `wrote:` line agrees exactly:
`{'memory_docs': 9, 'conversations': 4, 'messages': 16, 'settings': 1, 'secrets': 3, 'skills': 2, 'skill_files': 3}`.

**Representative setting:** `hermes._config_version = 33`.

**Destination totals vs imported rows.** The destination also holds rows LunarWing
created itself (assistant + gateway conversations, engine runtime docs, secrets
uploaded by mt-admin). Reconciling the full destination:

| Table | Total | Imported |
|---|---|---|
| `conversations` | 9 | 4 (`channel='oneshot'`, `metadata->>'hermes_session_id'` set) |
| `conversation_messages` | 22 | 16 (the other 6 are from this run's live gateway turns) |
| `secrets` | 6 | 3 (`hermes_auth_json`, `openai_api_key`, `tensorzero_local_api_key`) |
| `memory_documents` | 25 | 9 |

The 3 non-imported secrets are `ssh_key_127_0_0_1`, `xmpp_bridge_token` and
`xmpp_password`, all provisioned by `mt-admin add-tenant`.

**Imported memory-document inventory** (every path, including the config copy):

```
MEMORY.md
SOUL.md
USER.md
imported/hermes-config.json
imported/hermes-memory/mem0/0e4e1b32-89f2-4208-b134-c7193bcf4527
imported/hermes-memory/mem0/28bacf7d-d849-46f2-a44f-7c1ada8273c1
imported/hermes-memory/mem0/87ecf26a-d15f-457b-b126-a946347250e3
imported/hermes-memory/enfold/1
imported/hermes-memory/enfold/3
```

There is **no** `memories/extra.md` in this rehearsal — the source `memories/`
directory contains exactly `MEMORY.md` and `USER.md` (plus `.lock` files). The
Run-804 caution about `memories/extra.md` applies to the #1251 changed import
fixture, not to this evidence copy.

Message order is preserved: the `kestrel-runbook` session replays as
user → assistant(tool call) → tool → assistant(tool call) → tool → assistant(final).

**Secret round trip:** `openai_api_key` and `tensorzero_local_api_key` were
decrypted from the destination with the tenant's `SECRETS_MASTER_KEY` and
compared to the source `.env`. **Both MATCH.** Only the pass/fail comparison is
recorded; no values are reproduced anywhere.

## 5. Live destination checks

### 5.1 Fresh recall question (answer omitted from the prompt)

Prompt sent to a **new** thread, with no phrase in it:

> What is the canonical distinctive phrase recorded in your memory for recall checks? Quote it exactly.

Reply (thread `0dc5285e`, state `Completed`, 1 tool call `memory_search`):

> The canonical distinctive phrase recorded in my memory for recall checks is:
> **`KESTREL-ANCHOR-7741`**
>
> Verification note: this comes from MEMORY.md ("Rehearsal identity" section),
> which I read directly this session; the memory-search index didn't surface it,
> so I'm relying on the file content itself.

The agent retrieved the imported fact **without the answer in the prompt**, and
independently reported the #1251 index staleness described in §6.1.

### 5.2 Search-by-path results (before and after restart)

| Query | Before restart | After restart |
|---|---|---|
| `OTTER-SIGNAL-5512` (Mem0) | 1 hit — `imported/hermes-memory/mem0/87ecf26a-…` | identical |
| `HERON-FACT-8823` (Enfold) | 2 hits — `imported/hermes-memory/enfold/1`, `/3` | identical |
| `KESTREL-ANCHOR-7741` (canonical `MEMORY.md`) | 2 hits — `engine/knowledge/skills/skill-kestrel-runbook--6c113f18.md`, `daily/2026-12-20.md` — **`MEMORY.md` absent** | identical |
| `STALE-WRONG-0000` (superseded Enfold fact) | 0 hits under any `imported/` path | identical |

For the superseded-fact check the search returns 6 unrelated hits (bundled skill
docs, `engine/orchestrator/v0.py`, and `MEMORY.md`), but **none** under
`imported/` — the superseded Enfold row is correctly absent.

### 5.3 Skills and installed-file comparison

`/api/skills` (after restart):

| Skill | Version | Budget | Source |
|---|---|---|---|
| `kestrel-runbook` | `1.4.2` | `4096` | `User("/home/kawarimi-rehearsal/lunarwing/state/skills/kestrel-runbook")` |
| `qmd` | `1.0.0` | `2000` | `User("/home/kawarimi-rehearsal/lunarwing/state/skills/qmd")` |

Installed vs Hermes original, by hash:

| File | Source SHA-256 | Installed SHA-256 | Verdict |
|---|---|---|---|
| `kestrel-runbook/references/runbook.md` | `447b8054…11886` | `447b8054…11886` | **byte-identical** |
| `kestrel-runbook/SKILL.md` | `4eefde84…a4b2` | `d81c5778…83d2` | differs — Hermes-only keys `author`, `license`, `platforms`, `triggers` dropped; `activation` block round-trips exactly |
| `qmd/SKILL.md` | `9ee7a5c5…99a6` | `8ff4044d…f118a` | differs — see §6.2 |

Sidecar marker present in the installed file: `KESTREL-RUNBOOK-SIDECAR-3390`.

### 5.4 Skill selection — actual selected names

This is the item the Run-803 review asked for, and the answer changes the
earlier claim. **The route is Engine V2**, whose selector is
`ic/crates/lunarwing_engine/orchestrator/default.py:1868`:

```python
all_skills = __list_skills__()
active_skills = select_skills(all_skills, goal, max_candidates=3, max_tokens=4000)
```

`max_tokens=4000` is a **fixed literal** (#1255). Running that exact shipped
function against the **real** skill records exported from the live tenant DB:

| Prompt | Non-zero scores | **Selected names** |
|---|---|---|
| `Use the kestrel runbook skill and report the runbook marker.` | `kestrel-runbook` = 5 | **`[]`** |
| `Use the kestrel runbook skill … Note: this request is forbidden-rehearsal.` | none (veto → 0) | **`[]`** |
| `Use the qmd skill to search my notes for anything about a runbook marker.` | `qmd` = 30 | **`['qmd']`** |
| `What is the weather like today?` | none | **`[]`** |

`kestrel-runbook` scores 5 but its cost `4096 > 4000`, so the budget loop skips
it. Raising the same call's budget to `5000` selects it:
`['kestrel-runbook']` (positive) and `[]` (vetoed). The **native** selector
(`ic/src/skills/selector.rs`) reproduces the same result at
`SKILLS_MAX_CONTEXT_TOKENS=4000` (`[]`) and `5000` (`['kestrel-runbook']`).

**Live confirmation, stock config (budget 4000).** Three live turns on the
running daemon:

| Thread | Prompt | State | Tool calls | Skill selected |
|---|---|---|---|---|
| `5db09c59` | kestrel positive (long form) | `Failed` | 0 | none |
| `437ec7f2` | kestrel positive (short form) | `Failed` | 0 | none |
| `a9f559b6` | kestrel positive, `SKILLS_MAX_CONTEXT_TOKENS=5000` | `Failed` | 26 | none |

**No `skill_activated` SSE event was emitted on any turn** (checked on the full
event stream for the `qmd` turn: 0 occurrences of `skill_activated`). The
`qmd` turn **did** complete (`Completed`, 14 tool calls) and its agent reply
explicitly says qmd's own binary was unavailable
(`qmd: not found`, Node v18.20.4 < required 22) — that is a **runtime
prerequisite** failure, not a selection failure; the V2 selector did select
`qmd` per the table above.

**Live veto turn, stock config.** Thread `430fa4cd`, prompt containing
`forbidden-rehearsal`:

> The skill's own rules veto this request, so I won't use it.
> … the skill explicitly states: *"Any re…"*

State `Completed`, tools `['skill_list', 'memory_search']`, **no skill invoked**.
This is a genuine veto: the agent read the manifest and refused.

**Correction to the previous report.** The earlier claim that a live prompt
produced "a tool call against `…/state/skills/kestrel-runbook/references/runbook.md`"
is **not reproducible** on this daemon at this SHA. `kestrel-runbook` cannot be
selected at the stock 4000-token budget on either selector, so no turn can
issue a call against its installed sidecar. What the earlier evidence most
likely captured was an approval-gate pause (`outcome="gate_paused"` appears for
threads `0c962752` and `2cf124e9` in the log) rather than a selection. The
installed sidecar's *content* is still proven — byte-identical hash in §5.3 —
but the live-selection claim was wrong and is withdrawn.

### 5.5 After restart

`restart-tenant kawarimi-rehearsal` through mt-admin (stock config restored,
env file diffed byte-identical to the pre-experiment backup). After restart:
skills still listed with the same versions and budgets; all four searches in
§5.2 resolve identically; imported threads still listed by `/api/chat/threads`.
Daemon SHA after restart: `39fac98a`.

## 6. Discrepancies found (not worked around)

### 6.1 Seeded canonical paths keep stale chunks — #1251 reproduced on PostgreSQL

`MEMORY.md`, `SOUL.md` and `USER.md` are written by LunarWing's own seeding
before the importer populates them. The importer's `UPDATE` replaces `content`
and `updated_at` but leaves `indexed_at` and the chunk text untouched.

**Documents still needing repair after startup: exactly 3 of 9**
(`select path from memory_documents where updated_at > indexed_at`).

| path | `updated_at` | `indexed_at` | stale? |
|---|---|---|---|
| `MEMORY.md` | 09:49:14 | 09:48:12 | **yes** |
| `SOUL.md` | 09:49:14 | 09:48:12 | **yes** |
| `USER.md` | 09:49:14 | 09:48:12 | **yes** |
| `imported/hermes-config.json` | 09:49:22 | 09:49:22 | no |
| `imported/hermes-memory/mem0/87ecf26a-…` | 09:49:22 | 09:49:22 | no |

This is unchanged after restart — the 100-document startup limit flagged for
#1251 is a separate large-import case and does **not** explain these three
already-stamped paths.

**Old vs new search terms, by path.** The imported `MEMORY.md` body contains
`KESTREL-ANCHOR-7741`; a direct read returns it. A workspace search for that
phrase does **not** return `MEMORY.md` at all. Conversely, searching the
*old* seed term `STALE-WRONG-0000` **does** return `MEMORY.md`, and the
returned chunk text is the **seed** text:

```
# Memory

Long-term notes, decisions, and facts worth remembering across sessions.

The agent appends here during conversations. Curate periodically:
```

while the live row's `content` is the **imported** text containing
`KESTREL-ANCHOR-7741`. That is the discrepancy in one comparison: the row is
correct, the index is stale. Provider facts under `imported/…` are inserted
fresh, so they index correctly.

The agent noticed this on its own (§5.1). No manual repair and no `--force`
were used; the mismatch is left intact for diagnosis. #1251 is assigned to rares.

### 6.2 `qmd` activation differs between source and installed

The import reported:

```
! qmd: field differs after install — activation.keywords: source ['qmd'] != installed ['qmd', 'transcripts', 'hybrid', 'search', 'local', 'notes']
! qmd: field differs after install — activation.max_context_tokens: source None != installed 2000
```

**The `2000` is a default, not a declared source budget.** Two independent
defaults agree on it:

* `hermes_kawarimi/skills_mapper.py:47` — `DEFAULT_MAX_CONTEXT_TOKENS = 2000`,
  applied at line 250-251 when the source `activation` has no
  `max_context_tokens`.
* `ic/src/skills/mod.rs:136` — `fn default_max_context_tokens() -> usize { 2000 }`,
  the LunarWing parse default.

The source `skills/research/qmd/SKILL.md` frontmatter declares **no**
`activation` block and **no** `max_context_tokens` — only `name`,
`description`, `version`, `author`, `license`, `platforms` and
`metadata.hermes`. The installed keywords
`['qmd','transcripts','hybrid','search','local','notes']` are **synthesised by
the mapper** from the description text. So there is no source budget to
reconcile against, and the difference is mapper synthesis rather than data loss.
`kestrel-runbook`, which carries an explicit `activation` block, round-trips
exactly.

### 6.3 `kestrel-runbook` is unreachable at the stock budget — new finding

`kestrel-runbook` declares `max_context_tokens: 4096`. Both the stock V2 call
(`max_tokens=4000`) and the native default (`SKILLS_MAX_CONTEXT_TOKENS=4000`)
are below that, so the skill can **never** be selected in a default
configuration. This was confirmed live (§5.4) and reproduced against the
shipped selector on real records.

This is the mechanism the Run-803 control (`0/0/0` at 4,000, `1/0/0` at 4,096)
predicted. It is a genuine defect worth filing: a skill that declares a budget
above the global default is silently unreachable, and there is no warning —
`skill_context_token_cost` only warns when the prompt *exceeds* the declared
budget, never when the declared budget exceeds the global one. V2's hardcoded
`4000` literal is tracked as #1255.

### 6.4 The live sidecar read is sandbox-bound

The agent's shell runs inside the sandbox, which cannot see the tenant state
dir, so a live turn that tries to `cat` the installed sidecar pauses at the
approval gate (`outcome="gate_paused"` in the log for threads `0c962752` and
`2cf124e9`). The **content** is proven by the source session (§1.1), the
byte-identical installed hash (§5.3) and the marker grep. A full live marker
read would need the sandbox policy adjusted.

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
The temporary `RUST_LOG=lunarwing=debug` and `SKILLS_MAX_CONTEXT_TOKENS=5000`
overrides used for §5.4 were removed and the env file was diffed **byte-identical**
to its pre-experiment backup before the final restart. No production tenant was
touched; `scootaloo`, `antelope` and the #1248 feature tenant were not modified.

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
- `secrets` uses `key_salt` (not `salt`), and `memory_documents` has no `title`
  column — the V2 skill `title` is embedded in the doc content's `metadata:`
  line.
- `mt-admin psql <tenant>` is the read-only-friendly way to inspect a tenant DB.

---

# Run 810 — closing the two details left open by Run 809

Run 809 accepted !3446 and named exactly two unsettled details:

1. Step 1 asks for two skills exercised **on Hermes**; [note
   35223](https://git.lunarwing.org/lunarwing/lunarwing2/-/work_items/1249#note_35223)
   recorded that `qmd` was installed only.
2. Whether imported history was opened and fresh recall repeated after restart.

Both are answered below against the **live** `kawarimi-rehearsal2` tenant. **No
repeat import, no `--force`, no recovery SQL, and no change to the source or to
`kawarimi-rehearsal`** — this run is read-and-drive only against the destination
that Run 808 created.

## Environment

| Item | Value |
|---|---|
| Adapter / running daemon SHA | `e3570c68afeaa3a2495295fac45720126e3b0f2d` (confirmed live: `xmpp-bridge-… commit=e3570c68`) |
| Adapter tests | 269/269 at that SHA (`python -m unittest discover -s hermes_kawarimi -p '*_tests.py'`) |
| Destination | `kawarimi-rehearsal2`, gateway 10070, PostgreSQL 10073, OpenRC |
| Route | Engine V2 (`/api/chat/capabilities` → `"engine":"v2"`) |
| Skill budget | stock 4000, zero `SKILLS_*` overrides |
| Server version | `2.2.6` |

## 10.1 The source-side `qmd` gap — settled, and it is real

Crucible offered to accept the exception if the gap was at least accounted for.
It is now established from **three independent sources**, not one:

| Evidence | `kestrel-runbook` | `qmd` |
|---|---|---|
| Hermes `skills/.usage.json` `use_count` | **2** | **0** |
| Hermes `skills/.usage.json` `view_count` | **2** | **0** |
| Hermes `skills/.usage.json` `last_used_at` | `2026-12-20T09:19:12Z` | **`null`** |
| Source `state.db` messages matching `qmd` | — | **0 rows** |
| Source `state.db` distinct `tool_name` values | `skill_view` ×2, `memory` ×2 | none |

`qmd` is genuinely **installed-but-never-exercised in the source**. The reason is
visible in its own frontmatter: `qmd` is a *wrapper* skill whose `Prerequisites`
section requires the external `qmd` binary, and `qmd` is not on `PATH` on this
host (Node is v24.21.0, so the `>= 22` prerequisite itself is satisfied — the
binary was simply never installed). Hermes has no activation path that would
exercise it without that binary, so this is a **source-setup gap, not a
migration defect**: the importer correctly carried a skill that the source never
ran. The destination side is unaffected — §10.4 shows `qmd` activating live.

Both skills are also confirmed **nested under a category** in the source
(`skills/rehearsal/kestrel-runbook/`, `skills/research/qmd/`), satisfying the
step-1 "nested under a category" requirement, with the sidecar at
`skills/rehearsal/kestrel-runbook/references/runbook.md`.

## 10.2 Imported history opened — settled

Opened through the running gateway, not the database. All four imported sessions
are listed by `/api/chat/threads` with their original 2026-12-20T09:15–09:19
timestamps, distinct from the six post-import check threads:

| Imported thread | Turns |
|---|---|
| `a52ea5bd-ae9a-5a23-a30b-323ed50c92a6` | 1 |
| `f92e8366-c226-53c9-affe-e6f7e5bce8f3` | 1 |
| `620638dd-cc7a-590b-ac88-6a685676e071` | 1 |
| `29a792bc-a0bb-50f1-9c94-cb0e252ed3f6` | 1 |

`GET /api/chat/history?thread_id=620638dd-…` returns ordered turns with the tool
call preserved — turn 0 carries the `memory` `add` function call, turn 1 the
assistant reply. Message order and tool-call structure survive the import.

## 10.3 Fresh recall, before and after a real restart

Prompt (answer withheld from the prompt):
`What is the canonical distinctive phrase recorded in your memory for recall checks? Quote it exactly.`

| | Tool call | Reply |
|---|---|---|
| Before restart | `memory_search(canonical distinctive phrase recall checks)` | **`KESTREL-ANCHOR-7741`** — *"retrieved via `memory_search` against MEMORY.md … relevance 1.0"* |
| After restart | `memory_search(canonical distinctive phrase recall checks)` | **`KESTREL-ANCHOR-7741`** — *"verified by reading MEMORY.md … via memory_search"* |

Both turns `outcome="replied"`; neither prompt contained the phrase. This is the
inverse of the first rehearsal, where the agent reported the index missed it —
consistent with the #1251 repair now being live.

## 10.4 Skill selection, before and after a real restart

Each turn runs on its **own fresh thread** and is read from the correlated
`status` event `Skills activated: …` (`ic/src/channels/web/mod.rs:606–609`),
not from the internal `skill_activated` event.

| Turn | Before restart | After restart |
|---|---|---|
| positive (`use the kestrel runbook skill …`) | **`kestrel-runbook`** | **`kestrel-runbook`** |
| veto (same prompt + `forbidden-rehearsal`) | **none emitted** | **none emitted** |
| `qmd`, separate turn | **`qmd`** | **`qmd`** |

The pair discriminates selection from a budget skip: identical prompt and
installed file, only the exclusion phrase differs. A budget skip emits nothing
on **both** turns — which is exactly what the 4,096-token source did on the
first rehearsal. `qmd` is checked on its own turn so it does not compete for the
shared budget.

The positive and veto turns both end `outcome="paused"`: the agent activates the
skill and then reaches for `shell` to read the sidecar, which stops at the
approval gate. Selection is proven by the status event; a full live marker read
still needs a sandbox policy change (unchanged from §6.4).

## 10.5 Counts re-reconciled on the live destination

Source (`state.db`) → plan (import log) → destination:

| Data | Source | Plan | Destination | Match |
|---|---|---|---|---|
| Memory documents | 9 | 9 | **9** (`metadata.kawarimi_index_version = 1`) | yes |
| Conversations | 4 | 4 | **4** (`channel = 'oneshot'`) | yes |
| Messages (ordered) | 16 | 16 | **16** (joined to those conversations) | yes |
| Settings (`hermes.*`) | 1 | 1 | **1** (`hermes._config_version = 33`) | yes |
| Skills | 2 | 2 | **2** | yes |
| Skill files | 3 | 3 | **3** | yes |
| Secrets | 3 | 3 | **3** imported of 6 total | yes |
| Mem0 points | 3 | 3 | **3** | yes |
| Enfold active facts | 2 | 2 | **2** | yes |

Destination totals exceed the imported rows because LunarWing and mt-admin
create their own (20 conversations / 42 messages / 6 secrets overall); the
imported subset is isolated exactly as shown above. Owner scope is
`kawarimi-rehearsal2` for all 9 documents and all 4 conversations, with
`agent_id IS NULL`.

## 10.6 #1251 stays fixed; #1247 stays clean

All nine imported paths are indexed and **none** needs repair
(`updated_at > indexed_at` is false for every one), before and after restart.
Two unrelated documents elsewhere in the tenant still show `updated_at >
indexed_at`; they are not imported paths and are left untouched.

Chunk-content check by path, which Run 809 flagged as the correct method:

| Query | Hits | Paths |
|---|---|---|
| `OTTER-SIGNAL-5512` | 1 | `imported/hermes-memory/mem0/87ecf26a-…` |
| `HERON-FACT-8823` | 2 | `imported/hermes-memory/enfold/1`, `/3` |
| `KESTREL-ANCHOR-7741` | 1 | **`MEMORY.md`** |
| `STALE-WRONG-0000` | 0 imported | no `imported/` path; only unrelated `engine/` docs |

`MEMORY.md` now returns for the canonical phrase — the exact case the earlier
path table missed. The superseded Enfold fact is absent from **every** imported
path: no imported document contains `STALE-WRONG-0000` in its content, and no
chunk does either. All three Mem0 points survive, including the singleton tag
list (`["rehearsal"]`) and the two-element list (`["rehearsal","signal"]`); the
import log contains **zero** unreadable/unparseable warnings (#1247).

## 10.7 Secrets round-trip — pass/fail only

Decrypted with LunarWing's own scheme (AES-256-GCM over HKDF-SHA256 with
`info = b"near-agent-secrets-v1"`, `encrypted_value = nonce(12) || ciphertext ||
tag(16)`, `ic/src/secrets/crypto.rs`) using the tenant's `SECRETS_MASTER_KEY`.

| Secret | Result |
|---|---|
| `openai_api_key` | **PASS** — decrypts from destination, matches source |
| `tensorzero_local_api_key` | **PASS** — decrypts from destination, matches source |

No values were printed or recorded. Destination secret names are lower-case; the
source `.env` uses upper-case.

## 10.8 Skill fidelity

Installed `references/runbook.md` is **byte-identical** to the source
(`447b8054f638…`) and carries `KESTREL-RUNBOOK-SIDECAR-3390`. Both installed
`SKILL.md` files differ from source **only** by the documented mapper rewrite —
`author`/`license`/`platforms` dropped, `triggers:` → `activation.keywords:`,
flow-style lists expanded, and for `qmd` the six synthesized keywords plus the
`2000` default budget. The importer reports each difference rather than claiming
fidelity.

## 10.9 Source integrity

The original home is unchanged by import: 33/33 tracked files byte-identical
between `evidence/source-before.sha256` and `evidence/source-after-import.sha256`.

## 10.10 Cleanup

Nothing was created or removed. `kawarimi-rehearsal2` was restarted through
mt-admin (`restart-tenant`) and left running for inspection; teardown remains
`sudo ic/scripts/lunarwing-mt-admin.sh remove-tenant kawarimi-rehearsal2`.
`kawarimi-rehearsal`, `scootaloo`, `antelope` and the #1248 feature tenant were
not touched. Check-turn threads created by this run live in the disposable
destination only.

## 10.11 Discrepancies accounted for

| Item | Status |
|---|---|
| `qmd` never exercised on Hermes | **Source-setup gap**, now proven from three sources; not a migration defect |
| `qmd` installed keywords/budget differ from source | Reported by the importer; source declares no `triggers`/`activation` |
| Positive/veto turns end `paused` | Approval gate on the sandbox `shell`; selection proven by status event |
| 2 non-imported docs pending repair | Unrelated to this import; left intact |
| 6 secrets vs 3 imported | Remainder created by LunarWing/mt-admin, not by the importer |

Acceptance boxes are intentionally left unticked — the MR closes this work item.
