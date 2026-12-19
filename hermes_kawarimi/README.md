# hermes_kawarimi

A **Kawarimi adapter**: import a [Hermes](../hermes-agent) agent into a LunarWing
tenant. Hermes keeps its state mostly in markdown under `$HERMES_HOME`; LunarWing
stores an agent as PostgreSQL rows + encrypted secrets + a state dir. This package
reads the former and writes the latter via **provision-then-populate**.

It is the Hermes analogue of `lunarwing_mt_onboard`'s Kawarimi machine migration
(`ic/scripts/export-tenant.sh` / `import-tenant.sh`), and reuses that package's
secrets crypto and mt-admin provisioning rather than reinventing them.

## Architecture

```
hermes agent dir ($HERMES_HOME)
   │  extract.py   (read-only)
   ▼
HermesAgentSnapshot            neutral in-memory IR
   │  mapper.py    (pure, deterministic uuid5)
   ▼
MappedAgent                    owner-agnostic LunarWing rows
   │  loader.py    (--apply only)
   ▼
mt-admin add/build/start → schema → stop-writers → stop → start-pg → populate live DB + secrets
```

**Why start-then-stop for schema:** LunarWing creates its schema via the daemon's
refinery runner at first boot (`ic/src/app.rs`), and `V1__initial.sql` uses bare
`CREATE TABLE`, so hand-applying SQL would collide. The loader boots the tenant
once to create the schema, quiesces the writers, stops the daemon, then re-ups
PostgreSQL only (`mt-admin start-pg` — `stop-tenant` stops PG too) and populates
with no daemon racing.

**Why stop-writers before stop-tenant:** on OpenRC, writer containers with a
restart policy (or a `-sup` babysitter still registered) can be respawned by the
runtime right after `stop-tenant`'s stop calls. `stop-writers` is the only
mt-admin path that additionally verifies quiescence (`tenant_writers_active`)
and fails if any writer survived, so populate can never race a live writer
(WI#133/#134).

**Owner-scope safety:** every row is written under the freshly-provisioned
tenant's `LUNARWING_OWNER_ID`, so the `KAWARIMI-OWNER-SCOPE-CONTINUITY`
silent-empty hazard (which comes from `pg_restore` reloading foreign scopes)
structurally cannot occur here — there is no restore and no rekey.

## Mapping

| Hermes source | LunarWing target |
|---|---|
| `SOUL.md`, `memories/MEMORY.md`, `memories/USER.md`, other `memories/*.md` | `memory_documents` (path + content) |
| `config.yaml` (raw) | `memory_documents` `imported/hermes-config.json` (reference copy) |
| `config.yaml` (top-level scalars) | `settings` keys `hermes.<key>` (namespaced, never clobbers LunarWing's own keys) |
| `state.db` `sessions` / `messages` | `conversations` / `conversation_messages` (deterministic `uuid5` ids) |
| `.env` + `auth.json` (credentials) | `secrets` (AES-256-GCM via `secrets_ops.insert_secret`) |
| `skills/**/SKILL.md` + sidecars | `skills/<name>/` (flattened, frontmatter translated) |
| `mem0_qdrant/` (Mem0 OSS) | `memory_documents` `imported/hermes-memory/mem0/<point-id>` |
| `memory_store.db` `facts` (Enfold) | `memory_documents` `imported/hermes-memory/enfold/<fact-id>` |

## Memory providers (Mem0, Enfold)

Hermes keeps long-term memory outside `SOUL.md`/`memories/` when
`memory.provider` is set in `config.yaml`. Both providers this adapter reads
keep their facts on disk, and an agent using one imports **none** of that
memory without this step — the markdown pass alone would look complete.

| Provider | Source on disk | Notes |
|---|---|---|
| **Mem0** | `<home>/mem0_qdrant/collection/*/storage.sqlite` (`points`) | Local Qdrant, `mode: oss` in `mem0.json` |
| **Enfold** | `<home>/memory_store.db` (`facts`) | Shared schema with the `hermes-memory-store` plugin |

**One document per fact.** Each fact becomes its own `memory_documents` row at
`imported/hermes-memory/<provider>/<source-id>`. A single concatenated file per
provider would bury every fact behind one path; LunarWing searches and chunks
per document. The path derives from the source id, so a re-import updates the
same row instead of appending a copy.

**What is not imported.** Vectors are read but never written: LunarWing
re-embeds in-runtime, from a different model (the reference home embeds with
`qwen3-embedding-4b-q8` at 2560 dims). Enfold's `hrr_vector` blob is dropped for
the same reason. Every other field the store held — `trust_score`,
`retrieval_count`, `valid_from`, Mem0's `channel`/`user_id`/`agent_id`/`role` —
survives in the row's `metadata.attributes`.

**Enfold history is not current memory.** Rows with `invalid_at` or
`superseded_by` set are skipped: they are the audit trail of facts that were
retracted, and importing them would resurrect beliefs the agent already
corrected.

**API-backed stores are reported, not skipped.** Mem0's `platform` and
self-hosted (`MEM0_HOST`) modes keep facts behind an API with no local copy, and
a non-Qdrant vector store is equally unreadable. Those produce a warning saying
the memory was *not* carried, so the report never implies a complete import.

**Reading a Qdrant point without executing it.** A point is a Python pickle, and
`pickle.load` runs whatever the stream says. A Hermes home is migration input,
not trusted code, so `memory_providers.read_pickle_safely` walks the opcode
stream against an allowlist and rebuilds only dicts, lists, tuples, sets and
scalars — `REDUCE`, bare `GLOBAL`, `INST` and friends are absent from the set,
so a hostile store fails closed. `STACK_GLOBAL`/`NEWOBJ` are allowed because a
`PointStruct` is a class instance, but the class is recorded as data and never
called. An unreadable point is counted in a warning; the rest of the collection
still imports. Both readers open their database `mode=ro` and never write to the
source.

## Skills (Phase 2 — implemented)

Hermes nests skills under category directories
(`skills/creative/volta-rp-ideas/SKILL.md`). LunarWing discovers skills with a
**single-level `read_dir`** (`ic/src/skills/registry.rs`): a directory is a skill
only when `SKILL.md` sits directly inside it. The importer therefore **flattens**
to `skills/<name>/` and drops the category level.

Frontmatter is translated between two different contracts:

| | Hermes | LunarWing |
|---|---|---|
| `name` | free-form | `^[a-zA-Z0-9][a-zA-Z0-9._-]{0,63}$` (invalid → slugified from dir name) |
| `version` | optional | default `0.0.0` |
| `description` | optional | default `""` |
| triggers | `triggers` / `trigger` / `keywords` | `activation.keywords` (≥3 bytes, ≤20) |
| vetoes | `exclude_keywords` | `activation.exclude_keywords` (≥3 bytes, ≤20) |
| tags | `tags` | `activation.tags` (≥3 bytes, ≤10) |
| gating | `prerequisites`, `required_credential_files`, `metadata.openclaw.requires` | `metadata.openclaw.requires.{bins,env,config}` |
| dropped | `author`, `license`, `platforms`, `dependencies`, ... | — |

Without an `activation` block or explicit triggers, the mapper **synthesizes**
keywords from name parts of at least three characters and up to eight distinct
alphabetic description words of at least five characters. Longer words come
first; ties keep their first occurrence in the description. Every lossy step
is reported.

**Activation length unit (WI#1178).** The minimum length for `keywords`,
`exclude_keywords` and `tags` is counted in **UTF-8 bytes**, not characters.
Both top-level fields and nested `activation` lists preserve quoted whitespace.
For example, `" é"` is three bytes, and `"非 "` vetoes `deploy 非 prod` but
allows `deploy 非常` because the trailing space is part of the match.
LunarWing's `ActivationCriteria::enforce_limits` (`ic/src/skills/mod.rs`)
compares Rust's `String::len()`, which is bytes, and the retained exclusions
feed the veto in `ic/src/skills/selector.rs`. Counting characters in the mapper
dropped entries the consumer keeps: `禁止` is two characters but six bytes, so an
explicit veto vanished before rendering, and the tag went with no warning.
Surrogate pairs are combined first, so `"\ud83c\udf19"` measures as `🌙`
(4 bytes). Every entry the limit removes is reported as
`dropped too-short entries [...] (min 3 UTF-8 bytes)` — for all three fields,
`tags` included. The caps are unchanged: 20 keywords, 20 exclusions, 10 tags.
`ab` and `ø` (2 bytes) are still dropped; `abc` is kept.

**Scalar quoting (WI#1175).** Emitted frontmatter is written for
`ic/src/skills/parser.rs`, which parses it with `serde_norway` (libyaml, YAML
1.1). A value is therefore emitted plain only when it provably loads back as
the same string — a restricted charset, no leading indicator (`- `, `? `,
`: `, `,`, `#`, ...), no YAML 1.1 boolean/null word, and a dotted version
(`1.2.3`) when it starts with a digit. Other strings are double-quoted, with
line breaks and controls escaped. Previously, the registry normalized a raw
CR to LF before parsing, so a following `---` could close the frontmatter
early and move `activation` and `metadata.openclaw.requires` into the prompt.
With NEL (U+0085), LS (U+2028) or PS (U+2029) before `---`, the parser instead
returned `InvalidYaml`, as it did for leading `- ` or `? ` in descriptions.

The mapper combines JSON-style surrogate pairs in source strings (for example,
`"\ud83c\udf19"` becomes `🌙`). LunarWing rejects separate surrogate escapes
even when PyYAML accepts them. An unpaired surrogate in a mapped field skips
that skill with a warning identifying the source. `skills_mapper_tests.py`
checks the emitted manifest against `yaml.safe_load`, including disk-backed
Unicode cases, and retains the old quoting rule as a negative control.

**Source scalar types.** With PyYAML, the extractor preserves `version: 1.10`
as the string `1.10` and keeps prerequisite names such as `ON` and `0010`
as written, including in merged mappings. `max_context_tokens` uses the
resolved numeric value both at the top level and inside `activation`, so
`0x40` and `64` give the same 64-token budget.

**Archived skills.** Dot-directories at the skills root (`.archive/`, ...) hold
retired skills and are **skipped by default** — importing them would resurrect
everything the agent ever retired. Pass `--include-archived` to take them too.

**Discovery cap.** LunarWing stops discovering after
`MAX_DISCOVERED_SKILLS = 100` per directory. The report flags an overflow
prominently, since the excess would otherwise vanish silently.

### Installation (the write path)

`--apply` writes each mapped skill to `<skills dir>/<name>/SKILL.md` plus every
sidecar — exactly the single-level layout discovery reads. The destination is
resolved the way the daemon resolves it: `SKILLS_DIR`, else
`<LUNARWING_BASE_DIR>/skills` (mt-admin sets `LUNARWING_BASE_DIR` to the tenant
state dir).

**Collisions are resolved before anything is written.** Flattening drops the
category level, so `creative/demo` and `devops/demo` can both map to
`skills/demo/`. Writing both would leave a directory holding whichever skill was
written last, so *neither* is installed and the report names both sources. The
mapper already warns about the collision at dry-run time; the installer is where
it becomes a decision.

**Each skill is staged, then published.** The tree is built in a sibling temp
directory and moved into place, so a failure never leaves a half-written skill
that discovery would load. An existing `skills/<name>/` is replaced wholesale,
so a repeat import converges on the mapped content instead of merging with what
a previous import left behind.

**The tenant daemon has to be able to read the result.** The import runs as
root and the daemon does not, so the staged tree is widened to `0755`/`0644` and
handed to the tenant account; an import that cannot give files away (a rehearsal
into a scratch dir) says so rather than leaving an unreadable install.

**Fidelity is measured, not assumed.** After installing, each `SKILL.md` is
re-read from disk and scored against the mapped source with a Python port of
`score_skill` (`ic/src/skills/selector.rs`, including the registry's 3-byte
floor and per-field caps): one message that must select the skill and one that
must not. A veto or budget lost on the way through surfaces as a warning in the
import result. This is a comparison of the emitted file and the source manifest —
it is not evidence that a running tenant selected the skill.

**Failures here are warnings, never a hard error.** By the time skills are
installed the rows are already committed; the report has to say what did not land
rather than abort a populated tenant.

## Usage

```bash
pip install -r hermes_kawarimi/requirements.txt

# Read-only: report what would migrate (no root, no DB)
python3 -m hermes_kawarimi inspect --source /path/to/hermes/home

# Dry-run import (default — prints the plan, writes nothing)
python3 -m hermes_kawarimi import --source /path/to/hermes/home --tenant kageho

# Execute (root on a LunarWing host): provision + populate, leave STAGED
sudo python3 -m hermes_kawarimi import --source /path/to/hermes/home \
  --tenant kageho --apply

# Execute and start the tenant
sudo python3 -m hermes_kawarimi import --source /path/to/hermes/home \
  --tenant kageho --apply --start
```

`--source` defaults to `$HERMES_HOME`, then `~/.hermes` (matching Hermes' own
resolution). Import flags: `--apply`, `--start`, `--force` (reuse an existing
tenant name), `--with-pebble/--with-opencode/--with-kimi`, `--with-toolchains`
(build-tenant only), `--docker-group`,
`--tensorzero-url`, `--llm-model`, `--save FILE` / `--resume FILE`.

## Module layout

```
hermes_kawarimi/
├── model.py        # HermesAgentSnapshot IR + Mapped* row dataclasses
├── extract.py      # $HERMES_HOME -> snapshot (read-only)
├── memory_providers.py  # Mem0 / Enfold stores -> ProviderFact (read-only)
├── skills_extract.py  # <home>/skills -> HermesSkill IR (read-only)
├── skills_mapper.py   # HermesSkill -> MappedSkill (flatten + translate)
├── skills_install.py  # MappedSkill -> <skills dir>/<name>/ + fidelity check
├── mapper.py       # snapshot -> MappedAgent (pure, deterministic)
├── loader.py       # --apply: provision + populate live DB + secrets + skills
├── config.py       # ImportPlan (JSON save/resume)
├── cli.py          # `inspect` + `import`
├── model_tests.py / extract_tests.py / mapper_tests.py
├── skills_extract_tests.py / skills_mapper_tests.py / skills_install_tests.py
├── memory_providers_tests.py
├── config_tests.py / loader_tests.py / loader_populate_tests.py
├── cli_tests.py
└── requirements.txt
```

## Testing

```bash
# Unit tests (no root, no DB) — all eleven modules
python3 -m unittest hermes_kawarimi.model_tests \
  hermes_kawarimi.extract_tests hermes_kawarimi.mapper_tests \
  hermes_kawarimi.skills_extract_tests hermes_kawarimi.skills_mapper_tests \
  hermes_kawarimi.skills_install_tests hermes_kawarimi.memory_providers_tests \
  hermes_kawarimi.config_tests hermes_kawarimi.loader_tests \
  hermes_kawarimi.loader_populate_tests hermes_kawarimi.cli_tests
```

`loader_tests` / `loader_populate_tests` cover preflight, plan->argv wiring,
and the populate SQL with fakes; `skills_install_tests` covers the write path
against a real temp directory (collision rejection, idempotency, modes, path
escapes) plus the selection-fidelity comparison; only true live writes (real DB
+ mt-admin) are deferred to host rehearsal.

The live `--apply` path is validated on a LunarWing host with root + container
runtime (mirrors the KAWARIMI rehearsal): after import, rows exist under
`LUNARWING_OWNER_ID` and a stored secret decrypts. Rollback:
`sudo lunarwing-mt-admin.sh remove-tenant <tenant>`.

`--apply` needs `psycopg2` + `cryptography` importable by **root's** python.
Keep them out of the system interpreter: create an isolated venv and invoke it
with sudo from the repo root (CWD puts both packages on `sys.path`):

```bash
python3 -m venv .venv-kawarimi
.venv-kawarimi/bin/pip install -r hermes_kawarimi/requirements.txt
sudo .venv-kawarimi/bin/python3 -m hermes_kawarimi import \
  --source /path/to/hermes/home --tenant kageho --apply
```

## Tuning

- `KAWARIMI_SCHEMA_WAIT_SECONDS` — how long `loader._wait_for_schema` polls
  for the `memory_documents` sentinel table after the first tenant boot
  (default 90s; raise it on slow hosts with cold first-boot migrations or
  container pulls).

## Scope

**v1 (Phase 1):** memory markdown, conversations/messages, credentials, curated
settings; PostgreSQL only (fails closed on libsql, matching Kawarimi).

**Phase 2 (skills — DONE):** Hermes `skills/` → LunarWing `skills/<name>/`
(flattened, frontmatter translated, sidecars carried, installed on `--apply`
with a source-vs-installed selection check).

**Phase 2 (memory providers — DONE):** Mem0 OSS (local Qdrant) and Enfold
(`memory_store.db`) facts → one `memory_documents` row each.

**Phase 2 (remaining):** `kanban.db` → `agent_jobs`; `memory_chunks` embeddings
(regenerated in-runtime); libsql tenants; state-dir/workspace file copy; an
interactive wizard; Mem0 platform / self-hosted API stores (no local copy to
read). See `docs/proposals/HERMES-KAWARIMI-ADAPTER.md`.

## Known limits

- **Mem0 API modes are not importable.** `platform` and self-hosted
  (`MEM0_HOST`) keep facts behind an API. The import reports the gap rather
  than silently carrying nothing; exporting those stores is separate work.
- **Embeddings are regenerated, not carried.** Source vectors are incompatible
  with LunarWing's embedding model, so imported facts are searchable only after
  the runtime re-embeds them.
- **The selection check is a file comparison.** `skills_install.verify_selection`
  compares the emitted manifest with the installed one. It does not prove a
  live tenant selected a skill; that still needs a tenant rehearsal.
- **Provider reads are slow on large stores.** Decoding every Qdrant point is
  linear in the collection (about 8s for 7,000 points on the reference host).

