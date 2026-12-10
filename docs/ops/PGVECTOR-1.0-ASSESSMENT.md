# pgvector 1.0 assessment (WI#1121)

Assessment date: 2026-12-10. Branch: `rarity/kimi-wi1121-20261210-1800`.
Base commit: `d5d6af299218e83a620599a08b2b48eeb6953a69`.

This is a research/assessment record, not a migration. No code change is in
scope for WI#1121. Everything below was re-verified from this checkout and
from upstream on 2026-12-10; the numbers and digests are reproducible with
the commands in [How to re-verify](#how-to-re-verify).

## Short answer

**The reported 1.0 is the PostgreSQL `vector` extension, and it is released.**
The Rust `pgvector` crate is *not* 1.x — crates.io still reports
`max_version = 0.4.2`. So the premise is half true: the server extension
exists at 1.0.0, the client crate does not have a 1.x at all.

**Recommendation: treat 1.0.0 as an optional, low-cost bump. Do not adopt it
as a product change now.** It buys LunarWing nothing it currently uses (there
is no vector index anywhere in the tree), the wire format it depends on is
byte-identical, and the SQL upgrade is a single `CREATE FUNCTION`. The only
thing that actually needs attention is that the *dev* surfaces already drifted
onto 1.0.0 + Debian trixie on 2026-12-08 without any in-repo record.

## Q1 — Which 1.0, and is it released?

| Artifact | Status | Evidence |
|---|---|---|
| PostgreSQL `vector` extension | **1.0.0 released 2026-12-08** | `pgvector/pgvector` CHANGELOG `## 1.0.0 (2026-12-08)`; `1.0.1` exists only as `(unreleased)`; Docker Hub published `1.0.0-pg16-bookworm` at `2026-12-08T09:59Z` and `1.0.0-pg16` / `pg16` at `2026-12-08T10:08Z` |
| Rust `pgvector` crate | **no 1.x; 0.4.2 is the max** | crates.io API: `max_version = 0.4.2`, `newest_version = 0.4.2`, `updated_at = 2026-05-22`; version list ends at `0.4.2` |

The crate side of the WI's premise is false as filed; the extension side is
true. There is no "both".

## Q2 — What changed that matters to LunarWing?

Almost nothing, because LunarWing has **no vector index at all**:

- `grep -rn 'hnsw\|ivfflat' ic/src` → **0 matches**.
- The only index in the whole tree is the one V9 drops:
  `ic/migrations/V1__initial.sql:208-209`.
- Both query sites are plain `ORDER BY embedding <=> $n` with no distance
  predicate: `ic/src/workspace/repository.rs:891,896,1042,1047` and
  `ic/src/db/postgres.rs:1623,1626`.

Consequently the bulk of 1.0.0's notes are **inert here**:

| 1.0.0 change | Applies to LunarWing? |
|---|---|
| Iterative HNSW scans enabled by default | No — no HNSW index |
| IVFFlat default probes → `sqrt(lists)` | No — no IVFFlat index |
| Async I/O for indexes | No — no index; also `effective_io_concurrency` is never set in-repo (`grep` over `ic/scripts`, `ic/src`, `docs/ops` → 0 hits) |
| Vacuum progress for indexes | No |
| NaN ordering / "index scans without LIMIT" fixes | No |
| HNSW distance-filter performance regression (upgrade warning) | **Cannot bite**: no index, and no first-party `WHERE … <-> … < n` filter anywhere in `ic/src` |
| `vector_dims(sparsevec)` added | Only new catalog object; LunarWing uses no `sparsevec` |
| Dropped support for Postgres 13/14 | No — daemon floor is 15 (`ic/src/db/mod.rs:255`, `ic/src/setup/wizard.rs:944`); tenants pin 16 |
| Docker tags default to Trixie | **Yes — this is the real finding**, see [below](#the-two-things-that-do-matter) |
| `halfvec` / `bit` performance work | No — neither type is used |

**Unconstrained `vector` behaviour (what V9 relies on) is unchanged.** The
README sentence "you can only create indexes on rows with the same number of
dimensions (using expression and partial indexing)" is verbatim identical in
0.8.7 (line 839) and 1.0.0 (line 796) — expression/partial indexing was never
new. `VECTOR_MAX_DIM` is `16000` in both `src/vector.h`.

One behavioural change does exist in the input parser, and it is a tightening
rather than a loosening: the guard in `vector_in` changed from
`if (dim == VECTOR_MAX_DIM)` (0.8.7 `src/vector.c:211`) to
`if (dim >= VECTOR_MAX_DIM)` (1.0.0 `src/vector.c:206`). Same error message,
same effective ceiling of 16000 in practice — 0.8.7 could parse a 16000-dim
literal and then fail the `CheckDim` guard at `src/vector.c:102`, so no
working 16000-dim value becomes invalid. Irrelevant to LunarWing's
768/1024/1536/3072-dim models.

## Q3 — Does the Rust crate need a bump, and does 0.4.2's type mapping hold?

**No bump is needed, and none is available** (crates.io max is 0.4.2).

**The type mapping holds.** The binary `vector` wire format is unchanged:

- The `vector_recv` / `vector_send` region of `src/vector.c` is
  **byte-identical** between v0.8.7 and v1.0.0 (1039 bytes, verified by
  region diff). Both send `int16 dim`, `int16 unused = 0`, then `dim × float4`.
- The `Vector` struct layout is identical (`vl_len_`, `int16 dim`,
  `int16 unused`, `float x[]`).
- The vendored crate reads exactly that shape:
  `ic/vendor/pgvector/src/vector.rs:44-58` (`from_sql`: `u16` dim, `u16`
  unused-must-be-0, then `f32::from_be_bytes`) and
  `ic/vendor/pgvector/src/postgres_ext/vector.rs:18-30` (`to_sql`: `put_u16`
  dim, `put_u16(0)`, `put_f32` per element). `accepts()` matches on
  `ty.name() == "vector"`, which is unchanged.

The rest of the 1.0.0 C refactor is a relocation, not a protocol change: the
distance kernels moved out of `vector.c` into the new `src/vecutils.c`, and
`vector_cmp_internal` / `PrintVector` were dropped from `vector.h`. Neither
is referenced from `sql/vector.sql` in either tag (only the new
`sparsevec_vector_dims` is, and only in 1.0.0), so an existing catalog on a
new `vector.so` has nothing dangling.

Nothing in `ic/Cargo.toml` / `ic/Cargo.lock` changes, so **no
`ic/scripts/refresh-vendor.sh` run and no `ic/vendor/` diff is required.**

## Q4 — Does V9's trade-off become revisitable?

**No. V9's decision stands, and 1.0.0 makes it no more revisitable than 0.8.7
was.** The index-dimension constraint is verbatim identical in both READMEs;
1.0.0 adds no way to index an unconstrained `vector` column. The
`memory_chunks.embedding` column stays `vector` (V9) and
`reflex_patterns.embedding` stays `vector` (V20), both unindexed, both served
by exact sequential cosine distance.

If that ever changes, the only levers are the same ones 0.8.7 already offered:
expression or partial indexes per fixed dimension. That would be a separate
design item, not a pgvector 1.0 adoption item.

## Q5 — Image tag bump and existing-tenant migration cost

### The two things that do matter

**(a) [MED] The dev surfaces have already drifted, in two dimensions.**
The reviewed tenant digest
`pgvector/pgvector:pg16@sha256:484e838076e04939d27d3e176e91c86eea96236126023be8d3059761122e579f`
(`ic/scripts/lunarwing-mt-admin.sh:179`, `.gitlab/ci/rust.yml:316`,
`REVIEWED_PG_IMAGE` at `.gitlab/scripts/validate_config.py:29-32`) is
byte-identical to the `0.8.7-pg16-bookworm` tag. Meanwhile the **floating**
`pg16` tag used by `ic/docker-compose.yml:4` and
`ic/scripts/lunarwing-xmpp-test-env.sh:744` now resolves to
`sha256:e6d8e5e37ceb25639628e11ca011b90ff6f2b7beb9c2698b2575f3b0038a4c30`
— which is exactly the `1.0.0-pg16` (trixie) index. So a dev database created
today is **pgvector 1.0.0 on Debian 13**, while every tenant and CI are
**0.8.7 on Debian 12**. Verified image env:

| Image | `PG_VERSION` | base |
|---|---|---|
| pinned `sha256:484e8380…` (`0.8.7-pg16-bookworm`) | `16.16-1.pgdg12+1` | bookworm |
| floating `pg16` == `1.0.0-pg16` | `16.16-1.pgdg13+1` | trixie |
| `1.0.0-pg16-bookworm` | `16.16-1.pgdg12+1` | bookworm |

`docs/ops/POSTGRESQL-VERSION-INVENTORY.md` describes that row as merely
"floating" and reassures that a fresh pull "may resolve to a patched 16.x".
That is now wrong in a stronger way: a fresh pull changes the **pgvector major
version and the Debian base**, not just a patch level. Nothing in-repo
acknowledges the 1.0 release
(`grep -rn '1\.0\.0-pg16\|pgvector 1\.0'` excluding `ic/vendor/` → 0 hits).

**(b) [MED] The image-refresh gate cannot see the migration cost 1.0.0
actually imposes.** `refresh_tenant_postgres_image`'s gates are `pg_isready`,
a present `pg_extension` row, a real `SELECT '[1,2,3]'::vector`, and
`server_version_num >= 160016`
(`ic/scripts/mt-admin-lib/11-postgres.sh:430-437`, `:446-462`, `:465-487`).
Nothing checks the image's Debian base or the glibc collation. pgvector's own
Dockerfile proves the base is part of the release: v0.8.7 sets
`ARG DEBIAN_CODENAME=bookworm`, v1.0.0 sets `trixie`, and the CHANGELOG lists
"Updated Docker tags to use Trixie by default". Moving a bookworm-created
datadir onto a trixie image changes the glibc collation provider, which is
what makes PostgreSQL record `datcollversion` and warn that collation-dependent
indexes need `REINDEX`. LunarWing has such indexes — collation-dependent ones
include `users.email TEXT UNIQUE` (`ic/migrations/V14__users.sql:8`),
`idx_user_identities_email` (`ic/migrations/V17__user_identities.sql:23`),
`UNIQUE (provider, provider_user_id)` (`ic/migrations/V17__user_identities.sql:19`),
`reflex_patterns UNIQUE(user_id, normalized_pattern)`
(`ic/migrations/V19__reflex_patterns.sql:16`), and the text-path indexes in
`V1__initial.sql` (e.g. `idx_conversations_channel`). Note that
`api_tokens.token_hash` is `BYTEA` (`V14__users.sql:22,31`) and the
`content_tsv` GIN is a `tsvector`, so those two are *not* collation-dependent;
the ones listed above are. `grep -rn 'collation\|datcollversion'` over
`11-postgres.sh`, `lunarwing-mt-admin.sh` and
`docs/ops/MULTITENANCY-PRODUCTION.md` → 0 hits, so a base swap would pass the
gate silently and the operator would learn about it from a server log.

### The cheap fix, which also answers the image-tag question

pgvector publishes a base-explicit **`1.0.0-pg16-bookworm`** tag:

```
docker.io/pgvector/pgvector:1.0.0-pg16-bookworm
  index digest sha256:074426f828739ebf16d1f67451d784117337662be1b699f255346cfbfbb7f281
  created 2026-12-08T09:59:36Z, PG_VERSION 16.16-1.pgdg12+1 (bookworm)
```

A future reviewed digest should name **that** variant rather than the default
(trixie) index, keeping glibc identical. Alongside it, add a one-line preflight
assertion comparing the pulled image's `/etc/os-release` `VERSION_CODENAME`
against the retained volume's, so a base swap can never pass the gate unseen.
That is follow-up work, not part of this item.

### Existing-tenant migration cost

Small, and the operator recipe already documented transfers unchanged:

- The extension upgrade script is **one statement**:
  `sql/vector--0.8.7--1.0.0.sql` is 7 lines, containing only
  `CREATE FUNCTION vector_dims(sparsevec)` plus its `COMMENT`. For scale, the
  0.8.6→0.8.7 script is 296 lines with 147 `COMMENT ON` statements and no
  other DDL.
- `ALTER EXTENSION vector UPDATE` stays **operator-run**, exactly as
  `docs/ops/MULTITENANCY-PRODUCTION.md:1008` already documents. The
  catalog-vs-image independence note there still holds: the server loads
  `vector.so` from the replacement image while the catalog keeps its version.
- Per-tenant commands (unchanged from the existing runbook):

  ```bash
  sudo ic/scripts/lunarwing-mt-admin.sh pg-image-status <tenant>
  sudo ic/scripts/lunarwing-mt-admin.sh psql <tenant> -Atc \
    "SELECT extversion FROM pg_extension WHERE extname = 'vector'"
  sudo ic/scripts/lunarwing-mt-admin.sh psql <tenant> -v ON_ERROR_STOP=1 \
    -c 'ALTER EXTENSION vector UPDATE'
  ```

- No dump/restore. No daemon restart. No Rust rebuild. No vendor refresh.
- The one real cost is the **base change**, and only if a future reviewed
  digest picks the trixie default instead of the bookworm variant: a
  `REINDEX` of the collation-dependent indexes listed in (b). Choosing
  `1.0.0-pg16-bookworm` avoids it entirely.

## Q6 — Should a minimum extension version be enforced?

**Not as part of adopting 1.0.0.** Today only availability is checked
(`SELECT 1 FROM pg_available_extensions WHERE name = 'vector'` at
`ic/src/db/mod.rs:269` and `ic/src/setup/wizard.rs:957`), and mt-admin reads
`extversion` without comparing it to a floor
(`ic/scripts/mt-admin-lib/11-postgres.sh:469-476`).

Adding a floor now would be net-negative:

- The 1.0.0 SQL script is a single function LunarWing does not use, and the
  wire format is unchanged, so 1.0.0 provides no capability the daemon
  depends on.
- A floor would refuse pre-0.8.7 catalogs that are already healthy and in
  production — `docs/ops/POSTGRESQL-VERSION-INVENTORY.md` records `hermes` at
  `extversion 0.8.6` running fine against a 0.8.7 image.
- `1.0.1` is already queued upstream as unreleased, so any floor written now
  would be chasing a moving target.

Enforce a floor **only** when a concrete 1.0.0 feature is adopted and depends
on it. When that happens, the check belongs next to the existing availability
check with a migration-path hint — not in the mt-admin refresh gate, which is
an image operation and deliberately does not touch the catalog.

## Recommendation and follow-ups

1. **Do not adopt 1.0.0 as a product change in this cycle.** No daemon, crate,
   migration, or tenant action is required. Record the decision; close.
2. **At the next reviewed-PostgreSQL refresh**, prefer the base-explicit
   `1.0.0-pg16-bookworm` digest so glibc stays identical, and keep the three
   references (`lunarwing-mt-admin.sh:179`, `.gitlab/ci/rust.yml:316`,
   `validate_config.py:29-32`) in one change as
   `POSTGRESQL-VERSION-INVENTORY.md` already requires.
3. **File a follow-up item (MED)** to pin or document the floating dev
   surfaces — `ic/docker-compose.yml:4` and
   `ic/scripts/lunarwing-xmpp-test-env.sh:744` — so a dev database stops
   silently moving to a different pgvector major and Debian base than the
   product. Update the `POSTGRESQL-VERSION-INVENTORY.md` row that calls that
   tag merely "floating".
4. **File a follow-up item (MED)** to add a base-codename preflight to
   `refresh_tenant_postgres_image` so a bookworm→trixie swap cannot pass the
   health gate unseen.
5. **Leave the extension catalog where it is** unless an operator specifically
   wants `vector_dims(sparsevec)`. No minimum-version floor.

## How to re-verify

```bash
# Rust crate: max version
curl -sS 'https://crates.io/api/v1/crates/pgvector' | jq '.crate.max_version'

# Extension: release list and 1.0.0 notes
curl -sSL https://raw.githubusercontent.com/pgvector/pgvector/master/CHANGELOG.md | head -32
curl -sSL https://raw.githubusercontent.com/pgvector/pgvector/v1.0.0/README.md \
  | sed -n '/^## Upgrade Notes/,/^## Thanks/p'

# Wire format: recv/send region is byte-identical between the tags
for v in v0.8.7 v1.0.0; do
  curl -sSL "https://raw.githubusercontent.com/pgvector/pgvector/$v/src/vector.c" -o "/tmp/$v.c"
done
diff -u /tmp/v0.8.7.c /tmp/v1.0.0.c | head -60

# Upgrade script size and content
curl -sSL https://raw.githubusercontent.com/pgvector/pgvector/v1.0.0/sql/vector--0.8.7--1.0.0.sql
curl -sSL https://raw.githubusercontent.com/pgvector/pgvector/v1.0.0/sql/vector--0.8.6--0.8.7.sql | wc -l

# Debian base per tag
for v in v0.8.7 v1.0.0; do
  curl -sSL "https://raw.githubusercontent.com/pgvector/pgvector/$v/Dockerfile" | grep DEBIAN_CODENAME
done

# In-repo state
grep -rn 'hnsw\|ivfflat' ic/src                 # expect 0
grep -rn '1\.0\.0-pg16\|pgvector 1\.0' docs ic --include=*.md --include=*.sh \
  --include=*.yml --include=*.rs | grep -v '^ic/vendor'   # expect 0
```

Docker Hub digests (verified 2026-12-10 via the registry API):

```bash
TOKEN=$(curl -sS 'https://auth.docker.io/token?service=registry.docker.io&scope=repository:pgvector/pgvector:pull' | jq -r .token)
for tag in 1.0.0-pg16-bookworm 1.0.0-pg16 0.8.7-pg16-bookworm pg16; do
  curl -sS -D- -o /dev/null -H "Authorization: Bearer $TOKEN" \
    -H 'Accept: application/vnd.oci.image.index.v1+json' \
    "https://registry-1.docker.io/v2/pgvector/pgvector/manifests/$tag" \
    | grep -i docker-content-digest
done
```
