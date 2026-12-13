# Release Notes for LunarWing v2.2.4.0

## Codename: Saki-yomi (先読み) — "Foresight."

> The move not yet made,  
> read three moves past the board's edge —  
> the hand arrives first. 先読み

*A clan endures by what it sees coming.*

Shinobi endured, Kuran built the connections and the clan house, and Metsuke set the inspector within it. But an inspector who watches only the present learns the shape of a failure after it has already landed.

**Saki-yomi is that foresight: the move read before it is played, the failure named while it is still only a likelihood.** This release strengthens the evidence behind health checks, tightens worker exposure, makes installed extensions independently verifiable, and introduces explicit hybrid key-exchange policies.

**Release date:** 2026-12-13

## Highlights

- **Hybrid key exchange:** SSH, outbound TLS, and PostgreSQL TLS support `hybrid-first` (default), `hybrid-required`, and `classical-only` policies, with negotiated-algorithm reporting and connection-level tests. This covers key establishment, not SSH authentication or every transport.
- **Extension integrity and refresh:** Installed WASM extensions receive build provenance, independent version checks, verification commands, and optional periodic refresh. Failed upgrades can restore previously working artifacts rather than leave a tenant broken.
- **Safer worker health endpoints:** Health listeners default to loopback across all five worker lanes. Pebble rejects non-loopback health binds unless `HEALTH_BIND_HOST_ALLOW_ROUTABLE=1` is explicitly set. Worker image checks also verify required SSH-client availability.
- **More useful health evidence:** Missing paging configuration is distinguished from deliberately disabled notifications; inactive vision services no longer produce permanent false alarms. A new `postsmoke-probe` checks tenant health after workload testing and reports inconclusive results distinctly.
- **Dependency security:** Wasmtime/WASI move to `48.0.11`, alongside updates to Serde, `serde_json`, `ecdsa`, and `p521`. The P-521 update addresses the affected vulnerable dependency pairing

## Security and reliability

- Extension installation and verification treat tenant-writable records as untrusted, constrain artifact paths, and avoid blocking on hostile file types
- OpenCode 2 detects effective endpoint drift and malformed or unreadable configuration. Detection is not an egress-enforcement boundary
- Worker build and upgrade checks better handle SSH prerequisites, older tenant revisions, image exposure, and stale build artifacts. Older OpenCode 2 tenant revisions without the verifier remain permitted with an explicit warning
- XMPP startup checks the identity of an existing bridge executable and repairs provably stale managed bridges before startup
- Tenant lifecycle commands handle missing rootless accounts more safely. Vision is marked disabled only when the former tenant identity is also proven idle; existing incorrect disabled records still require manual review
- PostgreSQL image pins are made more deliberate, with protection against unnoticed Debian base changes that could affect collation
- Agent repair and routine dispatch now report terminal failures more clearly, retry sandbox availability checks, and escalate repeated failures. Test and cancellation handling has also been stabilized

## Tools and workers

- The GitLab WASM tool reads bounded file windows to avoid exhausting memory on large source files
- Capability metadata and installed artifact versions receive stronger consistency checks
- Computer-use actions awaiting approval can refresh an expired screenshot if its dimensions and pixel grid still match. The action result still needs inspection
- Kimi Code is pinned to **2.9.0** and OpenCode 2 to **v2.4.4**
- Worker Quadlet updates are staged more safely, and SSH preflight can reject incompatible target revisions before tenant shutdown

## Compatibility

| Component | Version / status |
|---|---|
| LunarWing packages | `2.2.4`; Rust MSRV `1.96.1` |
| Wasmtime / WASI | `48.0.11` |
| HTTP / TLS / SSH | reqwest `0.13.5` (patched), rustls `0.23.48`, russh `0.65.4` |
| Kimi Code / OpenCode 2 | `2.9.0` / `v2.4.4` |
| Shared Debian snapshot | `20261205T023315Z` |
| Database schema | No SQL migration changes since `v2.2.3.0` |

These are checked-in versions, not confirmation of deployed worker images or final publication gates.

## Upgrade notes

1. **Rebuild the daemon, XMPP bridge, and enabled WASM extensions.** Use `ic/scripts/lunarwing-mt-admin.sh verify-extensions <tenant>` and `refresh-extensions <tenant>` as needed. A successful rollback does not mean the new upgrade completed.
2. **Rebuild and verify worker images** through the protected candidate, scan, and promotion process. Worker health checks should run from the container's loopback context.
3. **Review key-exchange policy.** `hybrid-first` allows classical fallback; `hybrid-required` may disconnect older peers. SSH, outbound TLS, and database TLS are configured separately.
4. **Review externally used P-521 signing keys** against the relevant advisory if affected deterministic prehash signing may have occurred. Updating the library does not repair an already exposed key.
5. **Enable periodic extension refresh only if desired:** `HEALTH_EXTENSION_ARTIFACT_REFRESH=true`, with `HEALTH_EXTENSION_ARTIFACT_REFRESH_INTERVAL_SECS` defaulting to `604800` seconds.
6. **Check older OpenCode 2 tenant revisions.** Versions `v2.1.2.0` through `v2.1.6.0` lack the out-of-band verifier. Upgrade to `v2.1.7.0` or newer and rebuild to restore that check.
7. **Review existing `vision.mode=disabled` records** on tenants whose former account may have left running workloads. Earlier migration results are not automatically reconsidered

## Known limitations

- Hybrid key exchange does not provide post-quantum SSH authentication or cover OMEMO, every tunnel, or deployment-managed TLS termination. Rosenpass is upstream-deprecated and remains optional.
- Worker exposure and endpoint-drift checks are detection and configuration safeguards, not containment against a compromised agent. Tenant worker credentials and egress remain governed by separate policy.
- Extension provenance does not attest arbitrary external builds. A healthy rollback does not establish that a forward upgrade succeeded.
- OpenCode 2 Console-policy acceptance remains inconclusive. Broader live computer-use and portal acceptance are not established by the automated checks.
- Shared-room privacy still depends on correct channel message classification; prompt-based silence is not an enforcement boundary.
- Harness redaction remains best-effort; worker isolation is per task container, not per job sharing its UID. Manually launched services must preserve restrictive file permissions.
- Git shell preflight is not a general authorization boundary. Use forge permissions and branch protection for repository access control.
- Some dependencies and advisory acceptances remain held. Wingtip's native socket transport and broader desktop acceptance remain future work.
- Vision records previously marked disabled are not automatically re-evaluated. Operators must correct incorrect records to restore monitoring.

## Contributors

cmcsun, SweetieBot, Crucible, Tenpo, Paseo, Baud, and several anonymous members of the LunarWing foundation.

*The move not yet made is the one worth preparing for.*
