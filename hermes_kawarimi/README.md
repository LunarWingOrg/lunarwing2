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

**Known gap — version is read as a resolved YAML value.** `skills_extract.parse_frontmatter`
loads the *source* frontmatter with `yaml.safe_load`, so an unquoted source
`version: 1.10` arrives as the float `1.1` and is emitted as `1.1` (quoting on
the write side cannot recover the lost digit). Only a quoted source
`version: '1.10'` survives; `1.2.3` is unaffected. Fixing it means preserving
the source scalar as text at load time — tracked separately from WI#1175.

**Archived skills.** Dot-directories at the skills root (`.archive/`, ...) hold
retired skills and are **skipped by default** — importing them would resurrect
everything the agent ever retired. Pass `--include-archived` to take them too.

**Discovery cap.** LunarWing stops discovering after
`MAX_DISCOVERED_SKILLS = 100` per directory. The report flags an overflow
prominently, since the excess would otherwise vanish silently.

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
├── skills_extract.py  # <home>/skills -> HermesSkill IR (read-only)
├── skills_mapper.py   # HermesSkill -> MappedSkill (flatten + translate)
├── mapper.py       # snapshot -> MappedAgent (pure, deterministic)
├── loader.py       # --apply: provision + populate live DB + secrets
├── config.py       # ImportPlan (JSON save/resume)
├── cli.py          # `inspect` + `import`
├── model_tests.py / extract_tests.py / mapper_tests.py
├── skills_extract_tests.py / skills_mapper_tests.py
├── config_tests.py / loader_tests.py / loader_populate_tests.py
├── cli_tests.py
└── requirements.txt
```

## Testing

```bash
# Unit tests (no root, no DB) — all nine modules
python3 -m unittest hermes_kawarimi.model_tests \
  hermes_kawarimi.extract_tests hermes_kawarimi.mapper_tests \
  hermes_kawarimi.skills_extract_tests hermes_kawarimi.skills_mapper_tests \
  hermes_kawarimi.config_tests hermes_kawarimi.loader_tests \
  hermes_kawarimi.loader_populate_tests hermes_kawarimi.cli_tests
```

`loader_tests` / `loader_populate_tests` cover preflight, plan->argv wiring,
and the populate SQL with fakes; only true live writes (real DB + mt-admin)
are deferred to host rehearsal.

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
(flattened, frontmatter translated, sidecars carried).

**Phase 2 (remaining):** `kanban.db` → `agent_jobs`; `memory_chunks` embeddings
(regenerated in-runtime); libsql tenants; state-dir/workspace file copy; an
interactive wizard; the loader write path for skills. See
`docs/proposals/HERMES-KAWARIMI-ADAPTER.md`.
