# WI#1322 — Slim-profile external worker rehearsal on `soarin` (applejack)

> Preflight record, 2027-01-01 UTC. Branch `aj/kimi-wi1322-20270101-0900`, HEAD `06ea76808`.
> [Work item #1322](https://git.lunarwing.org/lunarwing/lunarwing2/-/work_items/1322).
>
> **Status: preflight complete, run NOT started.** No tenant was provisioned, no image
> was built, and no shared admin-store tag was changed. Four authorization gates
> (below) must be closed by the maintainer before a shared build may begin.

## Scope

The work item asks for a new test tenant `soarin` on this machine with all external
worker types enabled **without full toolchains** (slim), then testing all
functionality. This run is the slim counterpart to the full-toolchain rehearsal
SweetieBot completed on `fleetfoot` for [#1321](https://git.lunarwing.org/lunarwing/lunarwing2/-/work_items/1321#note_39511).

The work item body carries no acceptance criterion of its own; the acceptance
criteria live in the run comments on #1322 (per-lane daemon dispatch results,
three consecutive Pebble jobs with a confirmed parallel tool turn, bridge and
task smoke reported separately, `toolchain-profile=false` on the running images).

## Gates that block the run

### G1 — Shared admin-store tags need a maintainer disposition (hard blocker)

`soarin` is rootless, so its worker images are distributed from the **shared root
(admin) store** by image ID. A slim build necessarily rewrites the shared
`lunarwing-worker-<lane>:latest` tags:

- `build-tenant` calls the builders with no tag override
  (`ic/scripts/mt-admin-lib/05-tenant-build.sh:1310-1334`), so every builder
  writes `:latest` via `worker_image_ref` (`05-tenant-build.sh:2593`).
- The tenant start path **hardcodes** `:latest`
  (`ic/scripts/mt-admin-lib/09-worker-config.sh:2769`, `:3025`, `:3495`, `:3683`),
  and `_worker_image_refs` (`04-tenant-lifecycle.sh:2419`) does the same. There is
  no supported way to point one tenant at a differently-tagged image.
- `_ensure_tenant_image` (`02-containers.sh:141`) compares the admin-store ID with
  the tenant-store ID and, on mismatch, `save|load`s the admin image into the
  tenant store and prunes the old one. `_worker_launch_contract`
  (`02-containers.sh:234`) then pins the new image ID into the container contract,
  forcing a recreate.

Consequence: after a slim build, the next `start-tenant antelope` would pull the
slim images into `antelope`'s rootless store and replace its running full-profile
workers. `antelope` is **live** (15 active units, see below).

This is exactly the precaution in
[#1322 note 39533](https://git.lunarwing.org/lunarwing/lunarwing2/-/work_items/1322#note_39533):
record the pre-run tags including absent ones, and *plan their disposition with the
maintainer before a shared build*. That plan does not exist yet. The equivalent
decision for the #1321 run is still open
([#1321 note 39531](https://git.lunarwing.org/lunarwing/lunarwing2/-/work_items/1321#note_39531)).

### G2 — `kimi` has no pre-run tag, so its rollback is one-way

`lunarwing-worker-kimi:latest` is **absent** from the admin store. Building it
creates a new shared tag that did not exist before the run. `promote_candidate_workers`
records a rollback entry only when an old image ID exists
(`05-tenant-build.sh:1766`: `[[ -n "$old_id" ]] && _promote_rollback_record ...`),
so an absent lane leaves no rollback record and `restore_promoted_workers`
(`05-tenant-build.sh:1634`) cannot restore "absent". The tag would persist after
the rehearsal unless removed by hand.

### G3 — OpenCode v1 control is not authorized

The v1/v2 separation rule (`docs/ops/WORKER-CONTAINERS.md`, "OpenCode 2 Worker")
keeps the two OpenCode lanes on different tenants to avoid ambiguous job routing.
Crucible's instruction for this run is to keep v1 on a *separately authorized*
control unless the maintainer explicitly accepts the deviation
([#1322 note 39533](https://git.lunarwing.org/lunarwing/lunarwing2/-/work_items/1322#note_39533),
[#1322 note 38852](https://git.lunarwing.org/lunarwing/lunarwing2/-/work_items/1322#note_38852)).
No such authorization exists. The four other lanes (pebble, kimi, opencode2,
lunardepth) can be covered without it, with v1 coverage recorded as skipped.

### G4 — No approved LLM route, model and key for `soarin`

LunarDepth requires an explicit approved route and model at provisioning
([#1322 note 38852](https://git.lunarwing.org/lunarwing/lunarwing2/-/work_items/1322#note_38852)).
No key for a new tenant is available to this run:

- The only working route on this box is the TensorZero gateway
  `http://100.88.232.146:3000/openai/v1` (`/health` → 200), whose key lives in
  `antelope`'s environment. Copying another tenant's environment is prohibited
  (`docs/ops/ITEM1279_TEST_TENANT_VERIFY.md`, step 1).
- `mt-admin add-tenant` accepts the daemon LLM key only as `--llm-api-key <key>`
  on the command line; there is no file-based path for it (unlike
  `--lunardepth-api-key-file` / `--kimi-api-key-file`), and the verify doc
  forbids keys in command arguments.
- `NANOGPT_API_KEY` is present in this shell and `https://nano-gpt.com/api/v1/models`
  answers 200, which would cover the Pebble lane, but selecting it as the daemon
  `LLM_BASE_URL`/model is a route decision that needs approval.

## Pre-run state record (required by note 39533)

### Admin (root) container store — worker tags

| Tag | Image ID | Size | `org.opencontainers.image.revision` | `toolchain-profile` |
|---|---|---|---|---|
| `localhost/lunarwing-worker-pebble:latest` | `aefacfd0eb97c5ee5e32f42739876abf710fe106d42f5aed968dd64fb45e0c4a` | 2.36 GB | `db6d230c1` | `true` |
| `localhost/lunarwing-worker-opencode:latest` | `7527466f23c8a5a433a9ce2a75eca574e7f0e59f79f3aaa6eda24e02141ccbec` | 3.02 GB | `db6d230c1` | `true` |
| `localhost/lunarwing-worker-opencode2:latest` | `44bbe79fdf1932cabaa46841b22c7ded7e3045d3c2d2a924b0a09ed7e70b7f72` | 3 GB | `db6d230c1` | `true` |
| `localhost/lunarwing-worker-lunardepth:latest` | `3ad5aded002ecd27ac08a6b9484df10e9b2137c1aa62e7fa845d01d5e2d1de33` | 2.1 GB | `db6d230c1` | `true` |
| `localhost/lunarwing-worker-kimi:latest` | **ABSENT** | — | — | — |

Pebble carries `org.lunarwing.pebble.revision=2d0f3786cbebb705cbd4f6212b0aaf47d8d8590b`;
LunarDepth carries `org.lunarwing.lunardepth.revision=8f89753706848b079ed39820c8e6f49ec3fe456e`
and `org.lunarwing.lunardepth.profile-schema=1`.

Other shared tags: `localhost/lunarwing-sandbox:latest` (`cb601101183e`, 938 MB),
`localhost/lunarwing/vision-service:latest` (`280c30ad1b93`, 190 MB). Root store
total 37 GB; 125 GB free on `/`.

### Tenants on this host

| Tenant | Base port | Workers enabled | State |
|---|---|---|---|
| `hermes` | 10040 | none | not inspected (no worker lanes) |
| `antelope` | 10000 | pebble, opencode, opencode2, lunardepth (kimi off) | **live**, 15 active units |

`antelope` was created 2027-01-01T03:15:23Z by this account's integration-test
harness from branch `applejack/test-20270101-0315`, checkout at `db6d230c1`. It
runs v1 **and** v2 on the same tenant and its containers run the full-profile
images above (pebble bridge verified on image ID `aefacfd0eb97…`), so it is both
the hazard described in G1 and a mixed-lane tenant in its own right.

### Egress policy in force

`antelope` is on `lw-egress-antelope` (`10.89.10.0/24`, interface `lweg10`) with a
static host map (`nano-gpt.com:216.150.1.1`) and recursive DNS disabled. Forward
chain accepts only `100.88.232.146:3000` and `216.150.1.1:443` from that subnet;
everything else is rejected and IPv6 is rejected. A `soarin` run would need its own
per-tenant policy; the network policy must not be broadened to make a lane pass.

## Verified facts that unblock the run once authorized

- **Gate work items are closed:** #1312 (the "do AFTER" gate), #1323, #1327, #1328, #1331.
  #1336 (Pebble residual) and #1321 remain open.
- **Source tree matches the protected slim reference:** `HEAD` `06ea76808` has tree
  `92369dcf3bae92d239df25ba662186102880bfd4`, identical to `db6d230c1`'s tree, so a
  local build carries the same worker sources as protected pipeline
  [10977](https://git.lunarwing.org/lunarwing/lunarwing2/-/pipelines/10977). A local
  build would label `org.opencontainers.image.revision=06ea76808…` and can have its
  own image ID; record both alongside `toolchain-profile=false`.
- **Pins are in the tree:** OpenCode v2 `v2.7.0` / `0bca64a044e2313bc4120aabb9b7eef995dcee1c`,
  Kimi Code `2.11.1` on Node `24.24.0-bookworm-slim`,
  LunarDepth `8f89753706848b079ed39820c8e6f49ec3fe456e`.
- **The #1327 Pebble converter patch is present:** `pebble4lunarwing/patches/wi1327-merge-tool-results.patch`
  (merged in `d2476637b`), so a fresh local build includes it. The currently deployed
  pebble image predates promotion per #1336.
- **Tooling is present:** `podman` 6.2.0 (rootless), `jq`, `curl`, `tmux`, `taskset`,
  passwordless `sudo`; `docker` is absent. `bash` 5.3.20.
- **No registry path:** there are no container registry credentials on this host and
  `mt-admin` has no pull/install command, so the protected candidate digests from
  [10977](https://git.lunarwing.org/lunarwing/lunarwing2/-/pipelines/10977) cannot be
  installed here. A slim run must build locally.

## Recommendation

1. Maintainer decides the disposition of the four shared `:latest` worker tags —
   including the absent `kimi` tag — and whether `antelope` may be exposed to a
   slim redistribution on its next start, or must be stopped/purged first (G1, G2).
2. Maintainer authorizes or declines the separate slim OpenCode v1 control (G3).
3. Maintainer supplies an approved LLM route, model and key for `soarin`, with a
   non-argv delivery path for the daemon key (G4).
4. With those closed, provision `soarin` via `ic/scripts/lunarwing-mt-admin.sh add-tenant`
   with `--with-pebble --with-kimi --with-opencode2 --with-lunardepth`, build with
   `build-tenant soarin --with-pebble --with-kimi --with-opencode2 --with-lunardepth`
   (**no** `--with-toolchains`), confirm `toolchain-profile=false` on every running
   image, then dispatch per lane through the daemon and judge only the highest-`id`
   `event_type=result` row per job ID. Report bridge and task smoke separately and
   keep skipped or inconclusive coverage visible.

## Why no partial run was performed

Building only some lanes still rewrites shared `:latest` tags (G1), and building
into `soarin`'s own rootless store does not survive `start-tenant`, because
`_ensure_tenant_image` re-distributes the admin-store image whenever the IDs differ
and prunes the tenant's copy. Provisioning alone is also gated (G3, G4). No
reversible subset of the run exists that would not mutate shared state or bypass a
gate, so this run stops at preflight.
