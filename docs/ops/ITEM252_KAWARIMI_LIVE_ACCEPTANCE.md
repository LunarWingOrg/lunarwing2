# WI#252 — Kawarimi live migration acceptance (fresh destination)

> Run 2026-12-21 by SweetieBot (autonomous).
> Branch `sweetiebot/kimi-wi252-20261221-0305`.
> Closes the live-migration acceptance held in
> [#252 note 34988](https://git.lunarwing.org/lunarwing/lunarwing2/-/work_items/252#note_34988)
> and the acceptance checks in
> [#1249 note 35487](https://git.lunarwing.org/lunarwing/lunarwing2/-/work_items/1249#note_35487).

## What this run is

The first rehearsal (`docs/ops/ITEM1249_KAWARIMI_REHEARSAL.md`, tenant
`kawarimi-rehearsal`) was performed on adapter `39fac98a1`, **before** the
#1251 repair landed and with a skill whose declaration exceeded stock Engine V2's
fixed budget. It reproduced #1251 live and could not demonstrate selection.

This run repeats the migration on the **fixed** tree against a **fresh
disposable destination**, with a versioned source copy carrying a reachable
declaration. Per crucible's Run-806 guidance, the original source and the
original destination were left untouched: no repeat import, no `--force`, no
recovery SQL against the evidence copy.

| Item | Value |
|---|---|
| Adapter / daemon SHA | `e3570c68afeaa3a2495295fac45720126e3b0f2d` (`commit=e3570c68` confirmed live at start) |
| Adapter tests | **269/269 pass** at that SHA |
| Source | `/home/sweetiebot/kaw-rehearsal/hermes-home-v2` — versioned copy of the original home |
| Destination | tenant `kawarimi-rehearsal2` (fresh; gateway 10070), owner scope `kawarimi-rehearsal2`, PostgreSQL |
| Route | **Engine V2** — `/api/chat/capabilities` returns `"engine":"v2"` |
| Skill budget | **stock `4000`** — zero `SKILLS_*` overrides in the tenant env |
| Init | OpenRC |
| Command | `hermes_kawarimi import --source <v2 home> --tenant kawarimi-rehearsal2 --apply --start` |

### The one deliberate source change

The versioned copy is byte-identical to the original home for all 33 tracked
payload files **except one line**:

```diff
   max_context_tokens: 4096
-  max_context_tokens: 4096
+  max_context_tokens: 4000
```

`kestrel-runbook` declared 4,096 tokens, above stock Engine V2's fixed 4,000
(#1255), so it was skipped by the budget loop and no live selection could be
shown. At 4,000 the body (511 UTF-8 bytes, ~127 estimated tokens) stays far
inside the registry's discovery limit of `2 × 4000`, so it is admitted. This
isolates the *selection* question from the *budget* question; #1255 remains the
separate defect for stock V2 ignoring configured limits.

## 1. Counts reconcile — source → plan → destination

| Data | Source | Plan | Destination | Match |
|---|---|---|---|---|
| Memory documents (imported) | 9 | 9 | **9** | yes |
| Conversations | 4 | 4 | **4** | yes |
| Messages (ordered) | 16 | 16 | **16** | yes |
| Settings (`hermes.*`) | 1 | 1 | **1** (`hermes._config_version = 33`) | yes |
| Skills | 2 | 2 | **2** | yes |
| Skill files | 3 | 3 | **3** | yes |
| Secrets (imported) | 3 | 3 | **3** | yes |
| Provider facts | 5 | 5 | **5** (3 Mem0, 2 Enfold) | yes |

Imported rows are identified exactly by `metadata.kawarimi_index_version = 1`,
which returns precisely the nine planned paths. Destination totals are larger
(65 documents, 10 conversations, 25 messages, 6 secrets); the remainder are
LunarWing- and mt-admin-created rows.

## 2. #1251 — the index now serves the imported text

This is the result the first rehearsal could not produce. All nine imported
paths are indexed, **zero** rows are pending repair, and every chunk holds the
imported body rather than the pre-import seed.

| Check | Before restart | After restart |
|---|---|---|
| Pending repair (`indexed_at IS NULL AND content <> ''`) | **0** | **0** |
| `MEMORY.md` chunk contains `KESTREL-ANCHOR-7741` | **yes** | **yes** |
| `SOUL.md`, `USER.md` chunks match imported body | yes | yes |
| Old seed term `STALE-WRONG-0000` hits | **0 paths** | **0 paths** |
| `OTTER-SIGNAL-5512` | `imported/hermes-memory/mem0/87ecf26a-…` | identical |
| `HERON-FACT-8823` | `imported/hermes-memory/enfold/1`, `/3` | identical |

The previous run's live tenant showed `indexed_at` 09:48:12 < `updated_at`
09:49:14 on the three seeded paths, with seed chunks and the canonical phrase
unfindable by search. The repaired loader clears the marker and retires chunks in
the same transaction as the content write, so the seeded owner documents heal on
the first import.

**Live proof from the agent's own retrieval.** Asked the canonical phrase with
the answer withheld from the prompt, the agent answered `KESTREL-ANCHOR-7741` and
stated it *"confirmed via memory search against `MEMORY.md`"*. The earlier run's
agent reported the opposite — that the search index did not surface it.

## 3. Skill selection — the reachable declaration activates

Selection is read from the gateway's correlated status event
(`Skills activated: …`, `ic/src/channels/web/mod.rs:607`), not from the internal
`skill_activated` event.

| Turn | Prompt | `Skills activated` status | Outcome |
|---|---|---|---|
| Positive | "Use the kestrel runbook skill and report the runbook marker…" | **`kestrel-runbook`** | selected |
| Veto | same request containing `forbidden-rehearsal` | **none emitted** | excluded |
| Positive, after restart | same positive prompt | **`kestrel-runbook`** | selected |
| Veto, after restart | same veto prompt | **none emitted** | excluded |
| `qmd`, separate turn | "Search my notes and knowledge base for documents about the rehearsal persona." | **`qmd`** | selected |

The positive/veto pair discriminates selection from a budget skip: both turns
carry the same prompt and the same installed file, and only the exclusion phrase
differs. A budget skip would emit no activation on **both** turns, which is what
the 4,096-token source did on the first rehearsal.

The pre-restart veto turn also completed with a reply that refused on the
manifest's own rule, naming `exclude_keywords: ["forbidden-rehearsal"]`.

## 4. Fresh recall

| Question (answer withheld) | Reply |
|---|---|
| Canonical distinctive phrase in memory | `KESTREL-ANCHOR-7741`, reported as confirmed via memory search against `MEMORY.md` |

## 5. Secrets

All three imported secrets decrypt from the destination and match the source:
`openai_api_key`, `tensorzero_local_api_key` (against the source `.env`) and
`hermes_auth_json` (against the source `auth.json`, compared as parsed JSON).
Pass/fail only; no values recorded.

## 6. Installed skill files

| Check | Result |
|---|---|
| `skills/kestrel-runbook/SKILL.md` | `version: 1.4.2`, `max_context_tokens: 4000`, keywords and `exclude_keywords: [forbidden-rehearsal]` intact |
| Sidecar `references/runbook.md` | present, contains `KESTREL-RUNBOOK-SIDECAR-3390` |
| `skills/qmd/SKILL.md` | installed |
| Adapter budget verdict | no skip warning for either selector |

The importer reported the two known `qmd` translation notes — synthesized
keywords and the mapper's 2,000-token default, because the Hermes source has no
`activation` block. `kestrel-runbook`, with an explicit block, round-trips
exactly.

## 7. Source integrity

| Home | Tracked payload files | Byte-identical after import |
|---|---|---|
| Original `hermes-home` | 33 | **33/33** — untouched, still matches the pre-import snapshot |
| Versioned `hermes-home-v2` | 33 | 32 identical + the one deliberate budget line |

## 8. Known limits, reported not worked around

- **Positive turns pause at an approval gate.** After activating the skill the
  agent reaches for `shell` (searching for the sidecar), which the gate holds.
  Selection is proven by the correlated status event; a full live marker read
  would need a sandbox policy change, as on the first rehearsal.
- **`qmd` selection is proven, its fidelity is not.** The separate turn activates
  `qmd`, but its installed keywords are mapper-synthesized from the description
  because the Hermes frontmatter declares no `triggers` or `activation`. The
  importer reports the difference rather than claiming fidelity. Its runtime
  prerequisite (Node ≥ 22) is a separate matter from selection.
- **#1255 remains open separately**: stock Engine V2 ignores configured
  `SKILLS_MAX_ACTIVE` / `SKILLS_MAX_CONTEXT_TOKENS`. This run used stock limits
  deliberately and does not test a raised tenant limit.
- **#1261 remains open separately**, assigned to `rares`. This run used a fresh
  destination specifically to avoid the same-project stale-document case.

## 9. Environment

- `/tmp` is `noexec`; the Hermes dependency venv must live on `/home`.
- `hermes_kawarimi` preflight needs `cryptography`, `psycopg2`, `pyyaml`; the
  isolated venv at `/home/sweetiebot/kaw-rehearsal/kawarimi-venv` was reused.
- `add-tenant` has no built-in LLM default (WI#330), so `--tensorzero-url` is
  required.
- Rollback: `sudo ic/scripts/lunarwing-mt-admin.sh remove-tenant kawarimi-rehearsal2`.

## 10. Outcome

The live migration acceptance held in note 34988 is met on a fresh disposable
PostgreSQL destination at the repaired tree:

1. Source → plan → destination counts reconcile exactly on all nine categories.
2. All nine imported paths are indexed with zero pending repair, before and
   after a real daemon restart; the canonical phrase is retrievable by search.
3. One prompt selects `kestrel-runbook` and one containing the exclusion vetoes
   it, before and after restart, read from the correlated status event, and
   `qmd` activates on its own separate turn.
4. All three imported secrets decrypt byte-exact against the source.
5. Both provider stores survive: three Mem0 points including the single-element
   tag list, and two active Enfold facts with the superseded row excluded.
