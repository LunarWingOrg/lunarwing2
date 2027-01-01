# Hermes → LunarWing Kawarimi Adapter — Proposal & Implementation

**Status:** Phase 1 implemented, live-validated, and hardened · **Package:**
`hermes_kawarimi/` · **Date:** 2026-07-22 · **Reverified:** 2026-08-04

> A Kawarimi adapter that imports a Hermes agent into a LunarWing tenant.
> Read-only and live `--apply` paths are implemented and tested. A real Hermes
> home was imported on 2026-07-30 (4 memory docs, 85 conversations, 5,409
> messages, 10 secrets, and 2 settings); owner-scoped row counts, byte-identical
> secret decryption, tenant startup, and gateway health were verified before the
> throwaway tenant was removed. The rehearsal exposed that `stop-tenant` also
> stops PostgreSQL; the loader now uses an explicit `start-pg` populate window
> and cleans up owned PostgreSQL on later failures. The current seven-module
> suite passes 48 tests.

---

## 1. Problem

Hermes agents store their state mostly as markdown under `$HERMES_HOME`
(`SOUL.md`, `memories/MEMORY.md`, `memories/USER.md`) plus a SQLite `state.db`
(sessions/messages), `config.yaml`, and credentials in `.env` / `auth.json`.
LunarWing stores an agent ("tenant") in a much richer stack: a PostgreSQL DB
(`conversations`, `conversation_messages`, `memory_documents`, `settings`,
`secrets`), AES-256-GCM-encrypted secret rows keyed by `SECRETS_MASTER_KEY`, a
state dir, and env config.

We already have **Kawarimi** — LunarWing's machine-to-machine tenant migration
(`ic/scripts/export-tenant.sh` → bundle → `ic/scripts/import-tenant.sh`, wrapped
by `lunarwing_mt_onboard`). We want an analogous, **safe** path for
`hermes → lunarwingv2`.

## 2. Design decision — provision-then-populate

```
hermes agent dir ($HERMES_HOME)
   │  extract.py   (read-only)
   ▼
HermesAgentSnapshot   (neutral IR)
   │  mapper.py     (pure, deterministic uuid5)
   ▼
MappedAgent   (owner-agnostic LunarWing rows)
   │  loader.py     (--apply only)
   ▼
mt-admin add-tenant + build-tenant + install-wasm   (empty tenant)
   → start-tenant (daemon runs migrations = SCHEMA) → stop-writers (verified quiescence)
   → stop-tenant (PG stops too) → start-pg → populate live DB + encrypt secrets
   → start-tenant (if --start) else leave STAGED with PostgreSQL running
   (a libsql-local tenant skips start-pg entirely: the daemon owns the file)
```

**Rejected alternative — "Kawarimi bundle producer"** (emit a `meta.txt` +
`db.dump` + manifests + `state.tar.gz` for `import-tenant.sh`): it would require
generating a valid `pg_dump -Fc` binary archive from markdown without a live
Postgres — impractical. Provision-then-populate reuses the battle-tested mt-admin
provisioning and the exact secrets crypto while writing rows against a known,
live schema.

**Why start-then-stop to create the schema:** LunarWing creates its schema via
the daemon's refinery runner at first boot (`ic/src/app.rs` `run_migrations` +
auto-onboard). `V1__initial.sql` uses bare `CREATE TABLE` (not `IF NOT EXISTS`),
so hand-applying the SQL would collide with refinery's own run. The loader boots
the tenant once (schema created), stops the tenant, then brings PostgreSQL back
alone with `start-pg` and populates with no daemon racing. A successful staged
import deliberately leaves that PostgreSQL-only window running, matching
`import-tenant.sh`; a later import failure triggers best-effort `stop-pg`
cleanup.

**Key safety win over the bundle path:** the entire
`KAWARIMI-OWNER-SCOPE-CONTINUITY` silent-empty hazard comes from `pg_restore`
reloading foreign `user_id` scopes. Here there is **no restore** — every row is
written under the freshly-provisioned tenant's `LUNARWING_OWNER_ID` from the
start. No owner-scope rekey, no silent amnesia.

## 3. Mapping

| Hermes source | LunarWing target | Notes |
|---|---|---|
| `SOUL.md` | `memory_documents` `SOUL.md` | persona as workspace doc |
| `memories/MEMORY.md` / `USER.md` | `memory_documents` `MEMORY.md` / `USER.md` | ~1:1 |
| other `memories/*.md` | `memory_documents` `memories/<name>.md` | tree preserved |
| `config.yaml` (raw) | `memory_documents` `imported/hermes-config.json` | non-destructive reference copy |
| `config.yaml` (top-level scalars) | `settings` `hermes.<key>` | namespaced so it never clobbers LunarWing keys (`agent.*`, `sandbox.*`) |
| `state.db` `sessions` | `conversations` | `id=uuid5(session)`; `channel←source`; `user_id←owner`; `thread_id←thread_id/chat_id`; `metadata` stashes source/title/model/profile/original id |
| `state.db` `messages` | `conversation_messages` | `id=uuid5(session,msg)`; NULL content coalesced (`content` is NOT NULL) |
| `state.db` assistant row with `tool_calls` + following `tool` rows | one `conversation_messages` row with `role="tool_calls"` | folded into LunarWing's native shape (WI#1263): calls keep call/result association, prose kept in an envelope, arguments never persisted, `tool` rows retired |
| `.env` + `auth.json` | `secrets` (AES-256-GCM) | via `secrets_ops.insert_secret`; `auth.json` carried whole as `hermes_auth_json` |
| `skills/**/SKILL.md` + sidecars | `skills/<name>/` | flattened, frontmatter translated, installed on `--apply`; live acceptance pending |
| `mem0_qdrant/` (Mem0 OSS) | `memory_documents` `imported/hermes-memory/mem0/<point-id>` | one row per fact; vectors dropped (Phase 2 — done) |
| `memory_store.db` `facts` (Enfold) | `memory_documents` `imported/hermes-memory/enfold/<fact-id>` | current facts only; `hrr_vector` dropped (Phase 2 — done) |
| `kanban.db` `tasks` | `agent_jobs` (`source='hermes'`, `uuid5("kanban-task:<id>")`) | child tables → `job_events` (Phase 2 — done) |
| imported documents | `memory_chunks` + optional embeddings | full-text index on commit; vectors depend on tenant configuration |
| `<home>/workspace/**`, `--copy-dir` | `<LUNARWING_BASE_DIR>/workspace/**` | plain files; skip links and refuse collisions |
| Mem0 platform / self-hosted API | `memory_documents` `imported/hermes-memory/mem0/<id>` | scoped, bounded reads via `--mem0-api-base` |

`memory_documents.agent_id` = NULL (shared for the owner). Because
`UNIQUE(user_id, agent_id, path)` treats NULL as distinct, memory docs are
upserted on their natural key manually (UPDATE-then-INSERT) rather than
`ON CONFLICT`, keeping re-import idempotent.

## 4. Components

```
hermes_kawarimi/
├── model.py     HermesAgentSnapshot IR + Mapped* row dataclasses
├── extract.py   $HERMES_HOME -> snapshot (read-only, schema-drift tolerant)
├── mapper.py    snapshot -> MappedAgent (pure, deterministic uuid5)
├── kanban.py    <home>/kanban.db -> HermesKanbanTask IR (read-only)
├── memory_providers.py / mem0_api.py   Mem0 (disk / API) + Enfold -> ProviderFact
├── embeddings.py    chunker port + openai/ollama embedding calls
├── provider_http.py bounded provider requests without redirects
├── workspace_files.py  <home>/workspace -> <base>/workspace
├── loader.py    --apply: provision + populate live DB + secrets + files
├── wizard.py    guided flow + pre-write validation
├── config.py    ImportPlan (JSON save/resume)
├── cli.py       `inspect` + `import` (dry-run default) + `wizard`
└── *_tests.py   unit tests for every module above
```

**Reused (not reinvented):** `lunarwing_mt_onboard.secrets_ops`
(`insert_secret`, `parse_tenant_env`, AES-256-GCM + HKDF-SHA256 matching the Rust
runtime), `lunarwing_mt_onboard.provisioner` (mt-admin wrappers, `PhaseResult`),
`lunarwing_mt_onboard.config.TenantConfig.validate_name`.

## 5. Safety & guardrails

- **Dry-run default.** Tenant writes require `--apply` on this invocation;
  `--start` and saving a plan are separate choices.
  The live path (psycopg2/root) is imported lazily so dry-run needs neither.
- **Owner-scope continuity is inherent** (all rows minted under the tenant owner).
- **Managed imports need a deliberately provisioned backend.** mt-admin
  provisions PostgreSQL by default and libSQL on request
  (`add-tenant --database-backend libsql-local`). The importer accepts
  `libsql`, `turso` and `sqlite` only with the local provisioning marker.
  Unknown backends and `LIBSQL_URL` replicas are refused before population,
  including on reuse. Every tenant env value is read raw, like
  `optional_env` — case is normalized, padding is not — so the importer never
  classifies or opens a target the daemon would reject or not read.
  `hermes_kawarimi/libsql_path.py` owns the classification and the list of open
  prerequisites, so the refusal stays fail-closed and its reason shrinks as
  prerequisites land — provisioning and the writer have landed, the remote
  replica and live verification have not.
- **Secrets never on argv**; reuse the runtime-matching crypto; secret names
  validated (`^[a-zA-Z0-9_/-]+$`).
- **Idempotent** re-import: deterministic `uuid5` + `ON CONFLICT DO UPDATE`
  (conversations/messages/settings) and natural-key upsert (memory docs);
  `--force` to reuse a tenant name.
- Hermes markdown is untrusted content, stored as **data**, never executed.
- Refuses if the tenant already exists in `/etc/lunarwing/ports.json` unless
  `--force`.

## 6. Verification

- **Unit (no root/DB) — passing:**
  `python3 -m unittest hermes_kawarimi.model_tests hermes_kawarimi.extract_tests hermes_kawarimi.mapper_tests hermes_kawarimi.config_tests hermes_kawarimi.loader_tests hermes_kawarimi.loader_populate_tests hermes_kawarimi.cli_tests`
  (48 tests on 2026-08-04).
- **Dry-run — smoke-tested:** `inspect` and `import` (without `--apply`) render a
  correct migration report against a synthetic `$HERMES_HOME` and write nothing.
- **End-to-end — passed on 2026-07-30:** imported a real running Hermes home into
  throwaway tenant `hermes`; verified all mapped row counts under
  `LUNARWING_OWNER_ID`, byte-identical decryption of one imported secret, tenant
  startup, and HTTP agent status. The tenant was then stopped and later removed.
  Repeat rehearsals should still use a throwaway tenant and the normal
  `remove-tenant` rollback path.

## 7. Phasing

- **Phase 1 — DONE:** package scaffold, extractor, mapper, loader, `ImportPlan`,
  CLI (`inspect` + dry-run/apply `import`), unit tests, docs.
- **Phase 1 review hardening (v0.2.0) — DONE:** addressed all 6 concerns from
  `docs/ops/history/v2.0.3.0/KUMOGAKURE_REVIEW.md`:
  1. Documented the agent_id=NULL upsert assumption in `_populate` (comment).
  2. Verified `secrets_ops.insert_secret` is already an upsert (ON CONFLICT
     DO UPDATE) — no code change needed, added clarifying docstring.
  3. Made `_SCHEMA_WAIT_SECONDS` configurable via `KAWARIMI_SCHEMA_WAIT_SECONDS`
     env var (default 90, tunable for slow hosts).
  4. Removed the dead `auto_yes` field from `ImportPlan`.
  5. Wired `with_toolchains` into `build-tenant` args (it belongs there, not
     `add-tenant`). `with_vision` fails closed in preflight (mt-admin has no
     such flag — vision provisioning is manual post-import).
  6. `_message_content` coalescing is correct for v1 (NOT NULL constraint).
  Added `config_tests.py` (7 tests) and `loader_tests.py` (11 tests) covering
  the new wiring. Total: 30 unit tests, all passing.
- **Phase 2 — skill installation:** Hermes `skills/` → LunarWing `skills/<name>/`,
  flattened and frontmatter-translated, then installed by `skills_install.py` on
  `--apply`. Duplicate destinations are rejected before any write, symlinked
  ancestors are refused before `mkdir`, the publish is an atomic swap through a
  sibling backup rename, and each installed file is re-read and compared with the
  **original Hermes frontmatter** (not the mapped text) by a Python port of
  `score_skill` when source frontmatter is available. The adapter checks the
  installed prompt against the registry's discovery limit, then reports budget
  skips separately for the configured native selector and stock Engine V2.
  Because selection reads `SKILL.md` alone, the file half is checked separately:
  a carried sidecar that is missing or changed on disk, a file this import did
  not write, and each source file the write path cannot carry (empty,
  non-UTF-8, oversized — with the reason) are reported per installed skill.
  That is still a file comparison: it does not prove a live tenant selected or
  executed the skill.
- **Phase 2 — memory providers (done):** Mem0 OSS (local Qdrant) and Enfold
  (`memory_store.db`) facts → one `memory_documents` row each, read by
  `memory_providers.py`. Qdrant points are decoded with a restricted opcode
  reader, never `pickle.load`, and every provider path is confined to the Hermes
  home before it is opened.
- **Phase 2 — kanban (done):** `kanban.db` cards → `agent_jobs` with
  `source='hermes'` (never `direct`/`sandbox`, so an imported card is inert
  history rather than work the scheduler would try to run), and every child
  table — comments, runs, events, attachments, notify subs, links — as
  `job_events` rows, replaced wholesale on re-import. An unknown or empty card
  status imports as terminal `failed` history with a report warning instead of
  falling back to active `pending`, the gateway treats every `source='hermes'`
  row as read-only (no prompt/cancel/restart, whatever its state), and the
  daemon's status parser quarantines unrecognised DB statuses as terminal
  `failed` (WI#1326).
- **Phase 2 — indexing:** PostgreSQL commits `memory_chunks` and `indexed_at`
  with the document, making full-text search available immediately. Managed
  tenants default to NULL vectors for runtime backfill once embeddings are
  enabled. Explicit tenant env settings can enable import-time embeddings.
  Invalid vectors and provider failures leave NULL vectors with a warning.
  Provider validation is all-or-nothing per call: one short vector or one
  invalid component fails the whole response, so the document gets no vectors
  rather than the good ones — distinct from the writer's per-vector guard
  against the tenant's index.
- **Phase 2 — libSQL (local path implemented, #1318 task 1 partial):** mt-admin
  provisions a libSQL-local tenant on request: `add-tenant --database-backend
  libsql-local` records the choice in the port registry, the env render writes
  `DATABASE_BACKEND=libsql`, `LIBSQL_PATH=<state dir>/lunarwing.db` and
  `LUNARWING_MT_DATABASE_BACKEND=libsql-local`. There is no `DATABASE_URL`
  or PostgreSQL service dependency on either OpenRC or systemd. The daemon
  owns the file: the populate window is `stop-writers` → `stop-tenant`.
  Fresh tenants use full-text search with NULL embeddings. Enabling embeddings
  makes the daemon's vector index a prerequisite for import.
  `hermes_kawarimi/libsql_store.py` populates the tenant through the
  `libsql` driver, which maintains the runtime's `libsql_vector_idx()` index;
  it binds `N * 4` little-endian f32 bytes per non-NULL embedding, refuses a
  tenant whose usable embedding settings disagree with its vector index before
  the first write (a single mis-sized vector from a provider is left NULL
  instead of letting the index abort the import),
  inserts documents with `INSERT OR IGNORE` (the NULL-agent uniqueness is the
  expression index `idx_memory_documents_unique_path`, which no column-list
  `ON CONFLICT` can name) and checks writes through `changes()`. The final
  document per path supplies both the body and the search projection.
  Re-import refuses owner, message parent and job source conflicts. Tied tool
  exchanges reuse available `rowid` positions within native message boundaries;
  an unsafe repair rolls back the transaction. Secrets commit separately.
  `libsql_store.compare_replica` compares every column of the content tables in
  local snapshots — including message text, document scope, chunk text, vectors
  and vector index presence — so a text-only change under an unchanged id is a
  difference. A match cannot establish remote synchronization or search
  coverage. The writer's half of tenant isolation is covered offline with a
  distinct vector per owner: scope holds across 1,000 repeated scoped reads, and
  each hit is checked for document identity and content as well as owner, so a
  tied-vector tie-break is never read as a leak or as a correct answer.
  The [#1318 checklist](../../hermes_kawarimi/README.md#remaining-verification-for-1318)
  tracks the outstanding live checks, supervised skill run and cleanup on
  a dedicated throwaway tenant.
- **Remote replicas (open, #1318):** gate on `libsql-remote-replica` and use
  the configured replica connection to delegate writes to the primary.
  `LibSqlBackend::shared_db()` exposes `sync()` and `sync_until()` to pull
  frames. These calls cannot publish direct local file edits. The importer
  still needs to verify committed rows and search results independently on
  the primary and a freshly synchronized replica, then repeat after restart.
- **Phase 2 — BND-1 (low priority, #1318):** an empty imported document is
  never stamped `indexed_at`, so each identical re-import re-runs the
  `updated_at = NOW()` arm for it. Redundant write only; the projection and
  body are unchanged.
- **Phase 2 — workspace files:** `<home>/workspace` and `--copy-dir` share a
  budget and destination. The copier skips source links and known credentials,
  refuses path collisions and leaves existing tenant files and modes intact.
- **Phase 2 — wizard:** CLI flags and resumed settings seed the preview.
  Mem0 reads require consent before extraction; saving and applying require
  confirmation of the resolved plan. EOF cancels without writing.
- **Phase 2 — Mem0 API:** the operator supplies the endpoint. Platform uses
  filtered v3 POST pagination; OSS uses one scoped `top_k` request. Incomplete
  results are reported and local facts are preserved.
- **Still deferred:** Hermes `skills/` (executable) → LunarWing wasm tools;
  secret decrypt-verify in the loader; supervised verification of tenant
  skill selection and execution (#1318) — the rehearsal needs a disposable
  tenant and separate approval, and no authorized tenant was available.

## 8. Open questions

1. **Settings fidelity:** is a namespaced `hermes.<scalar>` subset + a full
   reference doc sufficient, or should we map specific Hermes keys onto
   LunarWing's own settings (`agent.name`, model, …)?
2. **Memory doc paths:** should `MEMORY.md`/`USER.md` land at the workspace root
   (current) or under an `imported/` prefix to avoid colliding with LunarWing's
   own conventions?
3. **Conversation volume:** very large `state.db` histories — import all, or add a
   `--since` / archived-session filter?
