# hermes_kawarimi

A **Kawarimi adapter**: import a Hermes agent into a LunarWing
tenant. Hermes keeps its state mostly in markdown under `$HERMES_HOME`. The
adapter provisions a LunarWing tenant, then imports rows, encrypted secrets
and files. PostgreSQL is the default; `--database-backend libsql-local`
selects an embedded database.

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
mt-admin add/build/start → schema → stop-writers → stop-tenant
   ├─ PostgreSQL   → start-pg → populate rows and secrets
   └─ libsql-local → populate rows and secrets in the tenant file
```

**Why start-then-stop for schema:** the daemon runs the selected backend's
migrations at first boot. The loader waits for the schema, quiesces the
writers and stops the tenant. Only PostgreSQL needs a separate service
running during population.

**Why stop-writers before stop-tenant:** on OpenRC, writer containers with a
restart policy (or a `-sup` babysitter still registered) can be respawned by the
runtime during shutdown. `stop-writers` checks for surviving writers
(`tenant_writers_active`). `stop-tenant` repeats that check before the
loader proceeds to population (WI#133/#134/#137).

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
| `state.db` assistant row with `tool_calls` + matched `tool` rows | one `conversation_messages` row with `role="tool_calls"` (see below) |
| `.env` + `auth.json` (credentials) | `secrets` (AES-256-GCM via `secrets_ops.insert_secret`) |
| Flat or categorised `SKILL.md` + collected nonempty UTF-8 sidecars | `skills/<name>/` (flattened, frontmatter translated) |
| `mem0_qdrant/` (Mem0 OSS) | `memory_documents` `imported/hermes-memory/mem0/<point-id>` |
| `memory_store.db` `facts` (Enfold) | `memory_documents` `imported/hermes-memory/enfold/<fact-id>` |
| Mem0 platform / self-hosted API (`--mem0-api-base`) | `memory_documents` `imported/hermes-memory/mem0/<id>` |
| `kanban.db` `tasks` | `agent_jobs` (`source='hermes'`, deterministic `uuid5`) |
| `kanban.db` comments / runs / events / attachments / notify subs / links | `job_events` (one row per source row) |
| `cron/jobs.json`, `config.yaml` `mcp_servers:`, `pastes/`, `image_cache/`, `audio_cache/`, `hooks/`, `plugin-data/` | [What stays behind](#what-stays-behind-wi1324) lists counts and manual steps |
| imported documents | `memory_chunks` for immediate full-text search; vectors when configured |
| `<home>/workspace/**`, `--copy-dir` | `<LUNARWING_BASE_DIR>/workspace/**` (plain files) |

## Imported tool calls (WI#1263)

Hermes records a turn that calls tools as an **assistant row whose `tool_calls`
column holds the call list**, followed by one **`tool` row per result**.
LunarWing's durable shape is different: one `role="tool_calls"` row holding a
JSON array of call summaries, followed by the assistant row that carries the
final answer (`ic/src/agent/thread_ops.rs::persist_tool_calls`).

Copying source rows one-for-one lost the call: the old mapper coalesced
`content` **or** `tool_calls` into the single `conversation_messages.content`
column, so a call-only row surfaced its raw call JSON as a second assistant
reply, a mixed prose+call row dropped the call entirely, and the `tool` rows
never reached the chat view at all. `tool_transcript.py` folds a session into
LunarWing's own shape instead:

| Source rows | Written rows |
|---|---|
| assistant row with named calls (with or without prose) | one `tool_calls` row, keyed by the calling row's source id |
| unsupported call with prose | `tool_calls` row with `{"calls": [], "assistant_text": "..."}` |
| matched, nonempty `tool` result | folded into the call as `result` / `result_preview` |
| unmatched or ambiguous nonempty result | retained under its source id as an inert `tool` row, excluded from chat and model context |
| missing or empty result | `result_missing: true` on the affected call; no result row written |
| assistant row with the final answer | unchanged `assistant` row |

* **Matching stops at the next non-tool message.** Only the consecutive
  results immediately after a calling assistant message belong to that batch.
  Explicit ids must match and any supplied name must agree. For older sources
  without result ids, a unique name can identify a remaining call. With no
  labels, the importer accepts a complete positional sequence (including
  nameless slots) or a single remaining pair. Ambiguous results stay separate.
* **Call arguments are not persisted.** LunarWing's own writer does not store
  them either; imported rows must not widen that. `call_id` is a port of
  `llm::generate_tool_call_id` (9 base-62 chars), because imported rows are
  replayed into provider context and some providers reject other id shapes.
  Matched results follow the native truncation budgets (500-byte preview,
  1000-byte head+tail result). Unassociated results retain their original
  content for repair.
* **Prose alongside a call is preserved**, in an envelope
  `{"calls": [...], "assistant_text": "..."}`. The gateway places the first
  batch's text on the turn and later preambles on the first call of each
  batch. Chat and restored model context show each text before its own calls,
  followed by one final answer. Native rows keep the bare array.
  If a declaration is unreadable, its prose stays before the next batch or
  final answer. It declares no tools and cannot complete the turn. A valid
  empty call list on an ordinary answer with no tool rows stays an answer.
* **Unavailable output** is labelled “result unavailable” in chat. Restored
  context pairs the call with “Tool result unavailable in imported history.”
  Native calls without the marker keep their existing behavior.
* **Unsupported shapes are reported, never silently dropped**: invalid JSON, a
  non-array payload, a call entry with no usable name, a result with no
  matching call, or a missing or blank result. Warnings identify the session,
  source message and, where applicable, call position without arguments or
  result values.

### Already imported rows

Existing rows change only on re-import. Keep a backup and the original Hermes
source. Reusing a tenant name requires `--force` and can overwrite later changes
to documents, conversations, messages, settings and same-named secrets.

The loader uses stable source-derived ids. In one transaction it updates
supported calling rows and removes the separate result rows whose
output was folded. For malformed or entirely nameless calls it keeps any
assistant prose. **If there is no usable call and no prose, re-import deletes
the previous raw assistant row** to keep call arguments out of chat. Nonempty
unassociated results remain stored under their own ids. A blank result leaves
any previous separate result row untouched. After correcting the source, a
subsequent import can associate the output and retire that separate row.

When timestamps tie, Hermes orders messages by source id. PostgreSQL uses
`write_order` (migration V29) and libSQL uses `rowid`. Before writing
tied calls or results, the loader records the existing order, including native
messages. A repaired call stays with its exchange, even when a later native
question has the same timestamp. If an earlier repair displaced the answer, re-import
uses the source question and call sequence to bring it back. The loader
reuses slots freed by consumed results or shifts imported rows to make room
on the original question's side of the native message. UUIDs,
timestamps and native message positions stay unchanged. If there is no
room between those neighbors, the import reports the conflict and rolls
back the database transaction. Check the source timestamps before retrying.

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

**What is not imported.** Vectors are read but never written: the source model
differs from LunarWing's (the reference home embeds with
`qwen3-embedding-4b-q8` at 2560 dims). The target tenant supplies the embedding
model — see [memory_chunks and embeddings](#memory_chunks-and-embeddings).
Enfold's `hrr_vector` blob is dropped for the same reason. Every other field the
store held — `trust_score`, `retrieval_count`, `valid_from`, Mem0's
`channel`/`user_id`/`agent_id`/`role` — survives in the row's
`metadata.attributes`.

**Enfold history is not current memory.** Rows with `invalid_at` or
`superseded_by` set are skipped: they are the audit trail of facts that were
retracted, and importing them would resurrect beliefs the agent already
corrected. Each predicate is built only when its column exists, so a store that
carries just one of the two is still filtered by it, and a store that carries
neither is read whole rather than failing the query.

**API-backed stores are reported, not skipped.** Mem0's `platform` and
self-hosted (`MEM0_HOST`) modes keep facts behind an API with no local copy, and
a non-Qdrant vector store is equally unreadable. Those produce a warning saying
the memory was *not* carried, so the report never implies a complete import —
unless the operator names an endpoint with `--mem0-api-base`, which reads them
over HTTP (see [Mem0 platform / self-hosted API](#mem0-platform--self-hosted-api)).

**Provider paths are confined to the home.** `--apply` runs as root and a
Hermes home is untrusted input, so `mem0.json`'s
`oss.vector_store.config.path` and `config.yaml`'s `plugins.<any>.db_path` are
resolved and then checked against `home.resolve()`: an absolute path, a `../`
escape, or a symlink pointing outside the home is **refused** and reported as a
warning instead of read. `~/` resolves inside the Hermes home — never to
`Path.home()`, which is root's own home under `sudo`. SQLite URIs percent-encode
the path, so a directory containing `?` or `#` cannot redirect the open to a
different file.

**Reading a Qdrant point without executing it.** A point is a Python pickle, and
`pickle.load` runs whatever the stream says. A Hermes home is migration input,
not trusted code, so `memory_providers.read_pickle_safely` walks the opcode
stream against an allowlist and rebuilds only dicts, lists, tuples, sets and
scalars — `REDUCE`, `INST`, `OBJ` and friends are absent from the set, so a
hostile store fails closed. `STACK_GLOBAL`/`GLOBAL`/`NEWOBJ` are allowed because
a `PointStruct` is a class instance, but the class is recorded as data and never
called: only `uuid.UUID` (a Qdrant id column) is reconstructed, via
`object.__new__`, and everything else becomes a plain dict. `BUILD` applies both
state shapes (the `__dict__` mapping and the `(dict_state, slot_state)` pair a
`__slots__` class pickles), `POP`/`POP_MARK` really pop, and a stack underflow or
a wrong-typed container target raises `UnsafePickleError`. `SETITEM` and
`APPEND` both take the target **after** popping their operands — reading
`stack[-1]` first would resolve the receiver to the operand instead of the
container. That matters for `APPEND` in particular: CPython emits
`EMPTY_LIST, <value>, APPEND` for a **one-element list** and only uses the
`APPENDS` bulk path for two or more, so a single-tag Mem0 point is the common
case, not an edge case. An unreadable point
is counted in a warning; the rest of the collection still imports. Both readers
open their database `mode=ro` and never write to the source.

## Kanban board → agent_jobs

Hermes' multi-agent task board lives in `<home>/kanban.db`. LunarWing has no
board, but `agent_jobs` is its durable record of a unit of agent work, so each
card becomes one job and everything hanging off the card becomes `job_events`:

| Source | Target |
|---|---|
| `tasks` | `agent_jobs` (`id = uuid5("kanban-task:<task-id>")`, `source = 'hermes'`) |
| `task_comments` / `task_runs` / `task_events` / `task_attachments` / `kanban_notify_subs` | one `job_events` row each (`hermes_comment`, `hermes_run`, …) |
| `task_links` | `hermes_link_parent` / `hermes_link_child` events |
| every other card column | the job's own `hermes_task` event (`data.extra` for unmodelled columns) |

**`source='hermes'`, never `'direct'`.** The runtime lists `source='direct'`
jobs as live agent work and `source='sandbox'` jobs as sandbox work. A
`direct` row would put a card with no scheduler runtime behind a live job id:
cancelling it fails with "no active scheduler runtime", restarting it tries to
dispatch a worker for work that was never LunarWing's, and a `pending` or
`in_progress` card would look schedulable forever. Imported cards are history —
visible to `get_job` (the job detail view) and to job analytics, inert to the
scheduler. The gateway enforces that rule independently of the stored status:
for a `source='hermes'` row the detail view offers no prompt or restart
controls and prompt/cancel/restart are rejected with 409, even if the card was
imported as `pending` or `in_progress` (WI#1326).

**Statuses collapse onto LunarWing's state machine**, which has no
triage/review/blocked: `triage`/`todo`/`scheduled`/`ready` → `pending`,
`running` → `in_progress`, `blocked` → `stuck`, `review`/`done` →
`completed`, `archived` → `cancelled`. An unknown status — or an empty one —
is never mapped to an active state: it imports as terminal `failed` history
and the report carries a warning naming the card (`kanban: task <id>:
unknown status ...`). Pending, InProgress and Stuck are live states in the
daemon, so a fallback to `pending` would turn a newer-schema or tampered card
into a promptable, un-cancellable job with no scheduler runtime behind it
(WI#1326). `success` is set only for a card that has finished (true for
`completed`, false for `failed`/`cancelled`/`stuck`) and stays NULL while a
card is open — a NULL reads as "not yet decided", which is what the source
means. The original status is always in the job's `hermes_task` event.

**The event trail is replaced, not appended.** A re-import deletes the job's
`job_events` rows and rewrites them, so repeating an import cannot duplicate a
board's history. The reader asks SQLite for at most one row beyond each limit:
100,000 tasks and 1,000 rows per child table or link direction per task. Check
the report for truncation before accepting the migration.

## memory_chunks and embeddings

The importer rebuilds full-text chunks for new, changed or stale searchable
documents. It commits the chunks and `indexed_at` together. Full-text search
works immediately, even with NULL embeddings. An identical indexed re-import
keeps the existing chunks. Internal engine runtime and mission paths are excluded.

**Managed default:** mt-admin renders a tenant without embedding settings. The importer reads only the provisioned tenant environment. It
enables embeddings for `true`, `1`, `yes` or `on`, ignoring case and surrounding
whitespace. Otherwise it makes no embedding requests. Configure the
tenant's embedding provider and model for runtime backfill, including when
settings or credentials are stored in the database or require the LunarWing
Cloud session. Startup processes up to 100 missing vectors per backfill pass.
Large imports may need multiple passes before vector search covers every chunk.

If the provisioned env explicitly enables embeddings, the importer uses
`EMBEDDING_MODEL` and `EMBEDDING_DIMENSION` (inferred for known models, e.g.
384 for `all-minilm`). OpenAI and OpenAI-compatible endpoints receive
`POST {EMBEDDING_BASE_URL}/v1/embeddings` with `OPENAI_API_KEY`. Ollama
receives JSON at `POST {OLLAMA_BASE_URL}/api/embed` without that credential.
Missing credentials, provider errors, malformed vectors and dimension mismatches
produce warnings and leave NULL vectors for backfill.

**Provider validation is all-or-nothing per call.** One response is validated
as a unit: the vector count must match the inputs, every vector must have
exactly `EMBEDDING_DIMENSION` components, and every component must be a finite
in-range number. The first failure raises, so a document whose middle vector is
short gets **0 of N** embeddings and one warning — the good vectors of a partly
bad response are never returned — and the next document is unaffected. This is
distinct from the per-vector guard in `libsql_store._vector_blob`, which drops a
single mis-sized vector against the tenant's index and keeps the rest. Stubbing
`embed_batch` bypasses `_check_vectors` entirely and will not reproduce this.
A *configured* mismatch (the importer's own `EMBEDDING_DIMENSION` disagreeing
with the tenant's index) is refused before any request or write, by
`libsql_store._check_vector_index`.

## libSQL tenants

**Local imports.** A managed `--apply` import uses PostgreSQL by default.
`--database-backend libsql-local` tells mt-admin to provision an embedded
database. The importer accepts `DATABASE_BACKEND=libsql` and the runtime
aliases `turso` and `sqlite` (case-insensitively, like the runtime) only with
the `libsql-local` provisioning marker: the marker decides, not the spelling.
A nonempty `LIBSQL_URL` always refuses population, even with `--force`.
`hermes_kawarimi/libsql_path.py` classifies the tenant
environment, lists missing prerequisites and reports differences in embedding
settings. `libsql_path_tests.py` checks PostgreSQL acceptance, acceptance of a
provisioned local tenant and refusal of everything else.

**Values are read raw, like the daemon's.** `optional_env`
(`ic/src/config/helpers.rs`) skips an *empty* value and never trims, and
`DatabaseBackend::from_str` only lowercases. So classification lowercases
without trimming: a padded `DATABASE_BACKEND` is a spelling the runtime rejects
at startup and stays refused, a whitespace-only `LIBSQL_URL` is still a replica
request (`libsql_url.is_some()` then demands a token), and `LIBSQL_PATH`,
`LUNARWING_BASE_DIR` and `SKILLS_DIR` are used verbatim so the importer opens
the file the daemon opens. An empty or absent `DATABASE_BACKEND` is the
runtime's own default (PostgreSQL); a whitespace-only one is a daemon startup
error, not that default. The provisioning marker still tolerates padding: no
runtime code reads it, so it cannot make the two sides disagree.

The env-level assessment never decides a dimension outcome for a provisioned
tenant — the writer does. A **configured** mismatch (the importer's usable
settings disagree with the dimension the migration resolves) refuses the tenant
before its first write; an individual mis-sized vector returned by a provider
is left NULL with a warning for the runtime backfill. PostgreSQL stays strict
in the other direction: only the canonical `postgres` spelling is populated.

The local path has fixture coverage. [Live verification](#remaining-verification-for-1318)
on a dedicated tenant and remote replica support remain open under #1318.

### 1. Provisioning — `add-tenant --database-backend libsql-local`

`ic/scripts/lunarwing-mt-admin.sh` accepts `--database-backend
{postgres,libsql-local}` on `add-tenant` and `add-tenants`, and refuses anything
else before any tenant state exists. The choice is recorded in the port
registry (`database_backend`), which is what every later read uses:

- `ic/scripts/mt-admin-lib/06-env-generation.sh` renders
  `DATABASE_BACKEND=libsql`, `LIBSQL_PATH=<state dir>/lunarwing.db`
  (`ic/src/config/database.rs::default_libsql_path` uses
  `LUNARWING_BASE_DIR/lunarwing.db`), no `DATABASE_URL`, no PostgreSQL password
  and no `LIBSQL_URL` / `LIBSQL_AUTH_TOKEN`;
- the same file writes `LUNARWING_MT_DATABASE_BACKEND=libsql-local`. That marker
  is the importer's only proof that the tenant was provisioned for libSQL: a
  libSQL env without it is classified `unknown` and stays refused, so an
  unexpected backend is never populated;
- OpenRC omits the PostgreSQL init script, supervisor, daemon dependencies and
  boot registration. The systemd user unit omits PostgreSQL from `Requires=`
  and `After=` even on a host with Quadlet support;
- `ic/scripts/mt-admin-lib/11-postgres.sh` short-circuits every PostgreSQL
  lifecycle verb for such a tenant (`start-pg`, `stop-pg`, reset, image status)
  and refuses the ones that would otherwise report a result they cannot
  produce (`rotate-pg-password`, `backup`, `restore`, `tenant psql`, image
  refresh). `status` prints the backend and whether the database file exists;
- `mt-admin database-backend <name>` prints the recorded choice.

**No libSQL quiesce verb is needed.** The daemon owns the database file, so the
populate window is `stop-writers` → `stop-tenant` and nothing else: with the
tenant stopped nothing can write to the file, and there is no separate service
to bring back up. `loader.py` therefore issues no `start-pg` for a libSQL tenant
and never owns a database it would have to stop.

A tenant's backend cannot be changed after allocation. Pass the same backend
when resuming `add-tenant`. A different choice stops provisioning before
changes to channel, proxy or worker selection, account creation or env writes.
Existing tenants without a `database_backend` field continue to use PostgreSQL.

For `--force` reuse, `loader.preflight` checks the existing environment and
refuses an unprovisioned libSQL env **before** provisioning. The loader also
checks the rendered environment after provisioning, before starting the daemon,
and requires the `libsql` driver up front for a libSQL plan.

### 2. Writes — the vector-index-compatible writer (`libsql_store.py`)

`LibSqlBackend::run_migrations` (`ic/src/db/libsql/mod.rs`) calls
`workspace::resolve_embedding_dimension` before persisted settings are available.
The migration reads the raw environment values without trimming whitespace:

1. `EMBEDDING_ENABLED` must be `true` (ASCII case-insensitive) or `1`.
   Otherwise the migration skips vector index setup. The importer also accepts
   `yes` and `on`. The assessment flags that difference and skips dimension
   diagnostics when both sides disable embeddings.
2. A positive `EMBEDDING_DIMENSION` that parses as Rust `usize` takes precedence:
   optional `+`, ASCII decimal digits, within the host's unsigned pointer range.
   Zero, negative values, overflow and invalid syntax fall back to the default
   for the exact `EMBEDDING_MODEL` name. The importer skips embedding for a
   non-positive dimension. Python also accepts `3_84` as 384, while the
   migration falls back to 1024 for `mxbai-embed-large`.
3. `ensure_vector_index` (`ic/src/db/libsql/workspace.rs:121–126`) checks
   `1..=65536` **after** resolution. For example, 65537 parses successfully
   and then fails index setup.

When the stored dimension changes, `ensure_vector_index` rebuilds
`memory_chunks` with `embedding F32_BLOB(N)` and creates
`idx_memory_chunks_embedding ON memory_chunks(libsql_vector_idx(embedding))`.
Vector search uses this index via `vector_top_k`; when the index is absent,
search falls back to full text.

On a fresh managed tenant, embeddings are disabled. The importer writes
searchable full-text chunks with NULL embeddings. When embeddings are enabled
the managed import requires the daemon's vector index, even if the provider
is temporarily unavailable. `libsql_store.py` keeps that index valid:

- every non-NULL embedding is bound as `N * 4` little-endian f32 bytes
  (`f32_blob`), matching `insert_chunk` and `replace_chunks`. A vector whose
  dimension differs from the tenant's index is **not** written: the index would
  reject it and abort the whole transaction, so the chunk is left NULL with a
  warning, which is the state the runtime backfill understands;
- writes go through the `libsql` driver (declared in `requirements.txt`, pinned
  in `.gitlab/requirements/python-tests.txt`). Python's standard `sqlite3`
  has no `libsql_vector_idx()`, so it cannot maintain an index the daemon
  created — `libsql_store_tests.py` asserts that;
- `populate(..., require_indexed_vectors=True)` refuses a tenant whose chunk
  table has no `idx_memory_chunks_embedding`, or whose recorded dimension
  (`_migrations` version 0) disagrees with the importer's, instead of reporting
  a working import that vector search cannot use.

The dialect differences from `loader.py` are all handled in `libsql_store.py`:

| Concern | PostgreSQL (`loader.py`) | libSQL (`libsql_store.py`) |
|---|---|---|
| Driver | `psycopg2` | `libsql` |
| Placeholders / time | `%s`, `NOW()`, `::vector` | `?`, `strftime`, f32 blobs |
| Schema wait | `to_regclass('public.memory_documents')` | `sqlite_master` |
| Message order | `write_order` identity column + tie repair | `rowid` tie repair at millisecond precision; an occupied target rowid aborts the transaction |
| Document upsert | `ON CONFLICT (user_id, agent_id, path)` | `INSERT OR IGNORE` (see below) |
| Row counts | `cursor.rowcount` | `SELECT changes()` — the driver's `rowcount` accumulates |

PostgreSQL V21 uses `UNIQUE NULLS NOT DISTINCT (user_id, agent_id, path)`.
The libSQL table's plain unique constraint treats NULLs as distinct, so a
repeat import with `agent_id IS NULL` conflicts on the separate expression
index `idx_memory_documents_unique_path(user_id, COALESCE(agent_id, ''), path)`
(`ic/src/db/libsql_migrations.rs:204–219`). A column-list `ON CONFLICT
(user_id, agent_id, path)` raises `UNIQUE constraint failed: index
'idx_memory_documents_unique_path'` there; `INSERT OR IGNORE` covers the
expression index and reports zero changes for an identical re-import.

For a **local file only**, stop the daemon and all other writers, then back up
the migrated database. This example assumes a tenant `env`, an existing
vector index and a `mapped` agent from `map_agent`. Never edit a replica file:
the primary will not receive those changes.

```python
from hermes_kawarimi import libsql_store
from hermes_kawarimi.embeddings import settings_from_env

if libsql_store.remote_replica_requested(env):
    raise libsql_store.LibSqlStoreError("Refusing to edit a local replica")
owner = env["LUNARWING_OWNER_ID"]
master_key = env["SECRETS_MASTER_KEY"]
warnings = []
path = libsql_store.resolve_path(env)          # LIBSQL_PATH or <base>/lunarwing.db
libsql_store.wait_for_schema(path, 90)         # the daemon must have migrated it
counts = libsql_store.populate(
    path, owner, mapped,
    embeddings=settings_from_env(env), warnings=warnings,
    require_indexed_vectors=True,
)
stored, notes = libsql_store.insert_secrets(path, master_key, owner, mapped)
warnings.extend(notes)
```

`populate` commits documents, chunks, conversations, messages, settings, jobs
and events together. It rolls back on a conversation or job owner conflict,
a message with a different parent, a non-Hermes job or an unsafe history repair.
Source IDs are shared across owners within a file. Use separate databases for
imports of the same sessions or tasks under different owners.

The final document at each path supplies the body, metadata, chunks and
embeddings. Counts reflect unique paths and newly inserted chunks. Re-import
checks the stored chunk text and order even when `indexed_at` is set, so it
can repair stale text left by an earlier duplicate path. An identical replay
keeps unchanged indexed chunks, but can update timestamps and replaces the job
event trail, so event IDs can change.

`insert_secrets` runs in a **separate transaction** after `populate` commits.
It can store a subset of the secrets. Check `stored` and `warnings` before
restarting the daemon. A secret failure leaves the populated data committed.

### 3. Remote replica — write to the primary and verify a fresh replica

A replica needs `LIBSQL_URL` **and** `LIBSQL_AUTH_TOKEN`
(`ic/src/config/database.rs:153`; `from_config_parts` errors when the token is
missing). `LibSqlBackend::new_remote_replica` exists only behind the non-default
`libsql-remote-replica` cargo feature, because the libsql 0.6.0 remote chain
carries accepted RustSec advisories (`ic/deny.toml`, WI#331/WI#418); a default
build refuses the replica. The importer currently has no replica write or
verification step. The required sequence is:

1. Open the configured remote replica through `LibSqlBackend::from_config_parts`.
   Run the import transaction through that connection so the driver delegates
   writes to the primary. Wait for commit there. Editing the local file directly
   cannot publish rows to the primary through a later sync.
2. Open an independent replica at a fresh path. `LibSqlBackend::shared_db()`
   exposes the `libsql::Database` handle. Its `sync()` pulls frames from the
   primary; use `sync_until(index)` when the writer has a replication index
   for the commit (`ic/vendor/libsql/src/database.rs:333–350,402–412`).
3. Read the primary and fresh replica independently after commit and again
   after a daemon restart. Compare stable document and chunk IDs, paths,
   content, owner and agent scope. Run scoped full-text and vector queries
   on both, checking that other owners and agents cannot see the import.

`libsql_store.compare_replica(primary, replica)` compares two quiescent
**local files**. `report.matches` covers table counts, every column of
`memory_documents`, `memory_chunks`, `conversations`,
`conversation_messages`, `settings` and `job_events` (so a message-text-only
change under an unchanged id is a difference), the selected `agent_jobs`
columns, and vector index presence and recorded dimension. Differences
identify tables and rows without printing memory text. Matching files still
cannot prove a primary commit, synchronization or working search: those need
independent scoped reads on the real primary and a fresh replica, after commit
and after a restart.

### Remaining verification for #1318

Keep #1318 open. The following work requires an authorized rehearsal host
and a dedicated throwaway tenant. Never use an existing tenant.

1. Implement remote provisioning and delegated primary writes with
   `libsql-remote-replica`. Until then, record the remote case as unsupported.
2. Record the revision and backend. Exercise managed import, scoped full-text
   and vector search, identical re-import, rollback and tenant isolation.
   Repeat the independent primary and fresh replica checks above after commit
   and after a daemon restart. Record any missing or failed checks.
3. With separate approval, stage on the same tenant without `--start`.
   Reconcile workspace and provider warnings, then supervise a benign skill
   invocation. Record expected and observed selection and the execution result.
4. Verify the throwaway tenant name before using `mt-admin remove-tenant
   <name> --purge` to delete its account and home. Remove remaining test data,
   restore any shared state and link sanitized results and cleanup evidence
   on #1318.

The writer tests cover indexed vector writes, full-text projection, re-import,
owner conflicts, tied history repair, rollback, the wrong-dimension case and
local snapshot differences. `libsql_store_tests.py::IsolationTest` imports two
owners into one file and reads them back through the runtime's own scoped
full-text and `vector_top_k` query shapes, so an import for one owner never
becomes another owner's hit. Owner scope and recall are measured separately,
with a distinct vector per owner: scope holds across 1,000 repeated scoped
reads, and each hit is checked for document identity and content as well as
owner, so a tied-vector tie-break can never be mistaken for either a leak or a
correct answer. Two owners importing the same path keep two documents with
their own bodies. That is the writer's half of tenant isolation only: a live
primary/replica isolation check still belongs to the rehearsal below.
`loader_tests.py::BackendSelectionTest` checks that
an unprovisioned libSQL env is still refused, and
`loader_tests.py::LibSqlImportTest` that a provisioned one is populated with no
PostgreSQL verb at all. `libsql_store_tests.py::ManagedImportTest` stages
an import against the daemon schema with simulated service calls.
`ic/scripts/tests/test-mt-admin-libsql-backend.sh` covers provisioning,
env generation, OpenRC and systemd rendering, and simulated lifecycle calls.

## Workspace files

An agent keeps plain files no row represents: data files, mounted volumes, tool
configuration, generated artifacts. `<home>/workspace` (plus any `--copy-dir`)
is copied into `<LUNARWING_BASE_DIR>/workspace` — the directory the daemon
exposes to tools (`lunarwing_workspace_dir`), deliberately **not** the base dir
itself, which also holds key material.

| Input | Behaviour |
|---|---|
| row-owned names (`SOUL.md`, `memories/`, `skills/`, `state.db`, `kanban.db`, `memory_store.db`, `mem0_qdrant/`, `mem0.json`) | skipped — they are imported as rows, and copying them would plant a second, unreferenced database |
| `.env`, `auth.json` | skipped — encrypted into `secrets` instead, so a plaintext credential never lands in the state dir |
| SQLite sidecars and locks (`-wal`, `-shm`, `-journal`, `.lock`) | skipped |
| source symlink (file or directory) | skipped; a linked source root is refused |
| device / socket / fifo | skipped with a warning |
| file over 256 MiB, or past the 8 GiB / 200k-file budget | skipped with a warning |
| destination link, including a linked workspace root or nested directory | refused |

All roots share one budget and destination. Preview lists each selected root,
eligible files and skips. Resolve duplicate paths and file/directory conflicts
before applying. Relative extras start at the Hermes home; use an explicit
absolute directory for an external volume. Parent traversal is refused.

Before creating any workspace file, the copier checks existing destinations.
Identical files stay in place. A different body at the same path stops the copy,
including on re-import: back up and reconcile the file manually. Only new
directories and files get private tenant permissions (`0700` and `0600`).
The copier writes as the tenant and publishes each complete file separately.
By this point the database transaction has committed. A late copy failure
leaves earlier files in place and reports how many were copied. Omit `--start`
to review warnings and reconcile any collisions before starting the tenant.

## Mem0 platform / self-hosted API

`mode: platform` and a self-hosted deployment behind `MEM0_HOST` keep facts
behind an HTTP API with no local copy, so the on-disk reader can only report
the gap. `--mem0-api-base URL` reads them over HTTP instead, so an agent on
hosted Mem0 imports its memory the way a local-Qdrant agent does.

**The endpoint is operator-supplied, never home-supplied.** The source home is
untrusted input and `--apply` runs as root, so a `MEM0_HOST` found in
`mem0.json` or `.env` could point the importer — and the agent's API key — at
an internal service. Only `--mem0-api-base` decides where the request goes;
plaintext HTTP is refused unless the host is loopback. The credential
(`MEM0_API_KEY`, from `mem0.json` or the home's `.env`) is only ever sent to
that operator-named URL and never appears in a warning, a log line or the
report.

Set at least one nonempty `user_id`, `agent_id` or `run_id` in `mem0.json`.
The adapter refuses unscoped reads. The base selects the protocol:

* `https://api.mem0.ai`: `POST /v3/memories/` with `filters`, `Authorization:
  Token …` and numbered pages of 100. The adapter uses `next` only as a
  continuation signal, stops on a repeated page, and checks the final count.
* Self-hosted: `GET /memories` with scoped query parameters, `X-API-Key` and
  `top_k=1000`. The OSS endpoint has no page cursor. A full result or one
  without a verifiable total gets an incomplete-read warning.

Requests refuse redirects and limit responses to 16 MiB. Platform reads stop
at 2,000 requests or 200,000 facts. Check warnings for malformed, duplicate or
truncated results. Local facts survive failed reads and take precedence when
the same ID appears in both sources.

## Skills (Phase 2 — implemented)

**Discovery.** `skills_extract.py` checks `skills/<name>/SKILL.md` first.
If the top-level directory has no manifest, it checks one more level for
`skills/<category>/<name>/SKILL.md`. A deeper manifest below a child with
no direct `SKILL.md` triggers a warning and is not discovered as a skill.
LunarWing discovers only `skills/<name>/SKILL.md`, so the mapper drops the
category and retains the original path for reporting.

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

**File collection.** Once it finds a skill, the extractor reads `SKILL.md`
as UTF-8 into `raw` and parses it **before** collecting files. It then sorts
the recursive file listing for that skill. `scripts/`, `references/`,
`templates/` and `assets/` are conventions. The collector enforces neither
`KNOWN_SIDECAR_DIRS` nor `MAX_SKILL_DEPTH`: other directories and deeply
nested files can be collected without a path warning.

- The collector skips symlinks and non-files. It considers the first 200
  regular files per skill (`MAX_SKILL_FILES`), counting `SKILL.md` and files
  whose content is skipped. It warns and stops at the 201st file.
- For files larger than 2 MiB (`MAX_FILE_BYTES`), the collector warns and
  records only the path and size. An oversized `SKILL.md` can still be
  mapped because the separate manifest read has no such limit.
- `skills_mapper.py` keeps only sidecars with nonempty UTF-8 text. Empty
  files, non-UTF-8 assets and files that fail the text read are **not
  installed**, and each one is now reported: `HermesSkillFile.skipped_reason`
  records which case it was (`empty`, `unreadable`, `oversized`), and the
  mapped row carries the omitted paths with their reasons plus a per-skill
  warning naming each one. Text reads normalize CRLF and CR to LF.

**Discovery cap.** LunarWing stops discovering after
`MAX_DISCOVERED_SKILLS = 100` per directory. The report flags an overflow
prominently, since the excess would otherwise vanish silently.

### Installation (the write path)

`--apply` writes the translated `<skills dir>/<name>/SKILL.md` and the
mapped text sidecars at their relative paths. The destination is
resolved the way the daemon resolves it: `SKILLS_DIR`, else
`<LUNARWING_BASE_DIR>/skills` (mt-admin sets `LUNARWING_BASE_DIR` to the tenant
state dir). Both values are read raw, like `optional_env`, which skips an empty
string and never trims — a padded value names a directory the daemon does not
read.

**Check required files before using the skill.** Selection reads the installed
`SKILL.md` only, so it passes even when a file the prompt names is absent. The
import therefore reports the file half separately, per installed skill, in the
`files` entry of its check:

| Field | Meaning |
|---|---|
| `missing` | a sidecar the import carried that is not readable on disk |
| `changed` | an installed sidecar whose bytes differ from the imported text |
| `unexpected` | a file in the installed directory this import did not write |
| `not_installed` | a source file the write path cannot carry, with its reason |

Each finding is also a warning. Keep the source until the differences are
reconciled, and compare permissions as well as contents — a file comparison
never proves a live tenant selected or ran the skill.

**Collisions are resolved before anything is written.** Flattening drops the
category level, so `creative/demo` and `devops/demo` can both map to
`skills/demo/`. Writing both would leave a directory holding whichever skill was
written last, so *neither* is installed and the report names both sources. The
mapper already warns about the collision at dry-run time; the installer is where
it becomes a decision.

**Each skill is staged, then published.** The tree is built in a sibling temp
directory and moved into place, so a failure never leaves a half-written skill
that discovery would load. An existing `skills/<name>/` is replaced by an atomic
swap through a sibling backup rename — never by deleting first, which would
leave the destination missing if the move then failed (and fails outright when
the destination is a regular file). A failed swap restores the previous install.

**A symlinked ancestor is refused before anything is created.** `mkdir(parents=True)`
follows symlinks, so a tenant-owned tree that already contains one would let the
import write outside the skills directory. Every ancestor of `skills_dir` is
checked first, and `skills_dir` itself is rejected when it is a symlink.

**The tenant daemon has to be able to read the result.** The import runs as
root and the daemon does not, so `skills_dir` *and* the staged tree are widened
to `0755`/`0644` and handed to the tenant account. Normalizing only the staged
tree left `skills_dir` at whatever the umask produced — `0700 root:root` under
`umask 0077`, unreadable by the daemon that has to load the skills. An import
that cannot give files away (a rehearsal into a scratch dir) says so rather than
leaving an unreadable install.

**Fidelity is measured against the original source, not the mapped text.** After
installing, each `SKILL.md` is re-read from disk and compared with the **original
Hermes frontmatter** (`MappedSkill.source_frontmatter`, rendered with LunarWing's
field semantics by `skills_install.source_manifest`) — comparing the file against
the text this importer just wrote would only prove the write round-tripped, and a
lossy translation would pass every check. Both sides are scored with a Python
port of `score_skill` (`ic/src/skills/selector.rs`) using one message that must
select the skill and one that must not, and `compare_fields` reports any field
that drifted. The port follows Rust exactly: words are split and *end*-trimmed
(`trim_matches(|c| !c.is_alphanumeric())`, so `k8s-deploy` is still an exact
match), keywords are compared unchanged (an all-Unicode keyword must not collapse
to an empty string), and `patterns` are capped but never length-filtered. A lost
veto, a changed version or a changed budget surfaces as a warning in the import
result. This is still a file comparison — it is not evidence that a running
tenant selected the skill.

**Failures here are warnings, never a hard error.** By the time skills are
installed the rows are already committed; the report has to say what did not land
rather than abort a populated tenant.

### Skill discovery and selection budgets

`inspect` and dry-run import check the mapped `SKILL.md` against stock defaults.
If the adapter cannot parse the file (including when PyYAML is unavailable),
the report says **budget unchecked**. `--apply` rechecks the installed file
using the provisioned tenant's settings. A plain Hermes source without
frontmatter still gets this check, though source comparison is unavailable.

**Discovery comes first.** The registry estimates tokens as the UTF-8 byte
length of the prompt body divided by four, rounded down. If that estimate
exceeds twice a **positive** `activation.max_context_tokens`, the registry
rejects the skill before selection (`ic/src/skills/registry.rs`). The mapper
uses 2,000 when the declaration is missing. The bridge carries the loaded
declaration into Engine V2.

**Selection depends on the route.** When either selector would skip the skill,
the report names both outcomes. Each cost has a minimum of one token.

| Selector | Slots | Total tokens | Cost after discovery |
|---|---|---|---|
| Native | `SKILLS_MAX_ACTIVE` (default 3) | `SKILLS_MAX_CONTEXT_TOKENS` (default 4,000) | Declaration, or the prompt estimate for a zero declaration |
| Stock Engine V2 | Fixed at 3 | Fixed at 4,000 (#1255) | Declaration (zero costs one token) |

An absent or empty tenant setting uses its default. An invalid unsigned
integer makes the native result **indeterminate** and triggers a warning.
Zero native slots prevent native selection even if the skill fits the token
budget. Selection also depends on scoring, exclusions and competition for slots.

For example, a 2,000-token skill fits stock V2 even when the native limit is
1,000. Raising the tenant limit to 5,000 lets a 4,096-token skill fit natively;
stock V2 still skips it. To fit both, check the prompt size before reducing
the declaration. A 32,400-byte body estimates to 8,100 tokens, so lowering
4,096 to 4,000 would cause a discovery rejection. Shorten that prompt first.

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

# Guided preview, with optional save
python3 -m hermes_kawarimi wizard

# Apply only after reviewing and confirming the resolved plan
sudo python3 -m hermes_kawarimi wizard --resume plan.json --apply
```

`--source` defaults to `$HERMES_HOME`, then `~/.hermes` (matching Hermes' own
resolution). Import flags: `--apply`, `--start`, `--force` (reuse an existing
tenant name), `--with-pebble/--with-opencode/--with-kimi`, `--with-toolchains`
(build-tenant only), `--docker-group`, `--tensorzero-url`, `--llm-model`,
`--mem0-api-base URL` (read an API-backed Mem0 store), `--copy-dir DIR`
(repeatable; extra directories subject to the same workspace rules), `--save FILE` /
`--resume FILE`.

The **wizard** uses the same flags as `import`. Flags override saved defaults.
It validates the source, tenant and workspace roots, asks before contacting
Mem0, then shows the resulting counts, warnings and choices. Confirming
`--apply` uses that exact mapping. Saving a plan also requires confirmation.
EOF or cancellation writes nothing. Resuming never reuses a previous `--apply`;
pass it again to change a tenant. For noninteractive `import --resume`, repeat
`--mem0-api-base` to authorize a provider read.

## Module layout

```
hermes_kawarimi/
├── model.py        # HermesAgentSnapshot IR + Mapped* row dataclasses
├── extract.py      # $HERMES_HOME -> snapshot (read-only)
├── memory_providers.py  # Mem0 / Enfold stores -> ProviderFact (read-only)
├── mem0_api.py     # Mem0 platform / self-hosted API -> ProviderFact
├── kanban.py       # <home>/kanban.db -> HermesKanbanTask IR (read-only)
├── leftovers_scan.py  # inventory of schedules, MCP, media, hooks and plugin data
├── leftovers.py    # shared "What stays behind" renderer (WI#1324)
├── embeddings.py   # runtime chunker port + openai/ollama embedding calls
├── provider_http.py # bounded JSON requests without redirects
├── workspace_files.py  # <home>/workspace -> <base>/workspace (plain files)
├── wizard.py       # guided flow + pre-write validation
├── skills_extract.py  # <home>/skills -> HermesSkill IR (read-only)
├── skills_mapper.py   # HermesSkill -> MappedSkill (flatten + translate)
├── skills_install.py  # MappedSkill -> <skills dir>/<name>/ + fidelity check
├── mapper.py       # snapshot -> MappedAgent (pure, deterministic)
├── tool_transcript.py  # source rows -> LunarWing tool_calls rows (WI#1263)
├── loader.py       # --apply: provision + populate live DB + secrets + skills
├── libsql_path.py  # managed libSQL assessment + remaining prerequisites
├── libsql_store.py # libSQL tenant populate through the vector-index driver
├── config.py       # ImportPlan (JSON save/resume)
├── cli.py          # `inspect` + `import` + `wizard`
├── model_tests.py / extract_tests.py / mapper_tests.py
├── tool_transcript_tests.py
├── skills_extract_tests.py / skills_mapper_tests.py / skills_install_tests.py
├── memory_providers_tests.py / mem0_api_tests.py
├── kanban_tests.py / embeddings_tests.py
├── workspace_files_tests.py / wizard_tests.py
├── config_tests.py / loader_tests.py / loader_populate_tests.py
├── loader_skills_tests.py / cli_tests.py
├── libsql_path_tests.py / libsql_store_tests.py
├── leftovers_tests.py
└── requirements.txt
```

## Testing

```bash
# Unit tests (no root, no DB)
python3 -B -m unittest discover -s hermes_kawarimi -t . -p '*_tests.py'
```

All adapter suites are registered in `.gitlab/scripts/python_tests.py`, so the
CI `python-unit` job runs them — a suite missing from `ROOT_SUITES` runs nowhere
even when it passes locally.

`libsql_store_tests.py` needs the `libsql` driver and skips without it. It builds
its databases from the daemon's own `SCHEMA` and `INCREMENTAL_MIGRATIONS`
(`ic/src/db/libsql_migrations.rs`) and rebuilds the vector index the way
`ensure_vector_index` does, so the writer is always exercised against the schema
the runtime creates. Install it with
`pip install -r hermes_kawarimi/requirements.txt`.

`loader_tests` / `loader_populate_tests` cover preflight, plan->argv wiring,
and the populate SQL with fakes; `loader_skills_tests` covers the skill-install
path (skills-dir resolution, probe selection, source-vs-installed verification
for a lost veto / a changed version / missing source frontmatter, and the
reachability verdict against the tenant's effective budget);
`skills_install_tests` covers the write path against a real temp directory
(collision rejection, idempotency, modes, path escapes) plus the
selection-fidelity comparison and the `prompt_content` / cost / budget ports;
`memory_providers_tests` covers path
confinement, the Enfold column predicates and real pickle fixtures (including a
differential check against `pickle.loads` across protocols 2–5, and single-
`APPEND` round trips — one-element lists, single-tag points and a three-point
collection that must keep every point); `kanban_tests` covers the board reader
(the source file must be byte-identical after a read) and the status/event
mapping; `embeddings_tests` checks the chunker against a transcription of the
Rust loop across 13 word counts and exercises both provider response shapes
against a real loopback server; `workspace_files_tests` covers the symlink, row-owned, credential
and idempotency rules; `mem0_api_tests` proves the home can never choose the
endpoint and the key never reaches a warning; `wizard_tests` covers every
pre-write refusal and the non-TTY prompt fallback; `leftovers_tests` covers
six schedules including prompt-derived names, the supported `jobs.json`
layouts, unreadable sources and media copy plans across all three previews.
The PostgreSQL integration suite
`ic/tests/kawarimi_import_index_consistency_postgres.rs` runs the Python
transaction and checks immediate search, unchanged re-import, rollback,
isolation and boot repair of genuinely stale rows.

For a live `--apply` rehearsal, follow the [throwaway tenant checklist](#remaining-verification-for-1318)
on a LunarWing host with root and a container runtime. Verify that the imported
rows belong to `LUNARWING_OWNER_ID` and that a stored secret decrypts.

`--apply` requires `psycopg2` and `cryptography`. A `libsql-local` import also
requires `libsql`. Create an isolated venv and invoke its interpreter with
sudo from the repo root:

```bash
python3 -m venv .venv-kawarimi
.venv-kawarimi/bin/pip install -r hermes_kawarimi/requirements.txt
sudo .venv-kawarimi/bin/python3 -m hermes_kawarimi import \
  --source /path/to/hermes/home --tenant kageho --apply
```

## Search index consistency (WI#1251)

`memory_chunks` is the **search projection** of `memory_documents`, and
`indexed_at` (migration `V27__memory_index_outbox.sql`) is its outbox marker:
`NULL` = content changed and chunks are not (yet) rebuilt; non-`NULL` = the
projection is marked current. `Workspace::repair_stale_index_at_boot` rebuilds
eligible rows with a `NULL` marker. Empty documents without chunks and
internal engine runtime state are not eligible.

`_populate`'s UPDATE used to write only `content`, `metadata` and `updated_at`.
Overwriting an **already indexed** document therefore left the old chunks
searchable *and* left `indexed_at` stamped, so the sweep never repaired it:
direct reads served the imported body while search kept returning pre-import
text and could not find the new text. On a fresh tenant this hits the seeded
owner documents (`MEMORY.md`, `SOUL.md`, `USER.md`) whenever seeding finishes
before the import, and any changed re-import over an indexed provider fact
(`imported/hermes-memory/mem0/<point-id>` reuses its path).

The UPDATE clears `indexed_at`, deletes old chunks and rebuilds the searchable
projection before commit. The importer stamps the new chunks current in the
same transaction. Every imported document carries `metadata.kawarimi_index_version =
1`. A completely identical, versioned, indexed re-import keeps its current
chunks; an unversioned row invalidates once even when the body is identical,
because it may be a stamped row left by the pre-fix importer. Rows already
marked stale are invalidated and have any old chunks retired too, whether or
not their body matches. Thus the first fixed re-import also heals previously
affected rows without unnecessarily invalidating known-current projections.

Boot repair skips current imports. The next tenant start drains any genuinely
stale projections in **100-row batches**. The sweep selects an empty
document while it still owns chunks, so `replace_chunks` retires the old
searchable text instead of leaving it behind. A row that fails to rebuild
stays pending and is reported in the daemon log; startup follow-up does not
silently treat it as complete.

### BND-1 (low priority, tracked under #1318)

An **empty** imported document never gets `indexed_at` stamped: `_write_chunks`
returns early when `chunk_document` yields no text, so the stamp is skipped
while the row stays `indexed_at IS NULL`. `_write_memory_docs` treats a `NULL`
marker as stale on every run, so each identical re-import re-executes the
`UPDATE ... SET updated_at = NOW()` arm for that row. The body, the metadata and
the chunk projection are unchanged; only the timestamp moves. It is a redundant
write, not a correctness problem — boot repair skips empty documents, so nothing
churns at runtime. Fixing it means stamping `indexed_at` for a document that
owns no chunks, which would change what `repair_stale_index_at_boot` considers
eligible and needs its own review.

### Reconciling an import that was already affected

Imports performed **before** this fix are not repaired automatically: their
rows are stamped (`indexed_at IS NOT NULL`) and still carry pre-import chunks,
so no sweep touches them. Reconciliation must cover all imported path families
— canonical markdown, `memories/**`, the config copy, and provider facts — not
just the canonical and provider paths. The following statement is scoped to
the affected owner's null-agent Hermes records and deletes the old projection
in the **same transaction** as clearing the marker. Clearing only the marker
would leave the previous text searchable until a rebuild completed.

```sql
-- Stop tenant writers via mt-admin, leaving PostgreSQL available. Keep the owner
-- scope and imported_from predicate: unrelated tenant documents must not move.
WITH affected AS MATERIALIZED (
    SELECT id
    FROM memory_documents
    WHERE user_id = '<LUNARWING_OWNER_ID>'
      AND agent_id IS NULL
      AND metadata @> '{"imported_from":"hermes"}'::jsonb
      AND NOT (metadata ? 'kawarimi_index_version')
      AND (
            path IN ('MEMORY.md', 'SOUL.md', 'USER.md')
            OR path = 'imported/hermes-config.json'
            OR path LIKE 'memories/%'
            OR path LIKE 'imported/hermes-memory/%'
      )
), retired AS (
    DELETE FROM memory_chunks c
    USING affected a
    WHERE c.document_id = a.id
    RETURNING c.document_id
)
UPDATE memory_documents d
SET indexed_at = NULL
FROM affected a
WHERE d.id = a.id
RETURNING d.id, d.path;
```

Start the tenant through mt-admin and let startup repair drain the backlog. A
heartbeat is not required. Do not assume completion after 100 rows: verify
that this completion query returns **zero rows** before considering recovery
finished. Non-empty pending documents, and empty documents still holding old
chunks, both count; a rebuild failure leaves its row pending for diagnosis and
retry.

```sql
SELECT d.id, d.path
FROM memory_documents d
WHERE d.user_id = '<LUNARWING_OWNER_ID>'
  AND d.agent_id IS NULL
  AND d.indexed_at IS NULL
  AND d.metadata @> '{"imported_from":"hermes"}'::jsonb
  AND (
        d.path IN ('MEMORY.md', 'SOUL.md', 'USER.md')
        OR d.path = 'imported/hermes-config.json'
        OR d.path LIKE 'memories/%'
        OR d.path LIKE 'imported/hermes-memory/%'
  )
  AND (
        d.content <> ''
        OR EXISTS (SELECT 1 FROM memory_chunks c WHERE c.document_id = d.id)
  )
ORDER BY d.path;
```

Then verify with a search for a distinctive word from the **current** body
(must hit) and one from the **previous** body (must not hit). Preserve the
original #1249 search evidence when comparing the repaired behavior.

A fixed re-import is an alternative when the Hermes source is still available:
unversioned imported rows invalidate on the first fixed re-import even if their
body is equal. **Reuse requires the explicit `--force` flag**, and a re-import
can overwrite later tenant changes to documents, conversations, messages,
settings and same-named secrets. On a tenant with changes made after the
original import, prefer the scoped SQL above over replaying a stale Hermes
snapshot.

## Tuning

- `KAWARIMI_SCHEMA_WAIT_SECONDS` — how long `loader._wait_for_schema` polls
  for the `memory_documents` sentinel table after the first tenant boot
  (default 90s; raise it on slow hosts with cold first-boot migrations or
  container pulls).
- The tenant's own embedding env decides whether vectors are written at import:
  `EMBEDDING_ENABLED`, `EMBEDDING_PROVIDER`, `EMBEDDING_MODEL`,
  `EMBEDDING_DIMENSION`, `EMBEDDING_BASE_URL`, `OLLAMA_BASE_URL`,
  `OPENAI_API_KEY`. With none of them the chunks land unembedded and the
  runtime can backfill them once embeddings are enabled.
- `workspace_files.MAX_FILES` / `MAX_TOTAL_BYTES` / `MAX_FILE_BYTES` bound the
  copy (200k files, 8 GiB, 256 MiB per file); `kanban.MAX_KANBAN_TASKS` /
  `MAX_PER_TASK_ROWS` bound a board read.

## Scope

**v1 (Phase 1):** memory markdown, conversations/messages, credentials, curated
settings; PostgreSQL only (fails closed on libsql, matching Kawarimi).

**Phase 2 (skill installation):** Hermes `skills/` → LunarWing `skills/<name>/`
(flattened, frontmatter translated, collected nonempty text sidecars installed on `--apply`
with a source-vs-installed selection check).

**Phase 2 (memory providers — DONE):** Mem0 OSS (local Qdrant) and Enfold
(`memory_store.db`) facts → one `memory_documents` row each.

**Phase 2 (kanban — DONE):** `kanban.db` cards → `agent_jobs`
(`source='hermes'`), child tables → `job_events`.

**Phase 2 (#1318, partial):** PostgreSQL and local libSQL full-text chunks are ready on commit.
Embedding generation depends on tenant configuration. Workspace copy and
guided import support previews, and scoped Mem0 reads report incomplete
results. Live libSQL verification, replica support and supervised skill
execution remain open.

**Still out of scope:** Hermes executable skills → LunarWing wasm tools;
secret decrypt-verify in the loader. See `docs/proposals/HERMES-KAWARIMI-ADAPTER.md`.

**Manual follow-up (#1324):** every preview inventories cron schedules, MCP
server declarations, attachment media, hooks and plugin data. See
[What stays behind](#what-stays-behind-wi1324).

## What stays behind (WI#1324)

`inspect`, dry-run `import` and the wizard show the same inventory. For
example, six schedules in `cron/jobs.json` appear as:

```
What stays behind: 6 cron schedules
  6 cron schedules found · 0 activated · 6 need review
      no LunarWing routine is created; re-create each job in the tenant
      - job 1
      - job 2
      - job 3
      - job 4
      - job 5
      - job 6
```

| Source | Reported as | What the importer does |
|---|---|---|
| `cron/jobs.json` | count and job numbers | Creates no routines. Review the timing, time zone and recipient for each job. |
| `config.yaml` `mcp_servers:` | count and server names | Preserves the parsed block in `imported/hermes-config.json`. Register each server manually. |
| `pastes/`, `image_cache/`, `audio_cache/` | file count and `0 references relinked` | Leaves message references unchanged, including when `--copy-dir` copies files. |
| `hooks/` | count and entry names | Lists the top-level entries without executing scripts. |
| `plugin-data/` | count and entry names | Lists the top-level entries without opening plugin stores. |

**Job numbers** start at 1 and follow the order of the list or mapping in
the source file. They can change if the file is reordered. Hermes can use the
first 50 characters of a prompt as a job name, so the scanner omits all job
fields and mapping keys, including when it reports a malformed entry. It
accepts UTF-8 with or without a byte order mark. The summary also omits
delivery targets, headers, credentials, hook bodies and media filenames.

Each category shows up to **25 labels** and reports how many more it counted.
The CLI's separate 20-warning limit does not affect these totals. Counts cover
readable entries only. When a source cannot be read at all, the preview shows
`count unknown`. An empty inventory refers only to the categories scanned.

A missing `cron/jobs.json` produces no warning. If the account running the
preview cannot traverse `cron/` or read `jobs.json`, the preview warns and
shows `cron schedules: count unknown`. Malformed `config.yaml` or missing
PyYAML leaves the MCP count unknown.

## Security model

The source Hermes home is **untrusted input**, and `--apply` runs as **root**.
Everything the importer reads from it is treated accordingly:

| Input | Defence |
|---|---|
| `mem0.json` vector-store path, `config.yaml` `plugins.*.db_path` | resolved and confined to `home.resolve()`; absolute / `../` / symlink escapes are refused, `~/` means the Hermes home, not root's |
| SQLite files | opened `mode=ro` through a percent-encoded URI, so `?`/`#` in a path cannot redirect the open |
| Qdrant point pickles | opcode allowlist; no `REDUCE`/`INST`/`OBJ`, classes recorded as data, only `uuid.UUID` reconstructed |
| Skill destination tree | ancestor symlinks refused before `mkdir`, `skills_dir` itself refused when a symlink, sidecar paths resolved and rejected when they escape the skill directory |
| Skill install | staged then published by atomic rename; a failure restores the previous install rather than leaving a half-written skill discovery would load |
| File modes / ownership | `skills_dir` and the staged tree are `0755`/`0644` and chowned to the tenant account, so the daemon can read what root wrote |
| Workspace files | skip links, special files, row-owned names and known credentials; refuse link traversal and conflicting destinations |
| Mem0 API endpoint | operator-supplied only (`--mem0-api-base`); a host in the home is never dialled, plaintext HTTP is refused off loopback, and the key never reaches a warning, a log line or the report |
| `kanban.db` | opened `mode=ro` through a percent-encoded URI; a card becomes an inert `source='hermes'` job, never a `direct` job the scheduler would try to run |
| libSQL tenant | requires the mt-admin provisioning marker; remote replicas are refused before population |
| Embedding providers | the tenant's own provider settings; a failure degrades to NULL vectors for the runtime backfill, and the API key never appears in a warning |

A refused path or an unreadable point is always a **warning in the report**, never
a silent skip and never an executed payload.

## Known limits

- **Source vectors are dropped, not carried.** They come from a different
  embedding model, so imported facts are re-embedded at import (or by the
  runtime's backfill if no provider was reachable). A source vector is never
  written into `memory_chunks`.
- **A Mem0 API read needs an operator-named endpoint.** Without
  `--mem0-api-base` a `platform` / self-hosted store is still reported as not
  carried; the home's own `MEM0_HOST` is deliberately not used.
- **Managed libSQL imports are local only.** The importer cannot yet delegate
  writes to a primary or verify a fresh replica. See [libSQL tenants](#libsql-tenants).
- **Imported jobs are inert.** A card is history: cancelling or restarting it
  through the job API will not find a scheduler runtime, because the work was
  never LunarWing's.
- **The selection check is a file comparison.** `skills_install.verify_selection`
  compares the original Hermes manifest with the installed one, and the
  budget check models discovery and the two selectors separately. Neither
  proves a live tenant selected a skill; that still needs a tenant rehearsal.
- **The supervised skill rehearsal has not run.** It requires a disposable
  tenant and separate approval under #1318.
- **Provider reads are slow on large stores.** Decoding every Qdrant point is
  linear in the collection (about 8s for 7,000 points on the reference host),
  and a Mem0 API read is linear in the store's page count.
- **Workspace copy is selective.** It covers `<home>/workspace` and explicit
  `--copy-dir` roots, subject to the [workspace file rules](#workspace-files).
  Review [What stays behind](#what-stays-behind-wi1324) for manual steps.
- **Schedules need manual setup.** Use the source file to re-create one job at
  a time. Pause its Hermes counterpart before enabling the LunarWing routine
  to avoid duplicate deliveries.
- **MCP servers need manual registration.** The tenant keeps a reference copy
  of the parsed declarations in `imported/hermes-config.json`.
- **Imported messages can have broken media links.** By default the workspace
  copy excludes `pastes/`, `image_cache/` and `audio_cache/`. For example,
  `--copy-dir pastes` can copy eligible files into the workspace, but it leaves
  paths in messages unchanged. The inventory counts files. It does not count
  broken links: several messages can reference one file, and some files may
  have no references.
- **Shared memory across bodies is undecided.** Two Hermes bodies that share
  one Mem0/Qdrant store import as two independent tenant copies, which then
  diverge; matching point ids never grant another tenant access. Designate one
  authoritative store and agree on access and deletion rules before migrating
  a second body.

