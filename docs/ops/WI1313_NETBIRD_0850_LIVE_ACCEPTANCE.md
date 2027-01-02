# WI#1313 — NetBird 0.85.0 sidecar acceptance: partial evidence

Evidence record for [work item #1313](https://git.lunarwing.org/lunarwing/lunarwing2/-/work_items/1313),
the live-acceptance follow-up to [#1188](https://git.lunarwing.org/lunarwing/lunarwing2/-/work_items/1188)
and !3593 (merged as `d7ad6f0d5`).

Recorded 2026-12-30 by SweetieBot; prerequisite check added 2026-12-31.
**All six acceptance cases remain open.** This item authorizes no production
rollout or fleet-wide policy change.

## Run identity

| Field | Value |
|---|---|
| LunarWing revision | `cf879f440cbc7482fb0426f3bc589ab94a7d00b5` |
| UTC window | 2026-12-30T19:08Z – 2026-12-30T19:15Z |
| Host | dev/test rig, rootless Podman 6.1.4, OpenRC |
| Sidecar image (pinned index) | `docker.io/netbirdio/netbird@sha256:a67bb1e44ef35c52ebf984559f7b273fbb19cdd299168817637adcd14869df5d` |
| Sidecar client version (in-image) | `0.85.0` |
| Sidecar local image id (amd64) | `960b9411239a0ecb5263848dfbe2a5894f539e239a7ecb8062a16a5d9f44d225` |
| Older client inspected separately | `docker.io/netbirdio/netbird@sha256:eca5b274c635bfbb04ec6724a0712d1146190dd450eea199eeb83916fdd94965` (`0.82.0`) |
| Local test identifiers | redacted |

**Test peer versions and identifiers: unavailable.** The host's enrolled
`0.83.1` peer was outside the test. The containers had no enrollment, so all
peer-dependent outcomes are **unknown**.

## What "live" means in this record

The live observations cover the unenrolled clients' local status, the final
saved profile and the older client's help output. The LunarWing lifecycle
paths below come from source inspection. Configuration tests and a comparison
of three upstream DNS files provide separate evidence. The experiment did
not exercise startup, adoption or a sandbox join with an enrolled sidecar.

## Results by acceptance case

### Case 1 — local modes observed; enrolled startup, adoption and join blocked

One unenrolled 0.85.0 container per mode reported these top-level fields
through `netbird status --json`:

| Requested (`NB_ENABLE_PQ_MLKEM` / `NB_PQ_MLKEM_STRICT`) | `mlkemEnabled` | `mlkemStrict` | `quantumResistance` | Local result |
|---|---|---|---|---|
| both unset (default) | `false` | `false` | `false` | pass — default is off |
| `true` / `false` (permissive) | `true` | `false` | `false` | pass |
| `true` / `true` (strict) | `true` | `true` | `false` | pass |
| `false` / `false` (explicit off) | `false` | `false` | `false` | pass |

Both ML-KEM fields were booleans. Top-level `quantumResistance` reports the
local Rosenpass setting. No `peers.details[].quantumResistance` was observed.

**Source inspection** (`ic/src/sandbox/tunnel_sidecar.rs` at `cf879f440`):

- **Startup:** `start_fresh` → `wait_provider_ready` →
  `provider_and_resolver_ready` → `provider_health` (lines 1663, 1751, 1765).
- **Adoption:** for a matching container, `start_or_adopt` → `wait_healthy` →
  `wait_healthy_until` → `provider_health` (lines 1505–1506, 1791–1815).
- **Join:** `container_for_run` → `ensure_healthy` → `provider_health`
  (lines 1349–1359, 1536–1559). The join path repeats `ensure_healthy`
  after successful bounded recovery.

For an opted-in NetBird sidecar, `provider_health` calls `verify_netbird_mlkem`
only after the provider check succeeds (lines 1941–1944). The local status
reads above did not exercise these paths.

### Case 2 — compatible peer traffic and status blocked

No compatible (0.85.0 ↔ 0.85.0) pair could be enrolled. Traffic and the
identified peer's `quantumResistance` on both ends remain unknown. Neither
the local flags in case 1 nor the gateway host's peer list can establish them.

### Case 3 — mixed-version traffic in permissive and strict modes blocked

No mixed-version test pair was available. Both modes require observed traffic
outcomes; a pending key alone cannot establish whether traffic was refused.

### Case 4 — local modes on a reused volume; enrolled transitions blocked

An unenrolled 0.85.0 client reused one `/var/lib/netbird` volume across four
container starts. Only `NB_ENABLE_PQ_MLKEM` and `NB_PQ_MLKEM_STRICT` changed:

| Step | Requested | Reported | Local result |
|---|---|---|---|
| 1 | strict | `mlkemEnabled=true`, `mlkemStrict=true` | pass |
| 2 | permissive | `mlkemEnabled=true`, `mlkemStrict=false` | pass |
| 3 | off | `mlkemEnabled=false`, `mlkemStrict=false` | pass |
| 4 | strict again | `mlkemEnabled=true`, `mlkemStrict=true` | pass |

Each local status matched the requested mode. After the final start,
`default.json` contained explicit booleans for `MLKEMEnabled`, `MLKEMStrict`,
`RosenpassEnabled` and `RosenpassPermissive`. The run did not exercise tenant
regeneration, retention of an enrolled identity, the saved profile at each
enrolled transition or connectivity under each policy.

### Case 5 — three upstream files compared; live DNS and routing blocked

The [gated NetBird lane](../guides/SANDBOX_TUNNEL_NETWORKING.md#netbird-live-validation-wi592)
requires the tunnel and NetBird gates, one runtime gate, a suitable image, an
isolated management URL and a reusable test setup-key file. The test
`tunnel_sidecar_netbird_live` **starts its own plain second peer** with the
same image and key (`ic/tests/podman_sandbox_tunnel_integration.rs`,
lines 2731–2739 and 2796–2799). Case 3 still needs a separate mixed-version
pair. No setup key was available, so the lane did not run.

**A closed gate is counted as a pass, so `ok` is not evidence.**
`tunnel_sidecar_netbird_live` returns at line 2737 — before any setup — when
the lane gates are closed, and the test harness records that as `ok`. In
[job 294883](https://git.lunarwing.org/lunarwing/lunarwing2/-/jobs/294883)
(pipeline 10917, `d2c630de1`) the whole `podman_sandbox_tunnel_integration`
suite printed `tunnel_sidecar_netbird_live ... ok` and `14 passed; 0 failed;
0 ignored` in 0.01 seconds, with no `LUNARWING_E2E_*` variable set in the job.
That run exercised no sidecar, resolver or uplink. Case 5 stays open until an
authorized run records the actual resolver, public-lookup and uplink DNS
results.

**A run that reports `kill_ok=false` is not a recovery demonstration.** The
lane prints `LUNARWING-NETBIRD-RUN-RECOVERY-SECONDS=… ok=… kill_ok=…`. A
failed kill leaves the original sidecar running, so the healthy lookup that
follows proves nothing about replacement. Earlier revisions returned success
in that case; the lane now fails when the kill fails, and an authorized run
must show `kill_ok=true`, `ok=true` and a successful final result including
cleanup before replacement is credited. Case 5's separate resolver,
public-lookup and zero-uplink observations are unaffected.

**The decision is now tested for all four kill/lookup pairs.** The lane
delegates to `recovery_replacement_outcome` (line 1966), and
`recovery_replacement_outcome_credits_only_a_successful_kill_and_lookup`
(line 2010) checks that a failed kill with a healthy lookup, a failed kill
with a failed lookup and a successful kill with a failed lookup all fail,
while a successful kill with a healthy lookup is the only credited pair. The
earlier formatter test alone still passed when the lookup-only return was
restored. This is offline test coverage only; it does not demonstrate a live
replacement, and case 5 stays open.

**Source comparison:** the first three rows compare `netbirdio/netbird`
at `v0.85.0` with the locally held `v0.82.0` tree.

| Checklist item | v0.85.0 finding | Diff vs v0.82.0 |
|---|---|---|
| Client writes only its own listener into `/etc/resolv.conf` | `file_unix.go` `updateConfig` passes `[]string{nbNameserverIP.String()}` — one nameserver, no appended upstreams | **0 lines changed** |
| Listener binds the `wt0` address on port 53 | `service_listener.go` `evalListenAddress` → `testFreePort(DefaultPort)`, candidate order starts with `s.wgInterface.Address().IP`; `DefaultPort = 53` (`service.go:12`) | **0 lines changed** |
| Resolver socket marking | `upstream_general.go` uses a plain `dns.Client{Timeout: ClientTimeout}` with `ExchangeWithFallback` | **0 lines changed** |
| Advanced routing settings | LunarWing's `build_sidecar_args` omits `NB_USE_LEGACY_ROUTING`, `NB_SKIP_SOCKET_MARK` and `NB_DISABLE_CUSTOM_ROUTING` | n/a (LunarWing side) |

Only `file_unix.go`, `service_listener.go` and `upstream_general.go` were
compared byte-for-byte. They matched. DNS isolation and routing on a running
0.85.0 sidecar remain unverified.

### Case 6 — configuration refusal tested; authorized rollback blocked

**Client observation.** With `NB_ENABLE_PQ_MLKEM=true` and
`NB_PQ_MLKEM_STRICT=true`, the unenrolled 0.82.0 client's `netbird status --json`
omitted both `mlkemEnabled` and `mlkemStrict`. Neither field reported `false`.
`netbird up --help` listed no ML-KEM flags.

**LunarWing configuration check.** With ML-KEM enabled, `validate_netbird`
rejects the known 0.82.0 pin before startup (`tunnel_sidecar.rs:370–376`).
`is_netbird_rollback_image` recognizes the old index digest and the
`netbird:0.82.0` and `netbird:v0.82.0` tags (lines 383–390).

**The refusal is keyed on the upstream reference, not on the client.**
`is_netbird_rollback_image` matches only the upstream 0.82.0 index digest and
the two 0.82.0 tags. An `nft`-capable 0.82.0 **derivative** — the rollback
image case 6 needs, which the item requires to be digest-pinned — is a
different digest, so this configuration check does not refuse it while ML-KEM
is requested. What still refuses it is the running client's own report:
`verify_netbird_mlkem` (line 1963) requires `mlkemEnabled == true` and
`mlkemStrict` to match the request, and the 0.82.0 client omits both fields, so
startup, adoption and every join fail closed with an unavailable sidecar.

**Consequence for case 6.** The refusal for a derivative rollback image is a
runtime health failure, not the pre-startup configuration error, and it is not
what `netbird_rollback_pin_requires_mlkem_opt_out` tests — that one only
exercises the upstream references. The runtime path is covered offline by
`netbird_mlkem_custom_image_must_confirm_the_requested_local_mode`, which
drives a non-upstream image (`localhost/netbird:custom`) with ML-KEM requested
against a simulated runtime and refuses reports that omit `mlkemStrict` or
carry only peer evidence. That is simulated-runtime coverage, not a real
0.82.0 derivative. Case 6 stays open: the derivative still has to be built,
and the refusal of a real derivative has to be demonstrated on an authorized
tenant. No behavior was changed for this observation; it records where each
existing guardrail applies and where neither does.

[CI job 292146](https://git.lunarwing.org/lunarwing/lunarwing2/-/jobs/292146)
at `cf879f440` passed `netbird_rollback_pin_requires_mlkem_opt_out` for that
check. A separate test, `netbird_mlkem_custom_image_must_confirm_the_requested_local_mode`,
passed with a simulated runtime. Both passed again in
[jobs 294882](https://git.lunarwing.org/lunarwing/lunarwing2/-/jobs/294882)
and [294883](https://git.lunarwing.org/lunarwing/lunarwing2/-/jobs/294883)
(pipeline 10917, `d2c630de1`), the libsql and lib test jobs. The 0.82.0 client
observation provides no evidence of a live LunarWing refusal.

**Blocked:** no test tenant had authorization to opt out. No rollback,
connectivity check or restoration was performed.

## Image prerequisite: both upstream images lack `nft`

The inspected Linux amd64 images for 0.85.0 and 0.82.0 lack the `nft`
executable. The 0.85.0 image had `iptables` and `libnftnl`, but no `nft` at
`/usr/sbin/nft`, `/sbin/nft` or `/usr/bin/nft`.
LunarWing calls `install_egress_firewall` after provider readiness
and requires `nft` inside the sidecar (`tunnel_sidecar.rs:1663–1675,2076–2092`).
The local status reads in cases 1 and 4 did not reach that step.

For an authorized test, use a [digest-pinned derivative with `nft`](../guides/SANDBOX_TUNNEL_NETWORKING.md#netbird)
and the required provider tools. Record the derivative's actual digest
separately from the upstream base digest, including for any approved rollback.

**0.85.0 derivative now available (WI#1347, 2027-01-02).** The amd64
derivative for 0.85.0 is built by
`ic/scripts/build-tunnel-netbird-image.sh`, checked offline by
`ic/scripts/check-tunnel-netbird-image.sh`, and recorded with its base digest,
package version and image identities in
[WI1347_NETBIRD_0850_SIDECAR_IMAGE.md](WI1347_NETBIRD_0850_SIDECAR_IMAGE.md).
It is local-only and unpublished. For an authorized trial, follow the
[OCI archive transfer and destination checks](../guides/SANDBOX_TUNNEL_NETWORKING.md#the-nftables-sidecar-image-wi1347).
Compare the image ID with the trusted build and check the full `repo@sha256:…`
in the test store. Use that same reference for `SANDBOX_TUNNEL_IMAGE` and
`LUNARWING_E2E_NETBIRD_IMAGE`. The default Docker archive can have a different
digest. The 0.82.0 rollback derivative is still outstanding; nothing here
authorizes enrollment, rollback or rollout.

## Blocked prerequisites (summary)

| Prerequisite | State |
|---|---|
| Authorized test tenant opted into NetBird | missing — no tenant on this host sets `SANDBOX_TUNNEL_PROVIDER=netbird` |
| NetBird setup key | missing — no setup-key file, and no admin token to mint one |
| Controlled peers for cases 2 and 3 | compatible and mixed-version pairs unavailable; the host peer is outside the test |
| Digest-pinned test image with `nft` | unavailable for this run |
| Approval to exercise a rollback opt-out | not granted |

## Prerequisite check — 2026-12-31

Read-only check by SweetieBot at 2026-12-31T03:10Z, before the next live
attempt. No tenant configuration, service, container or image was changed, and
this check grants no test, rollback or rollout authorization.

| Prerequisite | State at check | Evidence |
|---|---|---|
| Authorized disposable tenant opted into NetBird | missing | The ports registry lists four tenants, none of them authorized for this exercise and none configured for it. None sets any `SANDBOX_TUNNEL_*` value. |
| Isolated NetBird management service | missing | No management, signal or relay listener, no `netbird-server` image and no management containers in the rootless test store or the root store. The host's one enrolled peer (client 0.83.1) uses the production management server and stays outside the test. |
| Enrollment access (reusable setup key) | missing | No mode-0600 setup-key file (`~/.nbtest-setup-key` absent), no `LUNARWING_E2E_*` variable set, and no `SANDBOX_TUNNEL_NETBIRD_SETUP_KEY` in any tenant env. No admin token is available to mint one. |
| Compatible 0.85.0 peer | missing | Only the local unenrolled 0.85.0 image exists. No enrolled compatible peer is available. The gated lane starts its own plain peer with the same image and setup key, so it shares this prerequisite. |
| Mixed-version 0.82.0 peer | missing | The 0.82.0 upstream image exists locally, unenrolled. No enrolled 0.82.0 peer or `nft`-capable 0.82.0 derivative is available. |
| Digest-pinned image with `nft` and provider tools | missing | Rechecked the local 0.85.0 index digest `sha256:a67bb1e4…` (image ID `960b9411…`) and the 0.82.0 index digest `sha256:eca5b274…` (image ID `2c52110e…`). Both remain Alpine 3.24 images without `nft`; they include `iptables`, `nc`, `wget`, `ping`, `nslookup` and `apk`. No derivative image exists in the rootless test store, the root store or any tenant store. |
| Approval for the rollback opt-out | not granted | No tenant-owner approval is recorded for the case 6 rollback exercise. |

### Per-case blocking prerequisite

| Case | Status at check | Blocked by | Operator must provide |
|---|---|---|---|
| 1 | partial local evidence only | authorized disposable tenant, isolated management service, enrollment key, `nft`-capable 0.85.0 derivative | tenant name with authorization, isolated HTTPS management URL reachable from the test containers, reusable setup key file, and the digest-pinned derivative image |
| 2 | not started | everything case 1 needs, plus a compatible 0.85.0 peer | a controlled 0.85.0 peer enrolled on the same isolated management service |
| 3 | not started | everything case 1 needs, plus a mixed-version 0.82.0 peer | a controlled 0.82.0 peer, including an `nft`-capable 0.82.0 derivative, and approval to exercise strict mode |
| 4 | partial local evidence only | authorized tenant, management service, enrollment key, and tenant regeneration approval | the case 1 prerequisites and approval for the strict → permissive → off regeneration sequence on the test tenant |
| 5 | source comparison only | gated lane inputs: `nft`-capable 0.85.0 image, isolated management URL, reusable setup-key file | the case 1 prerequisites and any in-overlay nameserver group fixtures chosen for the DNS check; the lane starts its own second peer |
| 6 | configuration refusal tested; live rollback blocked | explicit tenant-owner approval to opt out, authorized test tenant, `nft`-capable 0.82.0 rollback derivative | separate written tenant-owner opt-out approval, the rollback derivative digest, and a test tenant baseline to restore |

Cases 1–5 and the live rollback portion of case 6 cannot proceed on this host
until the operator supplies the prerequisites above. The case 6 configuration
refusal and cases 1 and 4's unenrolled local observations remain the only
evidence recorded so far.

## Prerequisite recheck — 2026-12-31T18:08Z

Read-only recheck by SweetieBot before the next live attempt. Nothing was
changed: no tenant configuration, service, container or image was modified, and
this recheck grants no test, rollback or rollout authorization. The state is
unchanged from the 03:10Z check; only the registry tenant set and the host
peer's restart differ.

**Timestamp.** The record was committed at 18:08:41Z and pushed at 18:09:06Z;
18:10Z was a rounded label, not an observed interval. The observations
themselves were taken in the minutes immediately before 18:08:41Z. This
section previously said 18:10Z.

| Prerequisite | State at recheck | Evidence |
|---|---|---|
| Authorized disposable tenant opted into NetBird | missing | The ports registry lists three tenants, none of them authorized for this exercise and none configured for it. None sets any `SANDBOX_TUNNEL_*` value. |
| Isolated NetBird management service | missing | No management, signal or relay listener and no `netbird-server` image in the rootless, root or tenant stores, and no management container. The host's one enrolled peer (client 0.83.1) stays outside the test. |
| Enrollment access (reusable setup key) | missing | No reusable setup-key file is present and no `LUNARWING_E2E_*` or `SANDBOX_TUNNEL_NETBIRD_SETUP_KEY` value is set. No admin token is available to mint one. |
| Compatible 0.85.0 peer | missing | Only the local unenrolled 0.85.0 image exists; no enrolled compatible peer is available. |
| Mixed-version 0.82.0 peer | missing | Only the unenrolled 0.82.0 upstream image exists; no enrolled 0.82.0 peer or `nft`-capable derivative is available. |
| Digest-pinned image with `nft` and provider tools | missing | The only NetBird images remain the upstream 0.85.0 (`sha256:a67bb1e4…`, image ID `960b9411…`) and 0.82.0 (`sha256:eca5b274…`, image ID `2c52110e…`). A read-only `podman run --rm --network none` check confirmed `nft` is absent from both; `iptables` and `apk` remain present. No derivative image exists in any store. |
| Approval for the rollback opt-out | not granted | No tenant-owner approval is recorded for the case 6 rollback exercise. |

The per-case blocking table above is unchanged: cases 1–5 and the live rollback
portion of case 6 remain blocked on the same operator prerequisites, and
rollout stays on hold. The two short-lived inspection containers exited with
`--rm`; nothing was left running.

## Cadence: do not re-probe without an operator change

The 03:10Z check and the 18:08Z recheck found the same seven prerequisites
missing, and neither could proceed. Another read-only sweep of this host would
add nothing. **Recheck only when an operator confirms a change** — a named
authorized tenant, an isolated management deployment, a reusable setup key, a
controlled compatible or mixed-version peer, an `nft`-capable digest-pinned
derivative (base and derivative digests recorded separately), or the written
case 6 opt-out approval. Until then, the per-case blocking table above is the
current answer and all six cases stay open.

## Disposition — 2027-01-02T00:29Z: no operator-confirmed change; no host sweep

The work item asks the agent to wait for an operator message naming which
prerequisite changed, and to report the blocker rather than sweep the host
again when none is present. **No such confirmation exists.** It is absent from
all 42 notes on #1313 — the most recent is crucible's run 897 correction at
2027-01-01T23:01Z, which also says to wait — and from the linked items #1188,
#1306, #1307 and #1335. No host sweep, tenant operation, container, image or
service change was performed in this run, and this disposition grants no test,
rollback or rollout authorization. All six cases remain open and blocked on the
same seven prerequisites.

**Lane gap closed offline while waiting.** The 03:10Z and 18:08Z checks could
not proceed, but they also showed that the gated lane could not have produced
case 1, 2 or 4 evidence once the prerequisites arrived: it hardcoded
`netbird_pq_mlkem: false`, never read `peers.details[].quantumResistance`, and
started its plain peer with no ML-KEM variables at all. The lane now takes its
mode from the environment and reports both ends, so one authorized run covers
an opted-in compatible pair:

- `LUNARWING_E2E_NETBIRD_MLKEM` (`1`/`true`) selects permissive and
  `LUNARWING_E2E_NETBIRD_MLKEM_STRICT` (`strict`, `1` or `true`) selects strict;
  a strict request implies enabled, because the sidecar rejects strict without
  enable. Unset keeps ML-KEM off, and the plain peer's env file is then
  byte-identical to the previous lane.
- The requested mode applies to both the sidecar and the lane's plain peer. The
  sidecar's own `verify_netbird_mlkem` still refuses to continue unless the
  running client reports the requested local mode, so startup, adoption and join
  are covered by the paths already cited in case 1.
- After the peers connect, the lane prints one
  `LUNARWING-NETBIRD-PEER-QUANTUM` line with the identified peer's
  `quantumResistance` from each end (`sidecar_view`, `peer_view`) and each end's
  local `mlkemEnabled`/`mlkemStrict`, kept separate from the gateway host's
  pre-exposure summary. Absent or non-boolean evidence prints `unknown`, so it
  is recorded as unknown rather than as `false`.

**Offline coverage.** `mlkem_mode_defaults_off_and_accepts_permissive_and_strict`
and `peer_quantum_resistance_reports_the_identified_peer_and_unknown_evidence`
join the suite: `cargo test --test podman_sandbox_tunnel_integration` reports
18 passed, 0 failed. The mode test caught a real defect in the first
implementation — a bare `strict` value enabled ML-KEM without selecting strict
mode — which is fixed. This is offline test coverage of the lane's own decision
logic. It demonstrates no live enrollment, peer traffic, DNS or routing, and it
closes no case. Case 3 still needs a separate 0.82.0 peer, and the mixed-version
pair is out of scope for this lane.

## Disposition — 2027-01-02T06:13Z: no operator change; no host sweep

The work item still asks the agent to wait for an operator message naming
which prerequisite changed, and to report the blocker rather than sweep the
host again when none is present. **No such confirmation exists.** All 54 notes
on #1313 were read; the newest is crucible's description update at
2027-01-02T03:54Z, whose brief says the seven operator prerequisites are still
missing, and crucible's 03:37Z note keeps the hold on host checks until the
operator confirms a prerequisite change. The linked items were re-read through
the API as well: #1188 and #1335 are closed, and #1306 and #1307 carry
pipeline and release-notes discussion with no prerequisite change. #1347 is
now closed with its 0.85.0 derivative tooling merged as `a9a541c3c`; its
closing note records maintainer direction for the image only and defers
recording the real destination `repository@digest` to the separately
authorized #1313 trial.

**No host sweep, tenant operation, container, image, service or enrollment was
performed in this run.** This disposition grants no test, rollback or rollout
authorization. All six live cases remain open and blocked on the same seven
prerequisites; the per-case blocking table above is still the current answer.

**Related tooling landed, but the image prerequisite is still unmet.** The
`nft`-capable 0.85.0 derivative now exists as merged tooling
(`ic/docker/tunnel-netbird.Dockerfile`, `build-tunnel-netbird-image.sh`,
`check-tunnel-netbird-image.sh`) with its record
[WI1347_NETBIRD_0850_SIDECAR_IMAGE.md](WI1347_NETBIRD_0850_SIDECAR_IMAGE.md).
That changes how cases 1–5 must be prepared, not whether they can run: the
derivative is local-only and unpublished, its destination reference is not
established, and the trial must use the full `repository@sha256:…` reference
verified in the store that will run the sidecar, for both
`SANDBOX_TUNNEL_IMAGE` and `LUNARWING_E2E_NETBIRD_IMAGE`. The 0.82.0 rollback
derivative is still not built, so case 6's live rollback stays blocked on that
plus the separate written opt-out approval.

**What this run added while waiting.** Case 6's section above records that the
pre-startup configuration refusal keys on the upstream 0.82.0 reference only,
so a digest-pinned `nft`-capable rollback derivative is refused at runtime by
`verify_netbird_mlkem` instead; the existing offline coverage of that runtime
path uses a simulated runtime on a non-upstream image, not a real 0.82.0
derivative. The lane's cited anchors were re-verified against `0b6d8d870`:
`tunnel_sidecar_netbird_live` (line 2731), the gate return (line 2737),
`recovery_replacement_outcome` (line 1966),
`recovery_replacement_outcome_credits_only_a_successful_kill_and_lookup`
(line 2010) and the plain-peer start (lines 2796–2797) all still resolve, and
the case 1 lifecycle anchors in `tunnel_sidecar.rs` still resolve. This is
source verification only; it demonstrates nothing live.

## Rollout recommendation (separate from any deployment decision)

**Do not roll out yet.** The unenrolled 0.85.0 client reported the requested
local modes on a reused state volume. The 0.82.0 client omitted both status
fields. Configuration tests confirmed that LunarWing rejects the old pin with
ML-KEM enabled. The three DNS source files compared in case 5 matched. The
enrolled lifecycle, tenant regeneration, peer traffic, live DNS and routing,
and authorized rollback remain unverified.

## Outstanding acceptance checks

Use an authorized disposable test tenant, the image prerequisites above and
`ic/scripts/lunarwing-mt-admin.sh` for tenant operations. On #1313, record
the date, outcome (pass, fail or blocked), redacted evidence and any linked
defects for each case:

1. Record the revision, UTC time, image digests, both peer versions and
   redacted identifiers. Verify default-off behavior and the opted-in local
   mode inside the enrolled sidecar at startup, adoption and join.
2. Verify traffic on a compatible pair and record the identified peer's
   `quantumResistance` on both ends, separately from local and gateway status.
3. On a controlled mixed-version pair, verify classical connectivity in
   permissive mode and traffic refusal in strict mode.
4. Keep the same enrollment through strict → permissive → off. At each step
   check that tenant regeneration preserves the requested settings, the saved
   profile matches them and connectivity follows the selected policy.
5. Run the gated lane and the [DNS and routing checklist](../guides/SANDBOX_TUNNEL_NETWORKING.md#netbird-bump-checklist).
   Record the sidecar-only resolver, expected public lookup result and zero
   uplink DNS traffic.
6. Keep the configuration refusal evidence separate from the
   [rollback exercise](../guides/SANDBOX_TUNNEL_NETWORKING.md#ml-kem-netbird-0850-experimental).
   Only with explicit tenant-owner approval to opt out, verify the approved
   mode and connectivity after rollback, then restore the test baseline.
   Without approval or any prerequisite, leave the exercise blocked.

## Hygiene

No setup keys, credentials, raw status dumps, peer FQDNs or overlay addresses
appear in this record. No tenant configuration was changed, no service was
restarted, and no production or fleet-wide policy was touched. All probe
containers were removed; no sidecar or test container was left running. The
2026-12-31 prerequisite check was read-only and started no containers.
