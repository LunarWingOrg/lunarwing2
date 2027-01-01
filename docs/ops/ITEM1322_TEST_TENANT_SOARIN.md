# WI#1322 — Slim-profile external worker rehearsal on `soarin`

> **2027-01-01 UTC: preflight complete, rehearsal blocked.**
> No tenant was provisioned, no image was built and no shared tag changed.
> All four decisions below remain with the maintainer and host operator.

## Scope

[Work item #1322](https://git.lunarwing.org/lunarwing/lunarwing2/-/work_items/1322)
calls for testing all five external workers without full toolchains. This is
the slim counterpart to the
[full-profile rehearsal on #1321](https://git.lunarwing.org/lunarwing/lunarwing2/-/work_items/1321#note_39519).
Provisioning, runtime checks and daemon dispatches are still outstanding.

The host observations below describe the preflight only. Follow the
[shared-report guidance](ITEM1279_TEST_TENANT_VERIFY.md#reproduction-with-operator-supervision):
keep the raw inventory, tenant and account mappings, private endpoints, ports,
network rules, prompts and logs in operator-only storage. Never include
credentials in the report.

## Gates that block the run

### G1 — Isolate the build or agree on shared-store use

An existing full-profile tenant is live. Prefer an isolated rehearsal host
with its own admin image store. If the store must be shared, agree in advance
who can build, promote images and start or restart affected tenants, and when
normal operations can resume.

The proposed `build-tenant` writes shared `lunarwing-worker-<lane>:latest`
tags. Running containers retain their image IDs. Both `start-tenant` and
`restart-tenant` use `:latest`. For each selected worker,
[`_ensure_tenant_image`](../../ic/scripts/mt-admin-lib/02-containers.sh)
copies a differing admin image into the tenant's rootless store. The
[image-ID contract](WORKER-CONTAINERS.md#rebuilt-image-rollout-image-id-contract)
then recreates containers whose image ID changed. A slim build can reach
the live tenant, and restoring full images can replace `soarin`'s slim
workers on its next start.

### G2 — Approve a recovery plan for every selected lane

Before building, [recheck which tags exist](https://git.lunarwing.org/lunarwing/lunarwing2/-/work_items/1322#note_39533).
At preflight the proposed four-lane build would replace three tags and
create one. Building the separate v1 control in the same store would
replace a fourth existing tag.

| Worker | Admin `:latest` at preflight | Decision required if built here |
|---|---|---|
| Pebble | Full | Restore the full image or keep slim. |
| Kimi | Absent | Remove the new tag or keep slim. |
| OpenCode v2 | Full | Restore the full image or keep slim. |
| LunarDepth | Full | Restore the full image or keep slim. |
| OpenCode v1 (separate control) | Full | Restore the full image or keep slim. |

**Direct builds create no rollback record for any lane.** In
[`05-tenant-build.sh`](../../ic/scripts/mt-admin-lib/05-tenant-build.sh),
`build_tenant` calls the worker builders directly. The separate
`promote_candidate_workers` path records an old image ID only when one
exists. `restore_promoted_workers` cannot undo these direct builds or
restore an initially absent tag.

1. Before building, record each previous ID or absence privately. Preserve
   each old image so pruning cannot remove it.
2. Record the resulting ID after each build. On failure, stop and inspect
   every attempted lane, including the failed one. Earlier tags may already
   have changed even if the full build never completed.
3. Before restoring or removing a tag, verify that it still points to the
   image written by this rehearsal. If another promotion intervened or
   ownership is uncertain, leave the tag alone and consult the operator.
4. Verify the final tags and affected tenant copies before resuming starts.
   Removing an admin tag can leave a rootless copy usable. Removing a test
   tenant leaves shared tags in place.

### G3 — Authorize a separate OpenCode v1 control

The [OpenCode transition guidance](WORKER-CONTAINERS.md#opencode-2-worker-opencode2)
keeps v1 and v2 on different tenants to avoid ambiguous routing. The
[proposed split](https://git.lunarwing.org/lunarwing/lunarwing2/-/work_items/1322#note_38852)
puts Pebble, Kimi, OpenCode v2 and LunarDepth on `soarin`. A slim v1 control
needs separate authorization. If the maintainer approves only the four-lane
run, report v1 as skipped and leave five-lane coverage open.

### G4 — Approve routes, models and private credential delivery

The preflight identified a configured gateway. A possible Pebble provider
returned HTTP 200. `soarin` still needs its own approved routes, models and
tenant-specific credentials. The existing isolation policy restricts outbound
traffic to approved destinations and disables recursive DNS. Require a
separate restrictive policy for the test tenant. Never broaden access to
make a check pass.

The direct `add-tenant` parser has no daemon key-file option. The
[onboarding provisioner](../../lunarwing_mt_onboard/provisioner.py) shows
how to keep key values out of command arguments: `provision` calls
`_inject_secrets` after `add-tenant` succeeds and before `build-tenant`.
LunarDepth requires its own route and model at provisioning; the provisioner
stages its key in a private temporary file for `--lunardepth-api-key-file`.
Never copy another tenant's environment. Stop if approved private delivery
is unavailable.

## Source and build evidence

- At preflight, prerequisites #1312, #1323, #1327, #1328 and #1331 were
  closed. The release checkout `06ea76808` and protected master `db6d230c1`
  share tree `92369dcf3bae92d239df25ba662186102880bfd4`.
  [Pipeline 10977](https://git.lunarwing.org/lunarwing/lunarwing2/-/pipelines/10977)
  passed for that master commit. The preflight found no approved way to
  install those candidates here, so the proposal uses local builds.
- Source pins: OpenCode v2 `v2.7.0` at `0bca64a044e2313bc4120aabb9b7eef995dcee1c`,
  Kimi Code `2.11.1` and LunarDepth `8f89753706848b079ed39820c8e6f49ec3fe456e`.
  Kimi and LunarDepth use Node `24.24.0-bookworm-slim`.
- The release tree includes the [Pebble converter patch](../../pebble4lunarwing/patches/wi1327-merge-tool-results.patch)
  merged in `d2476637b`. [#1336](https://git.lunarwing.org/lunarwing/lunarwing2/-/work_items/1336)
  concerns a different deployment. It cannot establish which Pebble task
  image was running here or whether it included the patch.
- For a local `build-tenant`, `_worker_source_provenance` takes the revision
  from the selected tenant checkout. Record its verified commit and local
  image ID separately from the [candidate manifest digest](https://git.lunarwing.org/lunarwing/lunarwing2/-/work_items/1322#note_39643).
  Even commits with identical source trees can produce different digests.

## Verification after authorization

Use [`ic/scripts/lunarwing-mt-admin.sh`](../../ic/scripts/lunarwing-mt-admin.sh)
for tenant operations. Even a partial build can change shared tags, so obtain
the decisions above before provisioning or building.

1. **Select the slim workers.** On both `add-tenant` and `build-tenant` for
   `soarin`, use `--with-pebble --with-kimi --with-opencode2 --with-lunardepth`.
   Use `--with-opencode` on the authorized v1 control. Omit `--with-toolchains`
   throughout. Confirm the tenant checkout before building.
2. **Verify the running images.** After `start-tenant`, record the daemon
   revision and the image ID of each running bridge and task. Check that
   `org.opencontainers.image.revision` matches the selected source and
   `org.opencontainers.image.toolchain-profile=false` on every image.
   Keep these observations with the dispatch results.
3. **Check readiness and isolation.** Record `worker-readiness`,
   `worker-listeners` and `worker-egress` separately. Run `worker-smoke` for
   OpenCode v2 and LunarDepth. Save each command's own exit status and
   report bridge and task outcomes separately, including skipped and
   inconclusive checks.
4. **Dispatch through the daemon on each approved lane.** Use the
   [job identification and result checks](ITEM1279_TEST_TENANT_VERIFY.md#reproduction-with-operator-supervision)
   for each dispatch. Match the returned job ID and worker to the requested
   lane and retain its worker audit. Require a completed job. Check only
   the `event_type=result` row with the highest numeric `id` for that job:
   it must show `data.status=completed`, `data.success=true` and the expected
   marker in `data.content`. Keep Console checks separate from dispatch outcomes.
5. **Require three consecutive successful Pebble jobs**, including a
   confirmed parallel tool turn. Verify the running task image includes
   the converter patch. Record the effective backend by role, the model
   and task image revision. Retain failures and retests.
   See the [Pebble acceptance notes](https://git.lunarwing.org/lunarwing/lunarwing2/-/work_items/1322#note_39371).
6. **Check health after the run.** Confirm `jq` and the chosen container
   runtime are executable. Record both `postsmoke-probe`'s exit status
   and its verdict. Require exit 0 and `HEALTHY` for a pass. Exit 2 or a
   missing verdict leaves coverage incomplete. Apply the agreed G2 plan
   even if the rehearsal stops early.
