# PostgreSQL version inventory (WI#744)

Survey date: 2026-11-17. Host: `ajhermes-z`. Branch:
`aj/kimi-wi744-20261117-0900`.

This is a point-in-time inventory of the PostgreSQL versions LunarWing runs
and accepts. It is not a policy change: the production pin and the security
floor it encodes were set by the
[2026-11-12 CVE audit](POSTGRESQL-2026-11-12-CVE-AUDIT.md) and remain as
described there. Re-run the checks in [How to check](#how-to-check) before
relying on the live rows.

## Short answer

There is no single version. The surfaces differ. The daemon floor is checked
by the daemon; the reviewed tenant/CI image pin is enforced by `ci-config`.

| Surface | Reference | Version | Enforced by |
|---|---|---|---|
| Daemon / setup prerequisite | any server, plus `vector` available | PostgreSQL **15 or later** | `ic/src/db/mod.rs:255`, `ic/src/setup/wizard.rs:944` |
| Multi-tenant production default | `docker.io/pgvector/pgvector:pg16@sha256:484e8380…` | **16.16**, pgvector **0.8.7** | `ic/scripts/lunarwing-mt-admin.sh:179`; floor gate `ic/scripts/mt-admin-lib/11-postgres.sh:430-444` |
| CI PostgreSQL integration lane | same pinned digest as production | **16.16** | `.gitlab/ci/rust.yml` `rust-test-postgres-integration` service; `.gitlab/scripts/validate_config.py` `REVIEWED_PG_IMAGE` and its service cross-check |
| CI PostgreSQL TLS KEX proof (`ic/tests/db_tls_kex_policy.rs`) | pgdg `trixie-pgdg` `postgresql-18`, installed per job by `.gitlab/scripts/install-pg-tls-kex-test-server.sh` | **18.x** (job-local, loopback only; not a service) | the same script; the harness fails (not skips) below 18 |
| Dev compose (`ic/docker-compose.yml`) | same pinned digest as production, override `LUNARWING_DEV_PG_IMAGE` | **16.16**, pgvector **0.8.7** | `ci-config`: `validate_dev_pg_image_pins` (WI#1122) |
| XMPP test env (`ic/scripts/lunarwing-xmpp-test-env.sh`) | same pinned digest as production, override `LUNARWING_TEST_PG_IMAGE` | **16.16**, pgvector **0.8.7** | `ci-config`: `validate_dev_pg_image_pins` (WI#1122) |
| Multica local test server (`ic/scripts/multica-local-test-server.sh:53`) | `pgvector/pgvector:pg17` | 17.x | nothing; separate multica schema, not LunarWing |

So: **the daemon only requires 15**, while the reviewed tenant image is
**PostgreSQL 16.16 with pgvector 0.8.7**, and the multi-tenant refresh path
refuses anything that is not major 16 with `server_version_num >= 160016`.
The two dev surfaces now default to that same reviewed digest — the floating
`pg16` tag they used crossed to pgvector 1.0.0 on Debian trixie on
2026-12-08; see [the WI#1122 section](#floating-pg16-tag-move-2026-12-08-wi1122).

## Why those two floors exist

- **15 is the schema floor.** `ic/migrations/V21__fix_null_agent_id_unique_constraint.sql:32`
  uses `UNIQUE NULLS NOT DISTINCT`, which PostgreSQL added in 15.
  `V1__initial.sql:6` creates the `vector` extension, so the server must also
  ship pgvector. The daemon and the setup wizard both check
  `SHOW server_version` and reject a major below 15.
- **16.16 is the security floor.** The 2026-11-12 PostgreSQL release fixed 43
  CVEs in the 16 line, and the tenant refresh path (`refresh-pg-image`) gates
  the image preflight and the running server on major 16 and
  `server_version_num >= 160016`. The emergency rollback knob
  (`LUNARWING_MT_PG_ALLOW_UNPATCHED`) acknowledges an older 16.x for one exact
  tenant; see [the audit](POSTGRESQL-2026-11-12-CVE-AUDIT.md).

The CI lane and mt-admin are pinned to the *same* digest, and
`validate_config.py` fails the pipeline if either reference drifts from the
other. The digest resolves to PostgreSQL 16.16 (Debian 16.16-1.pgdg12+1) and
pgvector 0.8.7; the pull-and-report evidence is in
[the audit](POSTGRESQL-2026-11-12-CVE-AUDIT.md#scope-and-image-verification).

The TLS KEX row is deliberately a second, local server rather than a change to
the reviewed tenant image: `ic/tests/db_tls_kex_policy.rs` steers the TLS 1.3
group list through `ssl_ecdh_curve`, which PostgreSQL reads as a group list
only from 18, and the hybrid group it asserts on needs OpenSSL >= 3.5. The
job's `DATABASE_URL` still targets the reviewed 16.16 service.

## Live inventory on this host, 2026-11-17 snapshot

This is the point-in-time row set from the WI#744 survey, not the current
state. `hermes` was refreshed and a third tenant appeared afterwards; the
current rows are in [the 2026-11-19 re-verification](#re-verification-2026-11-19-wi780).

Tenants come from `/etc/lunarwing/ports.json`; both were inspected read-only
with mt-admin.

| Tenant | `server_version` | `server_version_num` | pgvector | Container image reference | Image ID | Quadlet `Image=` |
|---|---|---|---|---|---|---|
| `antelope` | 16.16 (Debian 16.16-1.pgdg12+1) | 160016 | 0.8.7 | `docker.io/pgvector/pgvector@sha256:484e8380…` | `b0108689bf51…` | pinned digest |
| `hermes` | 16.14 (Debian 16.14-1.pgdg12+1) | 160014 | 0.8.6 | `docker.io/pgvector/pgvector:pg16` | `8e5355e9ff39…` | floating `pg16` tag |

`antelope` is at the reviewed pin. `hermes` is **below the 160016 security
floor** and still carries a floating reference, so the next `podman pull`
would change its server version without any LunarWing-side record of the
transition.

### Findings

1. **`hermes` needed `refresh-pg-image`.** Its quadlet and container still used
   the legacy floating `pg16` tag, so it was never moved onto the reviewed
   digest and was running 16.14 with pgvector 0.8.6. Refresh is deliberately
   explicit: the quadlet fixture asserts that a legacy floating reference is
   retained, not silently switched to the pin
   (`ic/scripts/tests/test-mt-admin-pg-quadlet-image.sh:44`). A fresh
   `pgvector/pgvector:pg16` pull *today* does **not** resolve to a patched
   16.x: the floating tag crossed to pgvector 1.0.0 on Debian trixie on
   2026-12-08, so it is now ahead of the reviewed digest by an extension
   major and a Debian release. See
   [the 2026-12-08 floating-tag move](#floating-pg16-tag-move-2026-12-08-wi1122).
2. **Dev-only surfaces were unpinned by design, and are now pinned.** At the
   time of this survey `ic/docker-compose.yml` and the XMPP test env used the
   floating `pg16` tag, and `hermes` is what that drift looks like after an
   image is left alone. WI#1122 pinned both to the reviewed digest (with
   `LUNARWING_DEV_PG_IMAGE` / `LUNARWING_TEST_PG_IMAGE` overrides) and added a
   `ci-config` cross-check, because the 2026-12-08 tag move showed the
   "throwaway database" argument does not survive a registry repoint: a dev
   database built from the tag was no longer evidence about production's
   extension behaviour in *either* direction.
3. **The multica test server is not a LunarWing database.** It runs
   `pgvector/pgvector:pg17` for the Lunartica/multica bridge schema; do not
   read that as a LunarWing 17 migration or copy it into tenant setup.
4. **pgvector follows the data directory, not the image.** A database created
   under an older image keeps its extension version (0.8.6 on `hermes`); only
   fresh databases get the image's packaged 0.8.7. `refresh-pg-image`
   deliberately does **not** run `ALTER EXTENSION vector UPDATE`.

## Floating `pg16` tag move, 2026-12-08 (WI#1122)

The floating `pgvector/pgvector:pg16` tag was repointed on **2026-12-08** to a
new OCI index. This is recorded because it is the first time the floating tag
moved by an **extension major and a Debian release**, not by a patch, and
nothing in-repo acknowledged it until this section.

### What the registry serves

Verified read-only against `registry-1.docker.io` on 2026-12-10 (anonymous pull
token, manifest `Accept` set to the OCI index type). Digests are the
`Docker-Content-Digest` response header for each tag:

| Tag | Index digest | Resolves to |
|---|---|---|
| `pgvector/pgvector:pg16` (floating) | `sha256:e6d8e5e37ceb25639628e11ca011b90ff6f2b7beb9c2698b2575f3b0038a4c30` | identical to `1.0.0-pg16-trixie` |
| `pgvector/pgvector:1.0.0-pg16-trixie` | `sha256:e6d8e5e37ceb…` | pgvector **1.0.0**, PostgreSQL 16.16-1.pgdg**13**+1 (Debian trixie) |
| `pgvector/pgvector:1.0.0-pg16-bookworm` | `sha256:074426f828739ebf16d1f67451d784117337662be1b699f255346cfbfbb7f281` | pgvector **1.0.0**, Debian bookworm |
| `pgvector/pgvector:0.8.7-pg16-bookworm` | `sha256:484e838076e04939d27d3e176e91c86eea96236126023be8d3059761122e579f` | **the reviewed pin** (16.16, 0.8.7, bookworm) |

The floating tag's amd64 config blob (`created` `2026-12-08T10:08:00Z`) sets
`PG_VERSION=16.16-1.pgdg13+1`, which is the trixie build. The reviewed digest
is byte-identical to the `0.8.7-pg16-bookworm` tag, so the pin did **not**
move: every tenant and every CI run stayed on 16.16 / 0.8.7 / bookworm.

### What changed in-repo

`ic/docker-compose.yml` and `ic/scripts/lunarwing-xmpp-test-env.sh` both built
their throwaway database from the floating tag, so a dev database created
between 2026-12-08 and this change was pgvector 1.0.0 on Debian 13 while every
tenant was 0.8.7 on Debian 12. A bug reproduced on compose could therefore fail
to reproduce on a tenant, and vice versa.

Both surfaces are now pinned to the reviewed digest:

- `ic/docker-compose.yml` — `image:
  ${LUNARWING_DEV_PG_IMAGE:-docker.io/pgvector/pgvector:pg16@sha256:484e8380…}`
- `ic/scripts/lunarwing-xmpp-test-env.sh` — `PG_IMAGE="${LUNARWING_TEST_PG_IMAGE:-docker.io/pgvector/pgvector:pg16@sha256:484e8380…}"`,
  passed to `docker run`.

The overrides exist for a deliberate, temporary reproduction against a
different image (for example the floating tag, to test pgvector 1.0.0
behaviour before a tenant bump). An override is **not** a reviewed version:
reproduce on the pin by default, and record any override in the bug or work
item that needed it.

`ci-config` now enforces both defaults through `validate_dev_pg_image_pins`
(`.gitlab/scripts/validate_config.py`, called from
`validate_ci_tool_image_pins`; tests in
`.gitlab/tests/test_goal1_ci.py::DevPgImagePinTests`). It rejects a tag-only
default outright, so the floating tag cannot be reintroduced as a default
without failing the pipeline.

### If a pgvector 1.0.0 bump is wanted

The reviewed pin is still 0.8.7. Bumping the extension major is a separate
change that must go through [Bumping the reviewed
version](#bumping-the-reviewed-version) — the same three references plus a
per-tenant `refresh-pg-image` — and the base-explicit
`1.0.0-pg16-bookworm` tag
(`sha256:074426f828739ebf16d1f67451d784117337662be1b699f255346cfbfbb7f281`)
is the base-stable candidate if a 1.0.0 bump is taken without also moving
tenants to trixie. Do not read this section as a decision to bump: none was
taken.

## Re-verification 2026-11-19 (WI#777)

The 2026-11-17 rows above were recorded on `ajhermes-z` and are not re-verified
here. This section records what a second host could prove.

Host `colgatev` (OpenRC `0.63.3`, rootless Podman `6.1.4`), read-only
`pg-image-status` before any change:

| Tenant | Before | After | Disposition |
|---|---|---|---|
| `dash` | 16.15, floating `pgvector/pgvector:pg16`, image `f1447071e6c8…`, pgvector 0.8.7 | 16.16, pinned `…@sha256:484e8380…`, image `b0108689bf51…`, pgvector 0.8.7 | `refresh-pg-image dash` on 2026-11-19; the daemon and PostgreSQL service were started before and after, and the named data volume was retained |
| `antelope` | 16.16, pinned digest, image `b0108689bf51…`, pgvector 0.8.7 | unchanged | already at the reviewed pin; no refresh needed |
| `mcpvalidation` | — | — | not present in `/etc/lunarwing/ports.json` at re-verification; recorded as removed, not left uninspected |

`dash` is the WI#664 row that was left uninspected: it was below the `160016`
floor and still carried a floating reference, so it was exposed to the CVEs
fixed between 16.15 and 16.16 until this refresh.

`antelope` in this table is the tenant of that name as this re-verification
recorded it on `colgatev`; the 2026-11-13 audit of that host listed only
`dash` and `mcpvalidation`. `ajhermes-z` has its own tenant named `antelope`
(the 2026-11-17 table above). The two rows describe different hosts, and the
`ajhermes-z` rows are not re-verified here: that host was not reachable from
`colgatev`. The 16.14 record of `hermes` there remains unverified and is a
per-host follow-up (WI#780), not an assumed closure. That follow-up is
recorded in [the WI#780 section](#re-verification-2026-11-19-wi780).

The pgvector extension question is answered with evidence in
[the audit](POSTGRESQL-2026-11-12-CVE-AUDIT.md#re-verification-2026-11-19-wi777):
a 0.8.6 catalog survives the image swap on the new library, and the shipped
`ALTER EXTENSION vector UPDATE` path changes catalog comments only.

## Re-verification 2026-11-19 (WI#780)

Host `ajhermes-z` (Arch Linux, systemd `262.2-1-arch`, kernel `6.18.54-2-lts`,
rootless Podman `6.2.0`, systemd user units). Tenant list from
`/etc/lunarwing/ports.json`: `hermes`, `antelope`, `barracuda`. Each was
inspected with `pg-image-status`, `psql`, and the rendered Quadlet; the
before/after rows below come from `pg-image-status` and
`SHOW server_version_num` plus `pg_extension`.

| Tenant | Before | After | Disposition |
|---|---|---|---|
| `hermes` | 16.14 / `160014`, floating `pgvector/pgvector:pg16`, image `8e5355e9ff39…`, pgvector 0.8.6 | 16.16 / `160016`, pinned `…@sha256:484e8380…`, image `b0108689bf51…`, pgvector installed 0.8.6 / available 0.8.7 | `refresh-pg-image hermes` on 2026-11-19; daemon and PostgreSQL were active before and after, and the named volume `lunarwing-pg-hermes` was retained |
| `antelope` | 16.16 / `160016`, pinned digest, image `b0108689bf51…`, pgvector 0.8.7 | unchanged | already at the reviewed pin; no refresh needed. Registry `created_at` is `2026-11-19T03:15:13Z`, so this row is newer than the 2026-11-17 snapshot above |
| `barracuda` | 16.16 / `160016`, pinned digest, image `b0108689bf51…`, pgvector 0.8.7 | unchanged | not present at the 2026-11-17 survey (registry `created_at` `2026-11-19T15:15:56Z`); already on the reviewed pin, no refresh needed |

All three Quadlet units now name the reviewed digest
(`docker.io/pgvector/pgvector:pg16@sha256:484e8380…`); no tenant on this host
keeps a floating `pg16` reference. The `hermes` data directory survived the
swap on the same volume: `public` still had 35 tables and `memory_chunks` 9
rows, the container mounts `lunarwing-pg-hermes` at
`/var/lib/postgresql/data`, and the daemon's `/health` returned `200`.

`refresh-pg-image` does not run `ALTER EXTENSION vector UPDATE`, and it was
not run here: `hermes` keeps a 0.8.6 catalog while the replacement image
packages 0.8.7, which [the audit](POSTGRESQL-2026-11-12-CVE-AUDIT.md#re-verification-2026-11-19-wi777)
showed loads the new `vector.so` and needs the SQL step only for catalog
comments. That step stays operator-run, after backup, per tenant.

### Re-check 2026-11-20 (WI#780)

Read-only re-check on `ajhermes-z`; nothing was changed. `pg-image-status`,
`psql` and the rendered Quadlets were read per tenant, sequentially:

| Tenant | `server_version` | `server_version_num` | pgvector `extversion` | Image ID | Quadlet `Image=` |
|---|---|---|---|---|---|
| `hermes` | 16.16 (Debian 16.16-1.pgdg12+1) | 160016 | 0.8.6 | `b0108689bf51…` | pinned `…@sha256:484e8380…` |
| `antelope` | 16.16 (Debian 16.16-1.pgdg12+1) | 160016 | 0.8.7 | `b0108689bf51…` | pinned `…@sha256:484e8380…` |
| `barracuda` | 16.16 (Debian 16.16-1.pgdg12+1) | 160016 | 0.8.7 | `b0108689bf51…` | pinned `…@sha256:484e8380…` |

A search of every `pgvector` `Image=` line under
`/home/*/.config/containers/systemd/` returned exactly three units at that
pass, each naming the reviewed digest: no tenant on this host kept a floating
`pg16` reference. `ALTER EXTENSION vector UPDATE` was not run, so `hermes`
still reports 0.8.6 installed against 0.8.7 available, as described above.

### Fourth tenant, 2026-11-20 05:00Z (WI#780)

The 03:00Z pass above described the `ajhermes-z` registry as it stood then.
A tenant `camel` was registered afterwards — registry `created_at`
`2026-11-20T03:15:43Z` — so the three-tenant statement is a statement about
that pass, not about the host. The same read-only commands were run for it,
sequentially with the three above:

| Tenant | `server_version` | `server_version_num` | pgvector `extversion` | Image ID | Quadlet `Image=` |
|---|---|---|---|---|---|
| `camel` | 16.16 (Debian 16.16-1.pgdg12+1) | 160016 | 0.8.7 | `b0108689bf51…` | pinned `…@sha256:484e8380…` |

The container runs from the reviewed digest, mounts the named volume
`lunarwing-pg-camel` at `/var/lib/postgresql/data`, and holds the `vector`
extension at 0.8.7. The tenant was registered at `03:15:43Z`, after the pin
became the mt-admin default, and its Quadlet names the digest; its image never
needed a refresh, and nothing was changed.

`/etc/lunarwing/ports.json` now lists four tenants (`hermes`, `antelope`,
`barracuda`, `camel`), and all four `pgvector` `Image=` lines under
`/home/*/.config/containers/systemd/` name the reviewed digest, so no tenant
on this host keeps a floating `pg16` reference. `ALTER EXTENSION vector UPDATE`
was still not run; `hermes` remains the only tenant whose catalog is 0.8.6.
The tenant list on this host is host-local and grows with provisioning, so a
count recorded here is a count at the time of the pass.

### Other hosts

The box for every host other than `ajhermes-z` is not met and stays open. No
host beyond `ajhermes-z` was available to this author, so no other host was
inspected here, and none was attempted: the maintainer's 2026-11-19 decision
is that an agent uses only hosts it was given an account on. There is no fleet
host registry to work from either:
`/etc/lunarwing/ports.json` describes only the host it sits on,
`lunarwing-mt-admin.sh` has no cross-host enumeration, and no remote mt-admin
target (`LUNARWING_MT_ADMIN` or an SSH entry) is configured. Any host not
named in this document therefore stays **uninspected** — not patched, and not
covered by this host's result. Running the same three commands per tenant on
each remaining host, on systemd and OpenRC alike, needs an operator with an
account there.

The `colgatev` rows in the WI#777 section above are that host's own record and
are not re-verified from `ajhermes-z`.

The open question on this item about the `colgatev` row — whether that host
really holds a tenant `antelope`, since the 2026-11-13 audit listed only
`dash` and `mcpvalidation` — cannot be settled from `ajhermes-z`. The
`antelope` rows here and in the WI#777 section are separate tenants on
separate hosts; if the `colgatev` row is wrong, that host's registry read must
be redone by an operator with access there, not inferred from this host.

## How to check

```bash
# Per-tenant image reference, image ID, and live SELECT version()
sudo ic/scripts/lunarwing-mt-admin.sh pg-image-status <tenant>

# Machine-comparable version and extension version
sudo ic/scripts/lunarwing-mt-admin.sh psql <tenant> -Atc \
  "SHOW server_version_num; SELECT extversion FROM pg_extension WHERE extname='vector'"

# What the tenant's unit will pull next
sudo grep '^Image=' /home/<tenant>/.config/containers/systemd/lunarwing-pg-<tenant>.container
```

`pg-image-status` prints `server_version=unavailable` when the container is
down; that means *uninspected*, not patched.

To re-check what a `pgvector/pgvector` tag resolves to right now, without
pulling it (the same read-only registry query used for the
[2026-12-08 section](#floating-pg16-tag-move-2026-12-08-wi1122)):

```bash
token=$(curl -sS 'https://auth.docker.io/token?service=registry.docker.io&scope=repository:pgvector/pgvector:pull' \
  | python3 -c 'import json,sys; print(json.load(sys.stdin)["token"])')
curl -sS -D- -o /dev/null -H "Authorization: Bearer $token" \
  -H 'Accept: application/vnd.oci.image.index.v1+json, application/vnd.docker.distribution.manifest.list.v2+json' \
  https://registry-1.docker.io/v2/pgvector/pgvector/manifests/pg16 | grep -i docker-content-digest
```

## Bumping the reviewed version

Keep the references identical and land them in one change:

1. `PG_IMAGE` default in `ic/scripts/lunarwing-mt-admin.sh:179`.
2. The `rust-test-postgres-integration` service in `.gitlab/ci/rust.yml` (the job-local TLS KEX server in the row above is a separate PostgreSQL 18 installation, not this service).
3. `REVIEWED_PG_IMAGE` in `.gitlab/scripts/validate_config.py:29-32`.

Since WI#1122 the two dev surfaces are part of the same pin: a bump must also
move `ic/docker-compose.yml` and `PG_IMAGE` in
`ic/scripts/lunarwing-xmpp-test-env.sh`, or `ci-config` fails on
`validate_dev_pg_image_pins`. Bump the reviewed digest, not the override
variables — an override default is not a reviewed version.

Then run `refresh-pg-image <tenant>` per tenant and record the before/after
`pg-image-status` output as the audit asks. Do not change the 15 floor in
`ic/src/db/mod.rs` / `ic/src/setup/wizard.rs` unless the schema floor itself
moves; the production 16.16 gate lives in mt-admin, not in the daemon.
