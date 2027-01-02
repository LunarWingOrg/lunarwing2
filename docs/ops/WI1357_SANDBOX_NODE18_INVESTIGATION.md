# WI#1357 — Debian support for sandbox Node.js 18, and a recommended runtime

Investigation record for [work item #1357](https://git.lunarwing.org/lunarwing/lunarwing2/-/work_items/1357).
**Investigation only.** No Dockerfile, image, pin, tenant or rollout is changed by
this record; image updates and rollout stay in follow-up work. The Kimi and
LunarDepth worker runtime change in
[#1312](https://git.lunarwing.org/lunarwing/lunarwing2/-/work_items/1312) is out of
scope and is not touched.

## Run identity

| Field | Value |
|---|---|
| LunarWing revision | `0b6d8d87034781fc1b22148434192b87f128c316` (branch `aj/kimi-wi1357-20270102-1001`) |
| Evidence date | 2027-01-02 UTC |
| Host | x86_64, rootless Podman 6.2.0, no `qemu-aarch64-static` |
| Sandbox pin under test | `ARG DEBIAN_SNAPSHOT=20261230T083227Z` (`ic/docker/sandbox.Dockerfile:32`) |
| Sandbox image built | `lunarwing-sandbox:wi1357`, image id `f2a9dfc5b256575d73ac0b72f7bea083836a8f082fc53125d0e6cc3528da532b`, digest `sha256:02893067e023184ba9a48d719a318424680fe77796d261c6fa62d42da25cd4ed`, 938 MB |

**Evidence caveat.** This host's rootless Podman 6.2.0 / crun fails every default
seccomp setup (`linkat '.cache/seccomp/…' … Operation not permitted`), so both probe
builds used `podman build --security-opt seccomp=unconfined`. That affects the build
sandbox only; the runtime measurements below were taken with the runner's own
hardening flags re-applied explicitly. **arm64 was not built or run** — see the gap in
§1.

---

## 1. Recorded revisions and runtime versions

### 1.1 Fixed-snapshot path — `ic/docker/sandbox.Dockerfile`

Package-index evidence, snapshot `20261230T083227Z`, per architecture:

| Index | Arch | `nodejs` | `libnode108` | `npm` |
|---|---|---|---|---|
| `bookworm` (main) | amd64 | `18.20.4+dfsg-1~deb12u2` | `18.20.4+dfsg-1~deb12u2` | `9.2.0~ds1-1` |
| `bookworm` (main) | arm64 | `18.20.4+dfsg-1~deb12u2` | `18.20.4+dfsg-1~deb12u2` | `9.2.0~ds1-1` |
| `bookworm-updates` | amd64/arm64 | absent | absent | absent |
| `bookworm-security` | amd64 | `18.20.4+dfsg-1~deb12u3` | `18.20.4+dfsg-1~deb12u3` | absent |
| `bookworm-security` | arm64 | `18.20.4+dfsg-1~deb12u3` | `18.20.4+dfsg-1~deb12u3` | absent |

**Runtime evidence (amd64, built image, as the sandbox user).** This closes the gap
run 898 left open:

```
$ podman run --rm --user 1000:1000 lunarwing-sandbox:wi1357 \
    bash -lc 'id; dpkg-query -W nodejs libnode108 npm; node --version; npm --version'
uid=1000(sandbox) gid=1000(sandbox) groups=1000(sandbox)
libnode108  18.20.4+dfsg-1~deb12u3  amd64
nodejs      18.20.4+dfsg-1~deb12u3  amd64
npm         9.2.0~ds1-1             all
v18.20.4
9.2.0
```

`node` is `/usr/bin/node` (`/usr/bin/nodejs` is a symlink to it) and `npm` is
`/usr/bin/npm` → `../share/nodejs/npm/bin/npm-cli.js`. Both are world-readable and
executable by uid 1000. The in-image Debian nodejs payload is ~129 MB installed
(`libnode108` 46 MB, `nodejs` 4 MB, `npm` 3 MB, `node-*` dependencies the rest).

The three snapshot index files fetched for this run hash as
`9e0b5aab…` (main), `87e7e940…` (updates) and `c749b9ee…` (security); the security
`Release` file is `Date: Tue, 29 Dec 2026 23:52:42 UTC`,
`Valid-Until: Tue, 05 Jan 2027 23:52:42 UTC`. The security index's
`main/binary-amd64/Packages.xz` hash matches the `by-hash/SHA256/` entry the archive
itself advertises, so the index is the signed one, not a redirect artefact.

**arm64 evidence gap.** amd64 and arm64 are the two architectures this image
supports. arm64 was verified at package level only:

| Artifact | Index SHA256 | Downloaded SHA256 | Match |
|---|---|---|---|
| `nodejs_18.20.4+dfsg-1~deb12u3_amd64.deb` | `97d0944c…69ecc` | `97d0944c…69ecc` | yes |
| `nodejs_18.20.4+dfsg-1~deb12u3_arm64.deb` | `09913373…0b314` | `09913373…0b314` | yes |
| `npm_9.2.0~ds1-1_all.deb` | `1e31d6a0…3a068` | `1e31d6a0…3a068` | yes |

Both architectures' `.deb` files carry identical Debian changelogs. The arm64
**runtime** (`dpkg-query` / `node --version` / `npm --version` as uid 1000 in an
arm64 image) remains unmeasured on this host and is carried into §4.

### 1.2 Moving-source path — `ic/Dockerfile.worker`

`ic/Dockerfile.worker:24-44` installs `nodejs` and `npm` from the base image's own
`/etc/apt/sources.list.d/debian.sources`, which points at live
`http://deb.debian.org/debian` (`bookworm`, `bookworm-updates`) and
`http://deb.debian.org/debian-security` (`bookworm-security`) — the file's own
comments record a `20260824T000000Z` snapshot that is **not** applied. A probe image
built from the same digest-pinned base plus `apt-get install -y --no-install-recommends
nodejs npm` resolves today to:

```
libnode108:amd64  18.20.4+dfsg-1~deb12u3
nodejs            18.20.4+dfsg-1~deb12u3
npm               9.2.0~ds1-1
v18.20.4
9.2.0
```

**Both image paths therefore land on the same three package versions today.** The
moving-source path additionally has no build-time pin at all, so its result changes
with the archive; the two paths agreeing today is a coincidence of the archive, not a
contract.

### 1.3 Other images carrying the same Debian Node 18

`nodejs`/`npm` are also apt-installed by `kimicode4lunarwing/Dockerfile:196`,
`pebble4lunarwing/Dockerfile:182`, `opencode4lunarwing/Dockerfile:221` and
`opencode2.4lunarwing/Dockerfile:245`. In all four the install sits inside a
`WITH_TOOLCHAINS=true` branch whose default is `false`, so the shipped slim runtime
images do not carry it. Same exposure class, outside this item's scope — recorded
here so a follow-up does not have to rediscover it.

---

## 2. Debian coverage, maintenance dates, and backport history

### 2.1 Upstream

`nodejs/Release` `schedule.json` (fetched 2027-01-02): **v18 end of life
2025-04-30**. v18.20.8 (2025-03-27) is the last upstream 18.x release; the sandbox
runs 18.20.4. Current lines: v22 (Jod) EOL 2027-04-30, **v24 (Krypton) EOL
2028-04-30**, v26 (Lithium) EOL 2029-04-30.

### 2.2 Distribution support window

Debian LTS schedule (wiki, last updated 2026-08-31): **Debian 12 bookworm released
2023-06-10, LTS window 2026-06-11 → 2028-06-30**, supported architectures i386, amd64,
armhf, arm64, ppc64el. Debian 13 trixie: 2025-08-09, LTS 2028-08-09 → 2030-06-30.

### 2.3 Backport history — Debian *is* still maintaining bookworm Node 18

Extracted from the shipped `changelog.Debian.gz` of
`nodejs_18.20.4+dfsg-1~deb12u3` (identical on amd64 and arm64):

| Version | Changelog date | CVEs fixed | Advisory |
|---|---|---|---|
| `18.20.4+dfsg-1~deb12u1` | 2024-07-09 | — (initial bookworm point release) | — |
| `18.20.4+dfsg-1~deb12u2` | **2026-04-06** | CVE-2025-23085, -23166, -55131, -59465, -59466, CVE-2026-21637, -21710, -21713, -21714 (9) | — |
| `18.20.4+dfsg-1~deb12u3` | **2026-08-16** | CVE-2026-48618, -48928, -48930, -48931, -48933, -48934, -56846, -56848, -56850, -58040, -58042 (11) | [DLA-4809-1](https://www.debian.org/lts/security/2026/dla-4809), published 2026-10-01 |

Both post-EOL backports were made by the Debian LTS team (Bastien Roucariès), so the
answer to "is Debian still maintaining these packages" is **yes — but only by
backporting individual CVEs onto an upstream-dead branch, and with a growing backlog
(§2.4).** `deb12u3` first appears in `debian-security` between snapshots
`20261001T000000Z` (still `deb12u2`) and `20261002T000000Z` (`deb12u3`).

### 2.4 The decisive finding — 45 open CVEs, bookworm vulnerable in all of them

Debian security tracker for source package `nodejs`, queried 2027-01-02:

| Release | Version | Status across the 45 open CVEs |
|---|---|---|
| bookworm | `18.20.4+dfsg-1~deb12u2` / `…u3` | **vulnerable in 45/45** (44 plain `vulnerable`, plus CVE-2026-21717 `vulnerable (no DSA, ignored)`) |
| trixie | `20.19.2+dfsg-1+deb13u3` | vulnerable in 42/45 (41 plain, 1 `no DSA, postponed`), fixed in 3 |
| forky | `24.24.0+dfsg+~cs24.19.4-2` | **fixed in 45/45** |
| sid | `24.24.0+dfsg+~cs24.19.4-4` | **fixed in 45/45** |

The set includes TLS/HTTP2/crypto authorization bypasses
(CVE-2026-143942, -143943, -143947, -144283), a client-certificate revocation bypass
(CVE-2026-143940), HTTP/2 use-after-free and memory-exhaustion issues
(CVE-2026-143941, -143936, -143938), and a **Permission Model bypass**
(CVE-2026-123873). Sixteen of the 45 are the CVEs fixed by Node
[v24.24.0](https://nodejs.org/en/blog/release/v24.24.0) (2026-12-07), which is the
line the repo already pins for CI and two workers.

`npm` is separately affected: bookworm `9.2.0~ds1-1` is vulnerable to CVE-2026-9496
(pacote DoS, pacote 11.2.7 → 21.5.1). Debian marks it `<no-dsa>` / *Minor issue* for
both bookworm and trixie; it is fixed only in forky/sid `npm 12.2.3+ds1-1`. The
sandbox's npm ships pacote 15.0.7 (inside the affected range); Node 24.24.0's bundled
npm 11.21.3 ships pacote **21.5.2**, which is outside it.

### 2.5 Snapshot coverage vs current distribution coverage

| Question | Answer |
|---|---|
| Does the pinned snapshot's security index differ from the live one for nodejs? | **No.** Both list `18.20.4+dfsg-1~deb12u3`. |
| Would refreshing the snapshot to the newest available (`20270101T204524Z`) change the Node version? | **No.** `bookworm` still `deb12u2`, `bookworm-security` still `deb12u3`, `bookworm-updates` still empty. |
| Does `bookworm-backports` offer a newer Node? | **No** — `nodejs` is absent from `bookworm-backports/main` entirely (verified against `Packages.xz`, 41 943 lines, 0 matches). |
| Does `trixie-backports` offer one? | **No** — likewise absent. |
| Does bookworm `main` itself carry anything newer? | **No** — `18.20.4+dfsg-1~deb12u2`, unchanged. |

**There is no in-distribution upgrade path from Node 18 inside bookworm.** The only
Debian sources of a CVE-clean Node are `forky` (testing) and `sid` (unstable), which
are not acceptable inputs for a reproducible, snapshot-pinned sandbox image.

### 2.6 `debian-security-support` classification

`debian-security-support 1:12+2026.06.30` — the version both in the pinned snapshot
and in current bookworm main — lists `nodejs` in **neither**
`security-support-ended.deb12` **nor** `security-support-limited` (the only `nodejs`
entries are `security-support-ended.deb9` for stretch's 0.10.29). So Debian has *not*
formally declared bookworm Node 18 support ended. That data package predates the
August 2026 `deb12u3` upload and the current 45-CVE backlog, so it is not evidence
that the branch is healthy — only that no one has written it down yet.

### 2.7 Already-broken functionality on Node 18

`docs/ops/ITEM1249_KAWARIMI_REHEARSAL.md:269` records a live `qmd` skill failure with
`qmd: not found`, **Node v18.20.4 < required 22**. The sandbox's Node 18 is therefore
already a *functional* blocker for at least one skill, independent of security.

---

## 3. Recommendation

### Recommendation: migrate the sandbox to Node.js 24 LTS from the digest-pinned upstream image; do not retain Debian Node 18 and do not refresh the snapshot as a remedy.

**Target:** `docker.io/library/node:24.24.0-bookworm-slim@sha256:57701ab7c5e907b8a28c043c4ae5dad66156fc2016bc05602f07d688cf2c0202`
— the OCI **index** digest already pinned as `CI_NODE_IMAGE`
(`.gitlab/ci/defaults.yml:74`) and by the Kimi and LunarDepth Dockerfiles, verified
2026-12-30, children present for **amd64, arm64 and ppc64le**. Node 24.24.0 is LTS
Krypton, released 2026-12-07, upstream EOL **2028-04-30**.

### Why each alternative loses

| Option | Verdict |
|---|---|
| **Retain Debian Node 18 + review date** | Rejected. 45 open CVEs with bookworm vulnerable in all 45 (§2.4), including TLS/crypto authorization bypasses and a Permission Model bypass, in an image that runs untrusted agent-authored `shell` commands. There is no realistic review date: `deb12u3` is already the newest bookworm revision and no newer one exists to wait for. |
| **Refresh the snapshot** | Rejected as a *remedy*. It fixes nothing for Node — the newest snapshot offers the identical `deb12u2`/`deb12u3` pair (§2.5). It remains correct and necessary for *other* packages, and is orthogonal to this item. |
| **Move to Debian trixie Node** | Rejected. trixie ships Node `20.19.2+dfsg-1+deb13u3`, whose upstream line (Iron) went EOL **2026-04-30**, and which is vulnerable in 42 of the same 45 CVEs. Migrating distributions to arrive at a second EOL runtime is strictly worse than a supported upstream pin. |
| **Use a Debian testing/unstable Node** | Rejected. Only `forky`/`sid` are clean, and neither is an acceptable input for a reproducible snapshot-pinned image. |
| **Drop Node from the sandbox** | Not recommended now. The sandbox's stated purpose includes a Node/npm toolchain for tenant `shell` commands, and `registry.npmjs.org` is in the default egress allowlist (`ic/src/sandbox/config.rs:343`). Removing it is a product decision, not a maintenance one. |

### Trade-offs and compatibility constraints

1. **Runtime consistency.** Choosing the already-pinned `24.24.0` index keeps one
   Node across `CI_NODE_IMAGE`, Kimi, LunarDepth and the sandbox, so a future bump is
   one digest. Node 22 would also satisfy the in-repo `engines` floors but is EOL
   2027-04-30 — three months of runway — and would need a *new* digest, not the
   existing one.
2. **Compatibility.** In-repo floors are `>=22.0.0`
   (`kimicode4lunarwing/scripts/package.json`), `>=22.19.0`
   (`lunardepth4lunarwing/scripts/package.json`) and `>=24.15.0` (Kimi Code 2.11.1).
   Node 24 satisfies all of them; Node 18 satisfies none. No code in the tree
   hardcodes `/usr/bin/node` or `/usr/bin/npm` for the sandbox — the only literal paths
   are `/usr/local/bin/node` in the Kimi and LunarDepth worker entrypoints, which are
   unrelated images. The Debian package's `nodejs`/`npm` symlink names should be
   preserved in the replacement so `command -v node`, `command -v nodejs` and
   `command -v npm` keep working.
3. **Base-image shape — the uid-1000 trap.** `node:24.24.0-bookworm-slim` already
   ships `node:x:1000:1000`, so a naive `FROM node:24.24.0-bookworm-slim` breaks
   `groupadd -g 1000 sandbox` (`GID '1000' already exists`) and therefore the
   `--user 1000:1000` / `keep-id:uid=1000,gid=1000` contract in
   `ic/src/sandbox/cli_runner.rs:94-146`. A probe on this host confirmed the working
   shape is to keep the existing `debian:bookworm-slim@sha256:88200866…` base and
   `COPY` `/usr/local/bin/node` plus `/usr/local/lib/node_modules` from the pinned Node
   image, recreating the `nodejs`/`npm`/`npx` symlinks, then creating the `sandbox`
   user exactly as today. That probe ran as uid 1000 under `--read-only`,
   `--cap-drop=ALL --cap-add=CHOWN`, `no-new-privileges` and a `/tmp` tmpfs, and
   reported `v24.24.0` / `11.21.3` with a successful `npm install`.
4. **Size.** The Node 24 COPY adds roughly 127 MB of binary plus 19 MB of
   `node_modules` and removes the ~129 MB Debian node payload, so the sandbox image
   should be close to size-neutral. Measure it on the real build rather than assuming.
5. **Coordinated pins.** Any sandbox change must move `ARG DEBIAN_SNAPSHOT` in
   lockstep with `CI_DEBIAN_SNAPSHOT` and the five worker Dockerfiles —
   `validate_worker_snapshots` (`.gitlab/scripts/validate_config.py:4860`) rejects
   divergent pins and any override that detaches the sandbox from the pinned set. A
   Node base-image COPY is orthogonal to that pin and does not need to move it.
6. **npm cache under a read-only rootfs.** Both Node 18 and Node 24 fail an
   unconfigured `npm install` inside the runner's `--read-only` rootfs, because the
   default cache `$HOME/.npm` is not writable (`ENOENT … mkdir '/home/sandbox/.npm'`).
   This is pre-existing behaviour, not a Node 24 regression; mt-admin already works
   around it for LunarDepth with `--env HOME=/tmp --env npm_config_cache=/tmp/npm-cache`
   (`ic/scripts/mt-admin-lib/17-lunardepth.sh:405`). Decide whether the sandbox should
   seed an equivalent default — that is a behaviour change and belongs in the
   follow-up, not here.

---

## 4. Follow-up checks

1. **arm64 runtime measurement.** Build and run the sandbox image for arm64 (an arm64
   runner, or `qemu-user-static` + binfmt) and record `dpkg-query -W nodejs libnode108
   npm`, `node --version` and `npm --version` **as uid 1000**. This record closes the
   amd64 half of run 898's gap; arm64 is index- and hash-verified only.
2. **Scan gap — the sandbox image has no CI scan job.** `.gitlab/ci/containers.yml`
   defines `worker-{pebble,opencode,opencode2,lunardepth,kimi}-{candidate,scan}`; there
   is **no** candidate or Trivy scan job for `lunarwing-sandbox`. The only automated
   gate on it is `validate_config.py`'s snapshot-pin check. Given the 45 open CVEs, a
   scan job (or an explicit documented decision not to have one) should be part of the
   migration MR.
3. **Reproducible builds.** Rebuild the sandbox image twice from the same revision and
   compare digests; record the result. This record's build digest
   (`f2a9dfc5…` / `sha256:02893067…`) was produced with
   `--security-opt seccomp=unconfined` because of the host crun/seccomp failure noted
   above, so it is a reference point, not a clean-room attestation.
4. **Coordinated snapshot pins.** Before any sandbox change, re-run
   `validate_config.py` and confirm `CI_DEBIAN_SNAPSHOT`, the five worker Dockerfiles
   and `ic/docker/sandbox.Dockerfile` still agree; confirm
   `LUNARWING_MT_SANDBOX_DEBIAN_SNAPSHOT` is unset or equal.
5. **Node/npm as the sandbox user.** In the built image, as uid 1000 with the runner's
   real flags (`--read-only`, `--cap-drop=ALL --cap-add=CHOWN`,
   `no-new-privileges`, `--pids-limit`, memory limit, tmpfs `/tmp` and
   `/home/sandbox/.cargo/registry`), verify `node --version`, `npm --version`,
   `command -v node/nodejs/npm`, a plain `npm install`, and a native-addon build
   (`node-gyp` is present at v9.3.0 with gcc/g++/make/python3 in the current image —
   confirm the replacement keeps that path working).
6. **Existing isolation — unchanged by this recommendation.** The runner already
   applies non-root uid 1000, `--read-only` rootfs, tmpfs `/tmp` and cargo registry,
   `--cap-drop=ALL --cap-add=CHOWN`, `--security-opt=no-new-privileges`, and
   memory/cpu/pids limits (`ic/src/sandbox/cli_runner.rs:370-425`), with
   `proxy-enforced` egress by default. Verify after migration that Node 24 needs no
   relaxation of any of these.
7. **Rollback.** Keep the current image as a labelled candidate and roll back by
   digest: mt-admin builds a changed sandbox image as a candidate before promoting and
   distributing it, and `restore-worker-images` re-tags a known-good `:latest`. Record
   both digests and the `report-sandbox-image` output for any tenant that retained the
   previous image.
8. **Scope hygiene.** Keep #1312's accepted worker runtime change separate, and decide
   separately what to do about the four `WITH_TOOLCHAINS=true` worker branches in §1.3
   that still apt-install Node 18.
