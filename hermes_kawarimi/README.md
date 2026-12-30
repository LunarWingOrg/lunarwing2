# hermes_kawarimi

A **Kawarimi adapter**: import a Hermes agent into a LunarWing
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
| `state.db` assistant row with `tool_calls` + matched `tool` rows | one `conversation_messages` row with `role="tool_calls"` (see below) |
| `.env` + `auth.json` (credentials) | `secrets` (AES-256-GCM via `secrets_ops.insert_secret`) |
| `skills/**/SKILL.md` + sidecars | `skills/<name>/` (flattened, frontmatter translated) |
| `mem0_qdrant/` (Mem0 OSS) | `memory_documents` `imported/hermes-memory/mem0/<point-id>` |
| `memory_store.db` `facts` (Enfold) | `memory_documents` `imported/hermes-memory/enfold/<fact-id>` |
| Mem0 platform / self-hosted API (`--mem0-api-base`) | `memory_documents` `imported/hermes-memory/mem0/<id>` |
| `kanban.db` `tasks` | `agent_jobs` (`source='hermes'`, deterministic `uuid5`) |
| `kanban.db` comments / runs / events / attachments / notify subs / links | `job_events` (one row per source row) |
| imported documents | `memory_chunks` (+ embeddings, regenerated at import) |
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
`write_order` (migration V29). Before writing tied calls or results, the
loader records the existing order, including native messages. A repaired
call stays with its exchange, even when a later native question has the
same timestamp. If an earlier repair already displaced the answer, re-import
uses the source question and call sequence to bring it back. The loader
reuses slots freed by consumed results or shifts imported rows to make room
on the original question's side of the native message. UUIDs,
timestamps and native `write_order` values stay unchanged. If there is no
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
`qwen3-embedding-4b-q8` at 2560 dims), so the row is re-embedded at import
instead — see [memory_chunks and embeddings](#memory_chunks-and-embeddings).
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
scheduler.

**Statuses collapse onto LunarWing's state machine**, which has no
triage/review/blocked: `triage`/`todo`/`scheduled`/`ready` → `pending`,
`running` → `in_progress`, `blocked` → `stuck`, `review`/`done` →
`completed`, `archived` → `cancelled`, and an unknown status → `pending`.
`success` is set only for a card that has finished (true for `completed`,
false for `failed`/`cancelled`/`stuck`) and stays NULL while a card is open —
a NULL reads as "not yet decided", which is what the source means. The
original status is always in the job's `hermes_task` event.

**The event trail is replaced, not appended.** A re-import deletes the job's
`job_events` rows and rewrites them, so repeating an import cannot duplicate a
board's history.

## memory_chunks and embeddings

Source vectors are incompatible with LunarWing's embedding model (the
reference home embeds with `qwen3-embedding-4b-q8` at 2560 dims), so they are
dropped and the projection is **rebuilt at import time** rather than left for
the runtime:

* `embeddings.py` ports `ic/src/workspace/chunker.rs::chunk_document` verbatim
  and calls the same endpoints the runtime uses — `openai` /
  `openai_compatible` via `POST {base}/v1/embeddings`, `ollama` via
  `POST {base}/api/embed`;
* only documents this run actually **changed** are re-chunked and re-embedded,
  so a repeat import does not pay an embedding call per chunk for nothing;
* chunks are written and `indexed_at` stamped **in the same transaction**,
  mirroring `replace_chunks`, so the runtime's `repair_stale_index_at_boot`
  sweep does not re-chunk what the import just built;
* the runtime's own `backfill_embeddings` is bounded to 100 chunks per boot, so
  leaving a large import to it would keep the memory unsearchable for many
  restarts.

**Everything is fail-soft.** A missing provider, an unreachable endpoint, an
over-long chunk or a dimension mismatch leaves the chunk's `embedding` NULL —
exactly the state `backfill_embeddings` understands — and records a warning.
The import never fails because an embedding service was down. The API key
never appears in a warning or an error. `EMBEDDING_PROVIDER=lunarwing_cloud`
needs the daemon's session manager, so it is reported as unsupported and the
runtime backfills instead. Paths the runtime refuses to index
(`engine/.runtime/**`, the mission family) get no chunk projection.

## libSQL tenants

`DATABASE_BACKEND=libsql` (or `turso` / `sqlite`) populates the tenant's
database file instead of PostgreSQL. The rows are the same; the dialect is not:

| | PostgreSQL | libSQL |
|---|---|---|
| timestamps | `TIMESTAMPTZ` | `TEXT`, `%Y-%m-%dT%H:%M:%fZ` (matches `fmt_ts`) |
| JSON | `JSONB` | `TEXT` |
| message order | `write_order` identity + tie repair | insertion order (rowid) |
| doc uniqueness | `ON CONFLICT (user_id, agent_id, path)` | `INSERT OR IGNORE` (expression index on `COALESCE(agent_id, '')`) |
| embeddings | `vector` literal | little-endian f32 `BLOB` |

The local file is SQLite-compatible, so the standard `sqlite3` module writes
it — no libSQL driver is needed — and secrets use `secrets_ops` crypto, so the
ciphertext matches the Rust runtime exactly. The PostgreSQL-only phases
(`start-pg` / `stop-pg`) are skipped: there is no PostgreSQL to bring back.

**A remote replica is refused, not guessed.** `LIBSQL_URL` needs a daemon built
with the non-default `libsql-remote-replica` feature, which this importer
cannot verify, so the tenant is left provisioned but unpopulated with an
actionable message rather than written blind.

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
| symlink | copied **as a link**, never followed — following one would let an untrusted home hand the tenant a copy of anything on the host |
| symlinked directory | not descended |
| device / socket / fifo | skipped with a warning |
| file over 256 MiB, or past the 8 GiB / 200k-file budget | skipped with a warning |
| destination behind a symlinked ancestor | refused outright |

The copy is content-hashed and idempotent: a file is replaced only when its
content differs, and a file the tenant created itself is never deleted. The
tree is left `0755`/`0644` and chowned to the tenant account, so the daemon can
read what root wrote.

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

Both response envelopes Mem0 has shipped are accepted (a bare list, and
`{"results": [...]}` / `{"memories": [...]}`), pagination follows
`page`/`page_size` until a short page or the fact cap, and a successful read
replaces the disk reader's "not importable from disk" store while a refused or
failed one keeps it — so the report never implies memory was carried when it
was not.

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

# Guided flow: asks for every choice, validates, then runs or saves the plan
python3 -m hermes_kawarimi wizard
```

`--source` defaults to `$HERMES_HOME`, then `~/.hermes` (matching Hermes' own
resolution). Import flags: `--apply`, `--start`, `--force` (reuse an existing
tenant name), `--with-pebble/--with-opencode/--with-kimi`, `--with-toolchains`
(build-tenant only), `--docker-group`, `--tensorzero-url`, `--llm-model`,
`--mem0-api-base URL` (read an API-backed Mem0 store), `--copy-dir DIR`
(repeatable; extra directories to copy verbatim), `--save FILE` /
`--resume FILE`.

The **wizard** (`wizard`) asks for each choice against the real source counts
and then validates everything that can be checked *before* anything is written:
the home exists and is a directory, the tenant name is valid and unused
(unless reuse is chosen), `--with-vision` is refused, and a source with no
documents, conversations or jobs is rejected as not-a-Hermes-home. It writes
nothing: it either runs the import you confirm or saves a plan you can resume.

## Module layout

```
hermes_kawarimi/
├── model.py        # HermesAgentSnapshot IR + Mapped* row dataclasses
├── extract.py      # $HERMES_HOME -> snapshot (read-only)
├── memory_providers.py  # Mem0 / Enfold stores -> ProviderFact (read-only)
├── mem0_api.py     # Mem0 platform / self-hosted API -> ProviderFact
├── kanban.py       # <home>/kanban.db -> HermesKanbanTask IR (read-only)
├── embeddings.py   # runtime chunker port + openai/ollama embedding calls
├── libsql_store.py # libSQL tenants: same rows, SQLite dialect
├── workspace_files.py  # <home>/workspace -> <base>/workspace (plain files)
├── wizard.py       # guided flow + pre-write validation
├── skills_extract.py  # <home>/skills -> HermesSkill IR (read-only)
├── skills_mapper.py   # HermesSkill -> MappedSkill (flatten + translate)
├── skills_install.py  # MappedSkill -> <skills dir>/<name>/ + fidelity check
├── mapper.py       # snapshot -> MappedAgent (pure, deterministic)
├── tool_transcript.py  # source rows -> LunarWing tool_calls rows (WI#1263)
├── loader.py       # --apply: provision + populate live DB + secrets + skills
├── config.py       # ImportPlan (JSON save/resume)
├── cli.py          # `inspect` + `import`
├── model_tests.py / extract_tests.py / mapper_tests.py
├── tool_transcript_tests.py
├── skills_extract_tests.py / skills_mapper_tests.py / skills_install_tests.py
├── memory_providers_tests.py / mem0_api_tests.py
├── kanban_tests.py / embeddings_tests.py / libsql_store_tests.py
├── workspace_files_tests.py / wizard_tests.py
├── config_tests.py / loader_tests.py / loader_populate_tests.py
├── cli_tests.py
└── requirements.txt
```

## Testing

```bash
# Unit tests (no root, no DB) — all eighteen modules
python3 -m unittest hermes_kawarimi.model_tests \
  hermes_kawarimi.extract_tests hermes_kawarimi.mapper_tests \
  hermes_kawarimi.tool_transcript_tests \
  hermes_kawarimi.skills_extract_tests hermes_kawarimi.skills_mapper_tests \
  hermes_kawarimi.skills_install_tests hermes_kawarimi.memory_providers_tests \
  hermes_kawarimi.mem0_api_tests hermes_kawarimi.kanban_tests \
  hermes_kawarimi.embeddings_tests hermes_kawarimi.libsql_store_tests \
  hermes_kawarimi.workspace_files_tests hermes_kawarimi.wizard_tests \
  hermes_kawarimi.config_tests hermes_kawarimi.loader_tests \
  hermes_kawarimi.loader_populate_tests hermes_kawarimi.loader_skills_tests \
  hermes_kawarimi.cli_tests
```

All eighteen suites are registered in `.gitlab/scripts/python_tests.py`, so the
CI `python-unit` job runs them — a suite missing from `ROOT_SUITES` runs nowhere
even when it passes locally.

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
against a real loopback server; `libsql_store_tests` populates a real SQLite
database built from `libsql_migrations.rs`, so a schema/writer divergence fails
the suite; `workspace_files_tests` covers the symlink, row-owned, credential
and idempotency rules; `mem0_api_tests` proves the home can never choose the
endpoint and the key never reaches a warning; `wizard_tests` covers every
pre-write refusal and the non-TTY prompt fallback. Only true live
writes (real DB + mt-admin) are deferred to host rehearsal.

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

The UPDATE now clears `indexed_at` and deletes that document's chunks in the
same transaction, so content and index state move together (and roll back
together). Every imported document carries `metadata.kawarimi_index_version =
1`. A completely identical, versioned, indexed re-import keeps its current
chunks; an unversioned row invalidates once even when the body is identical,
because it may be a stamped row left by the pre-fix importer. Rows already
marked stale are invalidated and have any old chunks retired too, whether or
not their body matches. Thus the first fixed re-import also heals previously
affected rows without unnecessarily invalidating known-current projections.

The next tenant start drains the pending repair queue in bounded **100-row
batches**, rather than relying on a single pass or enabling the tenant's
heartbeat. Empty replacements are covered too: the sweep selects an empty
document while it still owns chunks, so `replace_chunks` retires the old
searchable text instead of leaving it behind. A row that fails to rebuild
stays pending and is reported in the daemon log; startup follow-up does not
silently treat it as complete.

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
  container pulls). It applies to a libSQL tenant too (the sentinel is read
  from the database file).
- The tenant's own embedding env decides whether vectors are written at import:
  `EMBEDDING_ENABLED`, `EMBEDDING_PROVIDER`, `EMBEDDING_MODEL`,
  `EMBEDDING_DIMENSION`, `EMBEDDING_BASE_URL`, `OLLAMA_BASE_URL`,
  `OPENAI_API_KEY`. With none of them the chunks land unembedded and the
  runtime's `backfill_embeddings` fills them.
- `workspace_files.MAX_FILES` / `MAX_TOTAL_BYTES` / `MAX_FILE_BYTES` bound the
  copy (200k files, 8 GiB, 256 MiB per file); `kanban.MAX_KANBAN_TASKS` /
  `MAX_PER_TASK_ROWS` bound a board read.

## Scope

**v1 (Phase 1):** memory markdown, conversations/messages, credentials, curated
settings; PostgreSQL only (fails closed on libsql, matching Kawarimi).

**Phase 2 (skills — DONE):** Hermes `skills/` → LunarWing `skills/<name>/`
(flattened, frontmatter translated, sidecars carried, installed on `--apply`
with a source-vs-installed selection check).

**Phase 2 (memory providers — DONE):** Mem0 OSS (local Qdrant) and Enfold
(`memory_store.db`) facts → one `memory_documents` row each.

**Phase 2 (kanban — DONE):** `kanban.db` cards → `agent_jobs`
(`source='hermes'`), child tables → `job_events`.

**Phase 2 (embeddings — DONE):** `memory_chunks` projections rebuilt and
re-embedded at import for the documents a run changed, with the runtime's own
chunking and provider calls.

**Phase 2 (libsql — DONE):** `DATABASE_BACKEND=libsql` tenants populated in
SQLite dialect; a remote replica is refused rather than guessed.

**Phase 2 (workspace files — DONE):** `<home>/workspace` (+ `--copy-dir`) →
`<LUNARWING_BASE_DIR>/workspace`, symlinks never followed, row-owned names and
plaintext credentials skipped.

**Phase 2 (wizard — DONE):** `wizard` asks for every choice against the real
source counts and validates before anything is written.

**Phase 2 (Mem0 API — DONE):** platform / self-hosted stores read over HTTP via
the operator-supplied `--mem0-api-base`.

**Still out of scope:** Hermes executable skills → LunarWing wasm tools;
secret decrypt-verify in the loader; a live tenant rehearsal of skill
selection. See `docs/proposals/HERMES-KAWARIMI-ADAPTER.md`.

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
| Workspace files | symlinks copied as links (never followed), symlinked directories not descended, special files skipped, row-owned names and plaintext credentials (`.env`, `auth.json`) skipped, a destination behind a symlinked ancestor refused |
| Mem0 API endpoint | operator-supplied only (`--mem0-api-base`); a host in the home is never dialled, plaintext HTTP is refused off loopback, and the key never reaches a warning, a log line or the report |
| `kanban.db` | opened `mode=ro` through a percent-encoded URI; a card becomes an inert `source='hermes'` job, never a `direct` job the scheduler would try to run |
| libSQL tenant | written through the standard `sqlite3` module at the tenant's own database path; a `LIBSQL_URL` remote replica is refused instead of written blind |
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
- **A libSQL remote replica is not populated.** `LIBSQL_URL` needs a daemon
  built with `libsql-remote-replica`, which the importer cannot verify, so the
  tenant is left provisioned but unpopulated.
- **libSQL message order is insertion order.** The PostgreSQL path repairs
  tied timestamps with `write_order`; libSQL has no such column, so two source
  messages sharing a timestamp keep their write order and a re-import that
  reorders them is not corrected.
- **Imported jobs are inert.** A card is history: cancelling or restarting it
  through the job API will not find a scheduler runtime, because the work was
  never LunarWing's.
- **The selection check is a file comparison.** `skills_install.verify_selection`
  compares the original Hermes manifest with the installed one, and the
  budget check models discovery and the two selectors separately. Neither
  proves a live tenant selected a skill; that still needs a tenant rehearsal.
- **Provider reads are slow on large stores.** Decoding every Qdrant point is
  linear in the collection (about 8s for 7,000 points on the reference host),
  and a Mem0 API read is linear in the store's page count.
- **The workspace copy is not a full home copy.** Only `<home>/workspace` and
  explicit `--copy-dir` roots are copied; anything else in the home (logs,
  caches, plugins) is left behind by design.

