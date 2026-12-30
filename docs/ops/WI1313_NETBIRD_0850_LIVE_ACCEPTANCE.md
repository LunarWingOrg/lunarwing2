# WI#1313 — NetBird 0.85.0 live sidecar acceptance (ML-KEM, DNS isolation, rollback)

Evidence record for [work item #1313](https://git.lunarwing.org/lunarwing/lunarwing2/-/work_items/1313),
the live-acceptance follow-up to [#1188](https://git.lunarwing.org/lunarwing/lunarwing2/-/work_items/1188)
and !3593 (merged as `d7ad6f0d5`).

Recorded 2026-12-30 by SweetieBot. **This item authorizes no production rollout or
fleet-wide policy change; nothing here was rolled out.**

## Run identity

| Field | Value |
|---|---|
| LunarWing revision | `cf879f440cbc7482fb0426f3bc589ab94a7d00b5` |
| UTC window | 2026-12-30T19:08Z – 2026-12-30T19:15Z |
| Host | dev/test rig, rootless Podman 6.1.4, OpenRC |
| Sidecar image (pinned index) | `docker.io/netbirdio/netbird@sha256:a67bb1e44ef35c52ebf984559f7b273fbb19cdd299168817637adcd14869df5d` |
| Sidecar client version (in-image) | `0.85.0` |
| Sidecar local image id (amd64) | `960b9411239a0ecb5263848dfbe2a5894f539e239a7ecb8062a16a5d9f44d225` |
| Rollback image under test | `docker.io/netbirdio/netbird@sha256:eca5b274c635bfbb04ec6724a0712d1146190dd450eea199eeb83916fdd94965` (`0.82.0`) |
| Test identifiers | redacted; no tenant on this host runs `SANDBOX_TUNNEL_PROVIDER=netbird` |

**Peer versions: unavailable.** The only enrolled peer on this host runs client
`0.83.1`, which predates ML-KEM. No `0.85.0` peer, no compatible pair and no
mixed-version pair could be enrolled (see *Blocked prerequisites*). Every
peer-dependent case below is therefore reported **unknown**, not pass.

## What "live" means in this record

Two distinct kinds of evidence appear below and are never mixed:

- **Live** — observed from a running 0.85.0 sidecar container on this host.
- **Source** — read from the `v0.85.0` tag of `netbirdio/netbird` and diffed
  against the locally held `v0.82.0` tree. Source evidence is *not* a substitute
  for a live DNS/routing run and is labelled as such.

## Results by acceptance case

### Case 1 — default-off, and opted-in local mode at startup / adoption / join — **PASS (local mode), BLOCKED (peer identifiers)**

Live, one container per mode, `netbird status --json` read inside the sidecar:

| Requested (`NB_ENABLE_PQ_MLKEM` / `NB_PQ_MLKEM_STRICT`) | `mlkemEnabled` | `mlkemStrict` | `quantumResistance` | Result |
|---|---|---|---|---|
| both unset (default) | `false` | `false` | `false` | pass — default is off |
| `true` / `false` (permissive) | `true` | `false` | `false` | pass |
| `true` / `true` (strict) | `true` | `true` | `false` | pass |
| `false` / `false` (explicit off) | `false` | `false` | `false` | pass |

The sidecar reports both fields as real booleans in every mode, so LunarWing's
`verify_netbird_mlkem` probe (`ic/src/sandbox/tunnel_sidecar.rs:1963`) has the
fields it requires. `quantumResistance` stayed `false` throughout: it is the
Rosenpass field, and ML-KEM correctly does not set it.

Probe coverage at the three documented points is confirmed in code, not just in
the guide:

- **startup** — `start_fresh` → `wait_provider_ready` →
  `provider_and_resolver_ready` → `provider_health` → `verify_netbird_mlkem`.
- **adoption** — `ensure_healthy` (`tunnel_sidecar.rs:1536`) calls
  `provider_health` at line 1559.
- **join** — `container_for_run` (line 1349) calls `ensure_healthy` before every
  run, and again after bounded recovery.

The `tracing::warn!` at `tunnel_sidecar.rs:1668` that logs "confirmed its local
experimental ML-KEM settings" fires only after `wait_provider_ready` returned
`Ok`, so the log cannot precede a real verification.

**Blocked part:** the case also asks for both peer versions and redacted test
identifiers. No test peers exist on this host, so those are recorded as
unavailable above.

### Case 2 — compatible pair, traffic, and `quantumResistance` on both ends — **BLOCKED (unknown)**

Not attempted: no compatible (0.85.0 ↔ 0.85.0) pair could be enrolled. Local
`mlkemEnabled` / `mlkemStrict` observations from case 1 are kept separate from
peer evidence and must not be read as a peer result. Gateway-host observations
are likewise not claimed — the host's own peer list belongs to that host.

### Case 3 — mixed-version pair, permissive connects / strict refuses — **BLOCKED (unknown)**

Not attempted: requires two enrolled peers at different client versions. Per the
work item, a pending key alone cannot establish this result, and no traffic
outcome was observed, so no result is claimed either way.

### Case 4 — same enrollment through strict → permissive → off — **PASS (local policy + saved profile), BLOCKED (connectivity)**

Live, one persistent `/var/lib/netbird` volume reused across four container
starts, changing only the two ML-KEM env vars:

| Step | Requested | Reported | Result |
|---|---|---|---|
| 1 | strict | `mlkemEnabled=true`, `mlkemStrict=true` | pass |
| 2 | permissive | `mlkemEnabled=true`, `mlkemStrict=false` | pass |
| 3 | off | `mlkemEnabled=false`, `mlkemStrict=false` | pass |
| 4 | strict again | `mlkemEnabled=true`, `mlkemStrict=true` | pass — no stale-profile carry-over |

The saved profile follows the requested choice: after the run, the volume's
`default.json` carried `MLKEMEnabled`, `MLKEMStrict`, `RosenpassEnabled` and
`RosenpassPermissive` as explicit booleans. Step 4 is the load-bearing one — a
profile that retained a previous mode would have reported the old value.

**Blocked part:** "connectivity matches the selected policy" needs an enrolled
peer, so no traffic claim is made.

### Case 5 — gated NetBird lane, DNS and routing checks — **BLOCKED (lane not runnable); DNS checklist verified at source level**

The lane (`ic/tests/podman_sandbox_tunnel_integration.rs`,
`tunnel_sidecar_netbird_live`) requires `LUNARWING_E2E_NETBIRD_TESTS=1`, a
management URL, a reusable setup-key file and a second enrolled peer. **No
setup key exists on this host**, so the lane was not run and no DNS or routing
result is claimed. Specifically *not* claimed: the sidecar-only resolver
behaviour, the expected public-lookup result, and zero uplink DNS traffic.

What *was* established is the source-level precondition the guide's bump
checklist rests on. Each item was read from the `v0.85.0` tag and diffed against
the locally held `v0.82.0` tree:

| Checklist item | v0.85.0 finding | Diff vs v0.82.0 |
|---|---|---|
| Client writes only its own listener into `/etc/resolv.conf` | `file_unix.go` `updateConfig` passes `[]string{nbNameserverIP.String()}` — one nameserver, no appended upstreams | **0 lines changed** |
| Listener binds the `wt0` address on port 53 | `service_listener.go` `evalListenAddress` → `testFreePort(DefaultPort)`, candidate order starts with `s.wgInterface.Address().IP`; `DefaultPort = 53` (`service.go:12`) | **0 lines changed** |
| Resolver sockets are not marked | `upstream_general.go` uses a plain `dns.Client{Timeout: ClientTimeout}` with `ExchangeWithFallback`; no `SO_MARK` / `SetMark` anywhere in the package | **0 lines changed** |
| Advanced routing stays on | `NB_USE_LEGACY_ROUTING`, `NB_SKIP_SOCKET_MARK`, `NB_DISABLE_CUSTOM_ROUTING` do not appear in `build_sidecar_args` — all three stay unset | n/a (LunarWing side) |

The three upstream files are byte-identical between the two versions, so the
0.82.0-proven DNS boundary is not disturbed by the bump. This is strong
precondition evidence, **not** a live DNS pass.

### Case 6 — refusal of the 0.82.0 rollback pin while ML-KEM is requested — **PASS (refusal), BLOCKED (authorized rollback exercise)**

**Refusal, live.** With `NB_ENABLE_PQ_MLKEM=true` and
`NB_PQ_MLKEM_STRICT=true` set on a 0.82.0 sidecar:

- `netbird status --json` contains **no** `mlkemEnabled` and **no**
  `mlkemStrict` key at all — not `false`, absent. LunarWing's probe requires
  `Some(true)` and a matching strict boolean, so it fails closed on this image
  exactly as documented.
- `netbird up --help` on 0.82.0 has zero ML-KEM flags and no
  `NB_ENABLE_PQ_MLKEM` override, confirming the flags are ignored rather than
  honoured silently.

The up-front config gate is present in code and unit-tested:
`is_netbird_rollback_image` (`tunnel_sidecar.rs:383`) rejects both the 0.82.0
digest and the `netbird:0.82.0` / `netbird:v0.82.0` tags whenever
`SANDBOX_TUNNEL_NETBIRD_PQ_MLKEM` is set, with coverage at
`tunnel_sidecar.rs:5128`.

**Blocked part:** exercising an actual rollback requires a test tenant
explicitly authorized to opt out. No such tenant and no such approval exists
here, so per the work item this case stays open and blocked. The test baseline
was not touched, because no tenant was modified.

## Blocking prerequisite found: the pinned image has no `nft`

Independent of the missing setup key, the pinned 0.85.0 image **does not
contain the `nft` binary** (verified: `/usr/sbin/nft`, `/sbin/nft` and
`/usr/bin/nft` all absent; `iptables` and `libnftnl` are present). The 0.82.0
image has the same gap.

`install_egress_firewall` (`tunnel_sidecar.rs:2077`) shells out to `nft` inside
the sidecar and fails with *"egress firewall setup failed; the sidecar image
must provide nftables"*. So the default pin cannot reach a healthy sidecar on
its own — it needs the derivative image the guide mentions at
`SANDBOX_TUNNEL_NETWORKING.md:380` ("pin your own derivative after installing
nftables"), and no such derivative is built or committed in this tree.

This did not affect the case 1 and case 4 results: ML-KEM mode reporting is
independent of the firewall, and `install_egress_firewall` runs only after
`wait_provider_ready`, which an unenrolled sidecar never passes. It does mean a
future live run needs a nft-bearing derivative image **and** a setup key before
the full sidecar lifecycle can be exercised.

## Blocked prerequisites (summary)

| Prerequisite | State |
|---|---|
| Authorized test tenant opted into NetBird | missing — no tenant on this host sets `SANDBOX_TUNNEL_PROVIDER=netbird` |
| NetBird setup key | missing — no setup-key file, and no admin token to mint one |
| Two enrolled test peers (compatible pair) | missing |
| A 0.83.1 or older peer for the mixed-version pair | host peer is 0.83.1 but is not a disposable test peer |
| nft-bearing derivative sidecar image | not built in this tree |
| Approval to exercise a rollback opt-out | not granted |

## Rollout recommendation (separate from any deployment decision)

**Do not roll out yet.** The local-policy half of the acceptance is solid: the
0.85.0 sidecar reports `mlkemEnabled` / `mlkemStrict` correctly in all four
modes, transitions cleanly on a reused enrollment, writes both choices
explicitly into the saved profile, and the 0.82.0 rollback pin is refused both
by the config gate and by the live probe. The upstream DNS boundary is
byte-identical to the 0.82.0-proven version.

That is not enough for rollout. Every peer-dependent claim — `quantumResistance`
on both ends, permissive-versus-strict traffic outcomes on a mixed pair,
policy-matched connectivity across a mode transition — is still unobserved, and
the DNS and routing checks have never run against a live 0.85.0 sidecar. Those
are the exact cases this work item exists to close.

To unblock, in order: build and commit a nft-bearing derivative of the pinned
0.85.0 image; provision a disposable test tenant with a revocable setup key;
enroll one 0.85.0 peer and one pre-0.85.0 peer; then re-run cases 2, 3, 4
(connectivity half), 5 and 6 against it.

## Hygiene

No setup keys, credentials, raw status dumps, peer FQDNs or overlay addresses
appear in this record. No tenant configuration was changed, no service was
restarted, and no production or fleet-wide policy was touched. All probe
containers were removed; no sidecar or test container was left running.
