# WI#1347 — NetBird 0.85.0 nftables sidecar image (Linux amd64)

Evidence record for [work item #1347](https://git.lunarwing.org/lunarwing/lunarwing2/-/work_items/1347),
the 0.85.0 image prerequisite for [#1313](https://git.lunarwing.org/lunarwing/lunarwing2/-/work_items/1313).

Recorded 2027-01-02 on the dev/test rig. **This record authorizes nothing:** no
enrollment, no tenant change, no rollback, no rollout. All live acceptance and
the separate 0.82.0 rollback derivative stay under #1313.

## Run identity

| Field | Value |
|---|---|
| LunarWing revision | `2007e5a3de53bd2a6660f9fc4af9ffa706f16837` (branch `rarity/kimi-wi1347-20270102-0201`) |
| UTC window | 2027-01-02T02:05Z – 2027-01-02T02:19Z |
| Host | Gentoo, kernel 6.18.63, x86_64, rootless Podman 6.1.4 |
| Build / check | `ic/scripts/build-tunnel-netbird-image.sh`, `ic/scripts/check-tunnel-netbird-image.sh` |

## Why the image is needed

The default NetBird pin is an OCI multi-architecture index. Its Linux amd64
member ships `iptables` and `libnftnl` but no `nft` executable, and LunarWing
installs and verifies its egress firewall with `nft` inside the sidecar
(`ic/src/sandbox/tunnel_sidecar.rs`). Without `nft`, startup fails closed with
`egress firewall setup failed; the sidecar image must provide nftables` and
every health check refuses sandbox execution. The same finding was recorded for
the 0.82.0 pin; it is specific to the inspected platform.

## Image identities — keep these distinct

| Identity | Value |
|---|---|
| Upstream multi-architecture index (the `default_image` pin) | `docker.io/netbirdio/netbird@sha256:a67bb1e44ef35c52ebf984559f7b273fbb19cdd299168817637adcd14869df5d` |
| Upstream amd64 platform manifest (base the derivative was built from) | `sha256:2d782a60adaa54da2d27c4e0d0399f2f1a3c27f28de4839f8e1b84f4492b8cca` |
| Upstream amd64 image ID (local) | `960b9411239a0ecb5263848dfbe2a5894f539e239a7ecb8062a16a5d9f44d225` |
| Base OS / client | Alpine 3.24.4, NetBird `0.85.0` |
| Package added | `nftables=1.1.6-r1` (`nftables v1.1.6 (Commodore Bullmoose #7)`, `/usr/sbin/nft`) |
| **Derivative image ID** (compare after loading) | `9005a26db924a5886baeb456cd3dffcf9fb5474ddf005f16c735975540a84a1e` |
| Derivative manifest digest, clean build in the building store | `sha256:4436bf37bbf84199c150e764a0887397c5021627c7dd073e54e5d7a82e502da2` |
| Reported derivative OCI manifest digest (`oci-dir` calculation at `2007e5a3d`) | `sha256:c0db3f1f8a72e535cc8d7838f08815d9c4a2ae5b730ec403b7537dfaa8503a56` |
| Derivative tag | `localhost/lunarwing-tunnel-netbird:0.85.0-nft` (local only, not published) |

**Original transfer format unconfirmed.** The January 2 build script used
`podman save --format oci-dir` to calculate the OCI digest. The trial notes
called the transfer OCI but showed `podman save` without `--format`, which
selects `docker-archive` on Podman 6.1.4. The available record contains no
command trace. The reported `c0db3f1f…` value cannot establish which archive
was loaded or which reference will resolve in another store.

The corrected builder reads `image_export_digest` from the single manifest
descriptor in an **`oci-archive`** and reports `image_export_format` alongside
the build store's `image_digest` and `image_id`. Follow the
[transfer procedure](../guides/SANDBOX_TUNNEL_NETWORKING.md#the-nftables-sidecar-image-wi1347):
use `podman save --format oci-archive`, then `podman load` in the destination
store. For a default `docker-archive`, take the digest from the loaded tag
there. In either case, compare the loaded ID with the trusted build and run
`ic/scripts/check-tunnel-netbird-image.sh --expected-image-id "$image_id" "$ref"`
on the full destination `repository@sha256:…` before selecting it.

### Transfer regression — 2027-01-02, Podman 6.2.0

`bash ic/scripts/tests/test-tunnel-netbird-transfer.sh` imported a one-file
fixture into a temporary VFS store and loaded each archive into a separate
empty store. The test ran in a network namespace without external access.
These values identify **only the inert fixture**:

| Save command | Destination manifest digest | Verified image ID (prefix) |
|---|---|---|
| `podman save --format oci-archive` | `sha256:a395817ce1962a1d3928fb35b9d04fff73c7f5c5834c4f300c7ef2a29cdd298c` | `3c8b298fa862…` |
| `podman save` (default `docker-archive`) | `sha256:df43e15713e6935731768246fca263dc4f1eec59f85d5f062c23e9f012ad704c` | `3c8b298fa862…` |

Both full destination references resolved to the source image ID. Only the
OCI archive matched the builder's export digest. Looking up the OCI reference
in the Docker archive store failed. No NetBird image or tenant was involved.

## What the derivative changes

Only one layer is added on top of the pinned base: `apk add --no-cache
nftables=1.1.6-r1`, a build-time `nft --version` and `netbird version` gate, and
removal of `/var/log/apk.log` (its wall-clock content is the only thing that
made two clean builds differ). Verified identical between base and derivative:

- entrypoint `/usr/local/bin/netbird-entrypoint.sh`, no `CMD`
- all six environment variables (`NETBIRD_BIN`, `NB_LOG_FILE`, `NB_DAEMON_ADDR`,
  `NB_ENABLE_CAPTURE`, `NB_ENTRYPOINT_SERVICE_TIMEOUT`, `PATH`)
- working directory `/`, root user (empty `User`)
- platform `linux/amd64`

Privileges and the read-only runtime are therefore unchanged: the sidecar still
runs with `--cap-drop=ALL --cap-add=NET_ADMIN --cap-add=NET_RAW
--cap-add=NET_BIND_SERVICE --security-opt=no-new-privileges --read-only`, and
the derivative adds no capability, no setuid change and no writable path.

## Reproducibility

Two consecutive `--no-cache` builds with the script's flags
(`--platform linux/amd64 --pull=never --timestamp=0 --created-annotation=false`)
produced the same image ID and the same manifest digest
(`sha256:4436bf37…`). Three sources of nondeterminism were found and removed:
the default build timestamp, the creation annotation, and `/var/log/apk.log`.
A rebuild is only expected to reproduce while the base digest and the pinned
package version stay available; `nftables=1.1.6-r1` is a pin in the base's
Alpine repositories, not a content-addressed download.

## Offline image check

At `2007e5a3d`, `ic/scripts/check-tunnel-netbird-image.sh` ran containers with
`--rm --network none --read-only --cap-drop=ALL
--security-opt=no-new-privileges --entrypoint /bin/sh`. The current checker
also sets `--pull=never`, requires the exact entrypoint array and accepts
`--expect-missing-nft` only when the probe succeeds and reports absence.
Neither version starts the NetBird daemon or requires tenant credentials.
Both check the platform, NetBird version and acceptance tools (`nc`, `wget`,
`ping` and `nslookup`); ordinary readiness also requires `nft --version`.

Original results:

| Target | Expectation | Result |
|---|---|---|
| Derivative by tag | pass | exit 0 — nft `/usr/sbin/nft` v1.1.6, NetBird 0.85.0, all four tools, entrypoint preserved |
| Derivative by reported OCI digest (original archive format unconfirmed) | pass | originally reported exit 0, image ID `9005a26d…`; repeat in the destination store |
| Upstream amd64 base | fail | exit 1 — `does not provide a working nft executable` |
| Upstream amd64 base with `--expect-missing-nft` | pass | exit 0 — `nft absent, as expected for the upstream base` |
| Derivative with `--expect-missing-nft` | fail | exit 1 — `unexpectedly provides nft` |

The last two rows show the check is not one-directional: it detects the absent
executable on the original base and passes on the derivative.

### Firewall install under the sidecar's own restrictions

A LunarWing-shaped ruleset (`table inet lunarwing_sandbox_egress`, input and
output chains, `policy drop`, loopback and `meta mark 0x0001bd00` accepts) was
piped to `nft -f -` with `--network none --read-only --cap-drop=ALL
--cap-add=NET_ADMIN --security-opt=no-new-privileges`:

- derivative: `INSTALL_OK`, and `nft list table inet lunarwing_sandbox_egress`
  returned the installed table
- upstream base: `/bin/sh: nft: not found`, exit 127

## Fail-closed behavior (unchanged, now covered by tests)

No production code path changed. Two unit tests in
`ic/src/sandbox/tunnel_sidecar.rs` drive a sidecar whose `nft` exec always
fails:

- `startup_fails_closed_when_the_sidecar_image_has_no_nft` — one install
  attempt, error `egress firewall setup failed; the sidecar image must provide
  nftables`
- `health_check_fails_closed_when_the_sidecar_image_has_no_nft` — no install
  attempt, error `egress firewall is absent or altered; refusing sandbox
  execution`

## Verification

- The original 18-job run reported 68 passing sidecar tests, clean Clippy
  and formatting. [Pipeline 11050](https://git.lunarwing.org/lunarwing/lunarwing2/-/pipelines/11050)
  passed all 68 tests in both library configurations at `cb3a0edff`.
  For local reruns from `ic/`, use `taskset -c 0-11 cargo test -j12 --lib sandbox::tunnel_sidecar::tests::`,
  `taskset -c 0-11 cargo clippy -j12 --lib --tests -- -D warnings` and
  `taskset -c 0-11 cargo fmt --all -- --check`.
- `python3 scripts/check_no_panics.py --base 8391fde6f… --head HEAD` — OK
- `shellcheck --severity=warning` on both new scripts — clean
- `bash ic/scripts/tests/test-tunnel-netbird-image.sh` — the stub runtime
  confirmed rejection of a different entrypoint, extra arguments, an image
  ID mismatch, an ambiguous OCI index and a runtime error during the
  missing-`nft` probe. It also checked the offline runtime restrictions.

## Hand-off to #1313

- **Same derivative for both configuration paths.** The daemon reads
  `SANDBOX_TUNNEL_IMAGE`; the gated integration lane
  (`ic/tests/podman_sandbox_tunnel_integration.rs`) reads
  `LUNARWING_E2E_NETBIRD_IMAGE` and reuses that image for the primary sidecar,
  the plain second peer and the joined run. Both must name the derivative, by
  the digest that resolves in the store running the test — not the upstream
  index and not a digest from a different store.
- The image prerequisite for cases 1–5 requires a verified derivative in the
  authorized test store. The 0.82.0 rollback derivative (case 6) is **not**
  built here.
- Live cases, rollback and rollout remain open under #1313.

## Not done here

No image was published, pushed or loaded into any tenant store; no tenant was
configured; no NetBird peer was enrolled; no management service was contacted.
The only side effects were local images in the dev rig's rootless Podman store.
