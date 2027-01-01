# WI#1321 — Full-toolchain external worker rehearsal on tenant `fleetfoot`

> Run 2027-01-01 by SweetieBot (autonomous).
> Branch `sweetiebot/kimi-wi1321-20270101-0005`.
> [Work item #1321](https://git.lunarwing.org/lunarwing/lunarwing2/-/work_items/1321)

## Task

Create a new test tenant on this machine, `fleetfoot`, with **all** external
worker types enabled (**with toolchains**) and test all functionality.

## Preflight findings (before any host state changed)

| Item | Value |
|---|---|
| Host init | **OpenRC** (Gentoo). No systemd; tenant units are OpenRC services. |
| Container runtime | podman, rootless per-tenant stores |
| Resources | 16 cores, 31 GB RAM, 264 GB free on `/` |
| Existing tenants | `scootaloo` (10010, pebble+opencode+kimi+opencode2, **12 days uptime**), `antelope` (10000, all five lanes), `kawarimi-rehearsal` (10020), `kawarimi-rehearsal2` (10070) |
| `fleetfoot` | absent from `/etc/lunarwing/ports.json`, no OS user, no units, no home — safe to create |
| Name sanction | `fleetfoot` is on the [WI#273](https://git.lunarwing.org/lunarwing/lunarwing2/-/work_items/273) test-tenant list |
| Operator checkout | `f39c8dfa32b5e286eab2dbbe6c8fc0a0b732f3ef` |
| #1312 gate | closed 2026-12-31T17:07:53Z — the stated precondition for this run |
| #1331 fix | `7b9472297` is an ancestor of HEAD (opencode2 v2.7.0 headless `--single --skip-web-ui`) |
| #1327 fix | `d2476637b` is an ancestor of HEAD (pebble build inputs / egress) |
| LLM gateway | `http://100.88.232.146:3000/openai/v1` reachable, returns HTTP 200 |
| Pebble backend | `https://nano-gpt.com/api` reachable, returns HTTP 200 |
| Existing worker images | admin store holds fat (`toolchain-profile=true`) `pebble`/`opencode`/`kimi` at revision `509b70d5d`; **no** `opencode2` or `lunardepth` image exists |

### Scope decision: all five lanes on one tenant

`docs/ops/WORKER-CONTAINERS.md` says *"Do not configure both lanes on the same
tenant during the transition (agent routing confusion — plan §5)"*, and the
reviewer recommended covering pebble/kimi/lunardepth/opencode2 here with
**v1 on a separate authorized control**. That confirmation was never recorded.

This run follows the work item body literally — **all five lanes on
`fleetfoot`** — because the maintainer reassigned the item to SweetieBot after
that recommendation and the body says *"all external worker types enabled"*.
The documented routing risk is **not** accepted blind: every job is verified
against its requested lane (`job_mode=external:<lane>`) per the
[WI#1279 recipe](ITEM1279_TEST_TENANT_VERIFY.md), and any lane mismatch is
recorded as a finding rather than counted as a pass.

### Shared image-tag containment

`build-tenant --with-toolchains` rewrites the host-wide
`lunarwing-worker-<lane>:latest` tags. `build-worker-candidates` cannot
substitute: its CLI accepts no `--with-toolchains`, so it only ever produces
slim candidates. A non-`:latest` worker image also cannot be started —
`_ensure_tenant_image` resolves `lunarwing-worker-<lane>:latest` by name.

So the fat build necessarily mutates the shared tags that live `scootaloo`
would consume on its next restart. Containment for this run:

- Exact pre-state recorded before any change
  (`~/wi1321-evidence/pre-admin-images.txt`, `pre-tenant-containers.txt`,
  `pre-ports.json`, `pre-rc-status.txt`).
- No other tenant is stopped, started, restarted or rebuilt.
- Running containers keep their image IDs, so live lanes are unaffected for
  the duration of this run.
- Shared tags are restored from the recorded IDs after the rehearsal.

## Provisioning

(filled in as the run proceeds)
