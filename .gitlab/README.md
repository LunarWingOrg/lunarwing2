# GitLab CI/CD

This directory implements unprivileged, secret-free merge request validation
plus protected worker-image candidate publication. Production package and tenant
deployment remain absent: current mt-admin upgrades rebuild per tenant and
cannot yet activate one verified CI artifact safely.

## Pipeline behavior

- Merge request pipelines replace branch pipelines once an MR is open.
- Branch, tag, schedule, API, trigger, and manual pipelines remain supported.
- MRs targeting the default branch **or** `aragents/kimil00p/*` run the full
  required validation matrix, including backend checks/tests, Clippy,
  architecture boundaries, Cavepony WASM, and cargo-deny. Do not use a reduced
  feature-branch pipeline as proof that integration will pass. An ordinary
  scratch branch can request that same matrix with the non-secret pipeline
  variable `LUNARWING_CI_FULL_VALIDATION=1` (for example, in **Run pipeline**).
  This flag does not enable protected worker publication or cache writes.
- Validation jobs are interruptible and receive no production credentials.
  Registry-writing candidate/promotion jobs are non-interruptible and exist only
  on a protected default branch or protected, version-shaped push tag.
- Cargo runs with CPU affinity `0-5` and at most two build jobs to bound peak
  memory. Workspace jobs use `scripts/cargo-ci.sh`; the standalone sidecar
  runner applies the same `taskset` bound from the repository root so the
  `ic/` vendored-source configuration does not leak into those crates. Rust
  test cases run serially because many mutate the process environment.
- PostgreSQL integration now uses a disposable pgvector service. Browser,
  native package, and production deployment work remains deferred until its
  separate prerequisites are met.

### Log-scrubber test feature boundary (WI#662)

`ci-config` runs `validate_log_scrubber_test_support` in
`scripts/validate_config.py` without needing Cargo or Git. It requires the
first-party `lunarwing_safety` package and its `test-support` feature to remain
present, rejects normal/build dependency activations (including renamed,
workspace-inherited and target-specific entries), and rejects forwarding that
feature from a manifest's feature table. No other feature of the safety crate,
including `default`, may imply `test-support`; this also prevents alias chains
from making the removal API available to production. The effective workspace
resolver must be 2 or 3 so dev-dependency features stay separate.

`tests/test_log_scrubber_feature_guard.py` covers these refusal paths and pins
the checked-in `remove_secret` method to its `cfg(test)` / `test-support` gate.
Renaming the package, feature or gate therefore requires updating the guard and
its tests deliberately. This is a conservative manifest policy, not a substitute
for Cargo's graph resolution. Per the maintainer's WI#662 note 16224, the five
test-fixture cleanup sites are outside this change's scope.

## Required runners

Create unprotected, unprivileged runners with these tags:

| Tag | Required capacity | Access |
|---|---|---|
| `lint` | Isolated Docker/Kubernetes executor; 2-4 CPUs, 4-8 GB RAM | Public package mirrors only; no protected variables or Docker socket |
| `rust-x86_64` | Isolated Docker/Kubernetes executor; 6 CPUs numbered `0-5`, 16 GB RAM, 40 GiB free disk | Public Cargo/Git/package mirrors only; no protected variables or Docker socket |
| `container-build` | Isolated Docker/Kubernetes executor with rootless BuildKit user-namespace support | Protected registry credentials only; no Docker socket, privileged mode, or production network |

Override `CI_LINT_RUNNER_TAG` or `CI_RUST_RUNNER_TAG` at project level if local
runner tags differ. Do not map either variable to protected or privileged
runners. Keep `container-build` protected; unlike validation runners, it can
write only to this project's container registry.

Pinned images:

- Rust 1.96.1 Bookworm OCI index (primary and MSRV jobs):
  `sha256:a339861ae23e9abb272cea45dfafde21760d2ce6577a70f8a926153677902663`
- Rust 1.96.1 Trixie OCI index (`rust-test-postgres-integration` only, for
  OpenSSL >= 3.5 with the PostgreSQL 18 TLS KEX proof; WI#1083):
  `sha256:1f0dbad1df66647807e6952d1db85d0b2bda7606cb2139d82517e4f009967376`
- Python 3.12 slim Bookworm OCI index:
  `sha256:d50fb7611f86d04a3b0471b46d7557818d88983fc3136726336b2a4c657aa30b`
- Gitleaks 8.30.1 OCI index:
  `sha256:c00b6bd0aeb3071cbcb79009cb16a60dd9e0a7c60e2be9ab65d25e6bc8abbb7f`
- cargo-deny 0.20.2 x86-64 musl archive:
  `sha256:9f12ed4c49936e09b48bf862b595cde2fe64fcbd9d74dfacac6131ca824c8d5f`
- BuildKit 0.34.1 rootless OCI index:
  `sha256:f68752a5a94acfcdad2d07867b7075601a421638e17fc5f28efc1c814d0c4f89`
- Trivy 0.76.1 OCI index:
  `sha256:790fd66d1697395d8693d1acaa1ea702406a20f109b6fc7bac8db623eca6c06c`
- pgvector PostgreSQL 16.16 / pgvector 0.8.7 OCI index:
  `sha256:484e838076e04939d27d3e176e91c86eea96236126023be8d3059761122e579f`

`ci-config` enforces Rust 1.96.1 across `ic/Cargo.toml` `rust-version`,
`ic/rust-toolchain.toml`, and both primary/MSRV image tags. It also requires
both Rust jobs to use same digest-pinned image and keeps README digest in sync.
Job images are declared through the `CI_LINT_IMAGE`, `CI_RUST_IMAGE`,
`CI_GITLEAKS_IMAGE`, `CI_BUN_IMAGE`, `CI_NODE_IMAGE`, and
`CI_PG_TLS_KEX_IMAGE` variables in `defaults.yml`; `ci-config` expands those
variables before checking pins, so overrides must stay digest-pinned too.
`CI_DEBIAN_SNAPSHOT` (same file) must equal every worker Dockerfile's valued
`ARG DEBIAN_SNAPSHOT`. `validate_worker_snapshots` rejects missing or divergent
pins and any snapshot before `20261024T011300Z`, which includes Debian's
CVE-2026-111497 Brotli fixes (WI#514). The `worker-kimi-ts` lane installs its
python3 prerequisite from that archive instead of the live deb.debian.org mirror.
The Node `22.23.4` and Bun `1.4.4` base images also contain the decoder fix;
Trivy's OS-package scan does not certify their statically bundled libraries.
Worker rebuilds and protected scans remain necessary before promotion.

### Rustup component downloads and runner DNS

The pinned Rust image uses Rustup's **minimal** profile. Its `rustfmt` and
`cargo-clippy` commands are Rustup proxies, which exist even when those components
are absent. `bootstrap-rust.sh` calls `ensure-rust-components.sh` to execute each
component's `--version` through the pinned toolchain, install missing components,
and verify them before any Cargo job enters `ic/`. Otherwise the components in
`ic/rust-toolchain.toml` trigger an implicit download during the Cargo command.

Component installation gets three attempts with 5s/10s backoff for temporary
network failures; an unusable component still fails the job. This does not retry
compilation or make any required check optional. Preinstalled components need no
download. Runners need working DNS and HTTPS access to `static.rust-lang.org` for
missing components and explicit WASM target installs.

Pipeline #4708's required `rust-check-libsql` job #86164 failed on the `laptop`
runner while resolving that host, before any compilation. A persistent failure
needs runner DNS/egress repair and a retry of the failed check **and** its skipped
`rust-test-libsql` dependent; a green retry of the check alone is insufficient.

## Docker Hub pull rate limits

Symptom — a job fails before any test runs, with a log like:

```
ERROR: Job failed: failed to pull image "docker.io/library/python:3.12-slim-bookworm@sha256:..."
  with specified policies [always]: Error response from daemon: toomanyrequests:
  You have reached your unauthenticated pull rate limit.
```

This is a **runner/infrastructure failure, not a test defect**. Docker Hub
caps anonymous pulls at 100 per 6 hours per public egress IPv4. Our runners
pull without Docker Hub credentials, so every container on the runner host
(and anything else behind the same NAT IP) shares that quota. Once it is
exhausted, the Docker executor cannot fetch the job image and GitLab Runner
(`manager.go` in its source) aborts the job before the checkout or any
script executes. Because jobs share base images, the failures cluster: the
lint/validate jobs (`ci-config`, `shell-syntax`, `python-syntax`,
`registry-json`, `version-policy`, `panic-policy`, `release-version`) all
use the `.lint-job` Python image, and the Rust jobs (`rust-check-*`,
`wasm-channel-test-artifacts`, `rust-test-*`, `cargo-deny`) all use the
`.rust-job` image — one exhausted quota takes down both groups at once.

Immediate action: retrying inside the 6-hour window does not help (the
built-in `runner_system_failure` retry already fired and failed the same
way). Wait for the quota window to reset, then retry the pipeline.

Permanent mitigations, in order of preference:

1. **Authenticate runner pulls to Docker Hub.** A free Docker Hub account
   gets its own per-account quota instead of the shared per-IP anonymous
   one. Add `DOCKER_AUTH_CONFIG` to the runner host's `config.toml`
   (`environment = ["DOCKER_AUTH_CONFIG=..."]` under `[[runners]]`), never
   as a CI variable — credentials stay on the runner host per the
   secret-handling rules above.
2. **Mirror the pinned images into the project container registry** and
   override the image variables. The registry from
   `docs/ops/GITLAB_CONTAINER_REGISTRY.md` is already live. From any host
   with podman/docker and a `read_registry`+`write_registry` PAT, for each
   of the three pinned images:

   ```bash
   podman pull  docker.io/library/python:3.12-slim-bookworm@sha256:d50fb7611f86d04a3b0471b46d7557818d88983fc3136726336b2a4c657aa30b
   podman tag   docker.io/library/python:3.12-slim-bookworm@sha256:d50fb7611f86d04a3b0471b46d7557818d88983fc3136726336b2a4c657aa30b \
                registry.git.lunarwing.org/lunarwing/lunarwing2/ci/python:3.12-slim-bookworm
   podman push  registry.git.lunarwing.org/lunarwing/lunarwing2/ci/python:3.12-slim-bookworm
   ```

   Digests are content-addressed, so the mirrored copy keeps the same
   `@sha256` pin. Then set project/group CI variables (unprotected,
   unmasked — image names are not secrets), e.g.
   `CI_LINT_IMAGE=registry.git.lunarwing.org/lunarwing/lunarwing2/ci/python:3.12-slim-bookworm@sha256:d50fb7611f86d04a3b0471b46d7557818d88983fc3136726336b2a4c657aa30b`
   and likewise for `CI_RUST_IMAGE` / `CI_GITLEAKS_IMAGE` / `CI_BUN_IMAGE`. Runners
   authenticate to the GitLab registry automatically with the job token, so
   pulls stop counting against Docker Hub entirely. When bumping an image,
   update the pinned default in `defaults.yml` and re-mirror.
3. **GitLab Dependency Proxy** (requires an admin to enable it instance-
   wide): prefix image names with
   `${CI_DEPENDENCY_PROXY_GROUP_IMAGE_PREFIX}` instead of option 2's manual
   mirror. Equivalent effect; not currently enabled on this instance.

If runner image allowlists are enabled (see above), add the mirrored
registry paths to the allowlist when adopting option 2.

## Rust runner memory budget (OOM / signal 9)

Symptom — a Rust check/clippy/test job fails with no compiler diagnostic at
all, only:

```
sccache: Compile terminated by signal 9
error: could not compile `lunarwing` (lib test)
  ... process didn't exit successfully: .../rustc ... (exit status: 2)
```

This is the **kernel OOM killer**, not a code defect: rustc compiling the
`lunarwing` lib alone approaches the 16 GB runner ceiling, and two of those
compiles on one host exceed it. Evidence: pipelines #3654 (`rust-clippy-all`),
#3702 (`rust-check-postgres`), #3707 (`rust-check-postgres` +
`rust-check-libsql`), and #3742 (`rust-test-lib`) all died this way while an
overlapping pipeline's identical compile ran on the same runner host — job
traces show the same
system ID (`lunarwing-rust-docker`, `r_dLo2MDLTpMm2`) serving build slots
`concurrent-0`, `concurrent-1`, and `concurrent-3` simultaneously, i.e. the
documented `limit = 1` runner contract had drifted at the host.

Concurrency is now enforced by runner eligibility and host-side limits. The
operator confirmed that the fleet's runner configuration limits which jobs
memory-constrained machines accept. The temporary project-wide compile lock
has been removed so independent runners can work concurrently, including across
pipelines. This applies to the Rust checks, tests, Clippy, MSRV, and cavepony.

On a 16 GB host, keep one heavy compile at a time (`limit = 1` for a dedicated
Rust runner); larger hosts may use their configured capacity. Account for all
runner registrations sharing a host when setting limits. If OOMs recur, inspect
that host's eligible jobs and aggregate concurrency before retrying the job.

## container-build runner disk (ENOSPC)

Symptom — `worker-*-candidate` fails inside BuildKit with:

```
error: failed to write /build/pebble/target/release/deps/...: No space left on device (os error 28)
```

and every downstream `worker-*-scan` then fails within seconds with the
explicit `worker-image.env is missing — the candidate job for this worker
failed or did not publish an image` guard (added after pipeline #3684, where
the raw error was a bare `can't open './worker-image.env'`).

This is runner-host disk exhaustion on the `container-build` tag. Recovery:
free space on that host (prune dangling images/build cache), then re-run the
candidate job — the scan can only succeed after a candidate publishes
`worker-image.env`.

## worker candidate push 429 (registry auth rate limit)

Symptom — a `worker-*-candidate` fails at the very last BuildKit step with:

```
ERROR: failed to push registry.git.lunarwing.org/...: failed to authorize:
failed to fetch oauth token: unexpected status from POST request to
https://git.lunarwing.org/jwt/auth: 429 Too Many Requests: Retry later
```

and every downstream `worker-*-scan` then fails on the missing
`worker-image.env` guard (pipeline #5984 lost the opencode, opencode2 and
kimi candidates plus their scans to one burst while all four candidates
pushed at once; every job went green on retry).

This is GitLab rate-limiting the registry auth realm when several candidates
fetch push tokens concurrently. Since 2026-10-18
`.gitlab/scripts/build-worker-image.sh` wraps both image pushes (candidate
and clean rebuild) in a bounded retry — up to 8 attempts with exponential
backoff from a 45 s base (45/90/180/360/720/1440/2880s; the eighth attempt
is final, so the curve ends at its last rung — there is no separate cap)
plus job-id-based jitter (`CI_JOB_ID % 30`) to desynchronize concurrent
worker pushes — that fires only on transient signatures
(`failed to fetch oauth token` / `429 Too Many Requests`, or an
`unexpected status from PUT request` / `PATCH request` to the configured
registry with status 499, 502, 503 or 504). Registry 401, 403 and 404
refusals and genuine build failures still exit on the first attempt. On the
candidate leg the build is deterministic and the retry reuses the layer cache, so only the
push is re-executed — but the clean-rebuild leg is deliberately the
uncached `--no-cache` build, so a sustained 429 on its push re-runs the
full rebuild on every attempt (the WI#467 residual: with eight attempts
that is up to eight full no-cache builds).
The publication jobs keep their pinned `retry: 0` (no blind whole-job
re-run); the retry contract is pinned by hermetic stubbed tests in
`.gitlab/tests/test_worker_build_args.py`. The window covers 5715 s
(~95 minutes) of sleeping, inside the candidate job's 8 h timeout: pipeline
6252's sustained 19-minute burst outlasted the previous
6-attempt/~15-minute shape, so opencode and pebble burned every attempt
there. If a candidate still fails after all eight attempts, wait a few
minutes and re-run the job manually — the scan follows once a candidate
publishes `worker-image.env`.

The opencode2 tar/config verifier reads a pull token, manifest and image
config from the same auth realm. Its shared JSON fetch path retries HTTP 429,
500, 502, 503 and 504 three times with 15/30/60-second backoff, then fails;
permanent HTTP errors and invalid JSON are not retried. After final
exhaustion, re-run `worker-opencode2-exposure-verify` once the realm recovers
rather than bypassing the check.

## worker-kimi digest mismatch (directory mtime flake)

Symptom — `worker-kimi-candidate` fails with:

```
clean rebuild digest mismatch: sha256:... != sha256:...
```

and the layer-level diagnosis shows a single differing layer (the npm CLI
install layer), e.g. pipelines 5158, 5263, 5390, 5481, 5734. Retrying the job
usually goes green, which masks the defect.

Root cause: the CLI install `RUN` does not deterministically modify the
`/usr/local` directory itself, so `rewrite-timestamp=true` records either the
base image mtime (untouched run) or the clamped `SOURCE_DATE_EPOCH` (touched
run) for that one tar entry. All file contents are identical — only the
directory mtime races. Since 2026-10-15 the Dockerfile pins the directory
mtime explicitly (`touch -d "@${SOURCE_DATE_EPOCH}" /usr/local` at the end of
the `RUN`), so both builds record the same value.

If a new single-layer mismatch appears, fetch the two blobs named by the
diagnosis from the registry and diff their contents/metadata the same way
before assuming real nondeterminism; directory mtimes of install prefixes are
the prime suspect, and the fix is the same normalization in the offending
`RUN`.

## worker candidate apt fetches (snapshot.debian.org flake)

Symptom — a `worker-*-candidate` fails inside BuildKit with:

```
#8 ERROR: process "/bin/sh -c ... apt-get ... install -y --no-install-recommends
  python3 make g++ ca-certificates; ..." did not complete successfully: exit code: 100
```

and the trace shows `Get:`/`Err:` lines against `snapshot.debian.org` that
stop partway (pipeline 4140 lost `worker-kimi-candidate` to one such fetch;
the downstream scan then failed on the missing-`worker-image.env` guard. Not
this class: pipeline 4149's three candidate attempts all failed the same
builder-stage `npm test` deterministically — a test failure at that commit,
not a dropped fetch).

Root cause: the worker images install every Debian package from the pinned
`snapshot.debian.org` archive — the same best-effort, throttled service the
`worker-kimi-ts` lane provisions from. The Dockerfile `apt-get` calls
originally carried no retry options, so a single dropped fetch failed a
multi-hour candidate; the later `Acquire::Retries=5` mitigation made transient
recovery better but matched CVE-2026-109518's required non-zero retry
condition. WI#561 moved every source to HTTPS. The old base client uses
`Acquire::Retries=0` only for its update and apt-only bootstrap install; once
the fixed-version floor passes, the fixed client installs all remaining
packages with `Acquire::Retries=3`, including the toolchain layer. Every call
sets `Acquire::https::Timeout=60`, and every update uses `--error-on=any`.
The bounded outer ladders remain: `timeout -k 30 240` bounds each update and
`timeout -k 30 600` bounds each install (the `WITH_TOOLCHAINS` install gets
1800 s — its package set is far larger), so a hung apt run exits 124 — or is
KILLed 30 s after it ignores TERM — instead of waiting for the runner to kill
the job. The image-build wrapper gives classified HTTP or HTTPS snapshot
failures and these timeouts a separate three-attempt ladder with
120/300-second delays plus job-id-based jitter. A 137 or 124 kill is in this
class only when the quoted process command itself names the snapshot host
(BuildKit escapes the command's inner double quotes as `\"`, and the matcher
handles them); an unrelated compile-step 137 is not retried (WI#559).
Package-resolution and other genuine build failures still exit on the first
attempt. Publication jobs keep `retry: 0`. A full snapshot outage still fails
after the third attempt or the applicable time limit until the service
recovers (retry the job). Direct mt-admin builds have no outer ladder: the
small bootstrap fails fast, while the fixed client retries subsequent transient
package fetches three times; rerun the build if the archive remains unavailable.

## worker scan transient kills (exit 137)

Symptom — a `worker-*-scan` fails with `ERROR: Job failed: exit code 137`
(SIGKILL) after the CRITICAL gate already passed, with
`worker-sbom.cdx.json: no matching files` in the artifact upload (pipeline
5263's `worker-opencode-scan` was killed mid SBOM call by the runner host;
`worker-vulnerabilities.json` had finished uploading, the
`gl-container-scanning-report.json` upload was terminated by the kill).

Root cause: runner-host memory pressure killing the trivy container — the
same OOM class as the Rust runner section above, arriving through the scan
job. Since 2026-10-19 the `.worker-scan` template auto-retries once
(`retry: {max: 1, when: [always]}`): the scan is read-only (it publishes
nothing) and re-verifies the same immutable candidate digest, so one
automatic re-run cannot promote anything a fresh manual run could not, and a
real CRITICAL finding fails every attempt the same way. The retry policy is
pinned by value in `validate_config.py` (`WORKER_SCAN_PINNED_VALUES`); the
candidate and promotion jobs keep their pinned `retry: 0`. If a scan fails
all attempts with exit 137, treat it as host memory pressure: check that
host's concurrent builds before retrying manually.

## Required jobs

- CI composition, shell syntax, shellcheck, Python syntax, registry JSON, version
  policy, changed-line panic policy, rustfmt, and locked Cargo metadata.
- Protected release-tag syntax, release-note codename, and four-part to
  three-part Cargo version mapping. The mapping covers all eleven shipped
  packages (daemon, five workspace crates, XMPP bridge, four WASM channels);
  a manifest may declare `patches_ahead` in `verify_release_version.py` when
  it is deliberately bumped mid-cycle — multica runs one patch ahead per
  WI#1015 — and any other skew fails the job.
- `worker-opencode-ts`: the five OpenCode worker Bun self-tests (including
  bridge-to-executor control-channel regressions) and strict `tsc --noEmit`.
  Runs on every MR/branch push and protected release tag to catch cross-file
  protocol drift; it intentionally has no path-only `changes:` filter.
  Dependencies use `bun install --frozen-lockfile`; this MR validation job
  publishes no shared cache, preserving the protected-cache-writer policy.
  Override `CI_BUN_IMAGE` with a mirror of the pinned digest to avoid
  Docker Hub quotas. Worker image rebuilds remain a separate protected gate.
  `validate_config.py` pins this lane's script line-for-line (MR !1644
  review HN-5), so any script edit must update the validator's
  `WORKER_TS_LANE_SCRIPTS` tuple in the same commit.
- `worker-kimi-ts`: the kimi worker Node/TS suites (bridge, executor, tool
  proxy relay, MCP shim, runtime, entrypoint/hook policy) via the
  kimicode4lunarwing Dockerfile builder stage's `npm ci --ignore-scripts` +
  `npx tsc` + `npm test` sequence. The lane first installs the builder
  stage's python3 apt prerequisite — the bare `CI_NODE_IMAGE` node image
  lacks python3 and the entrypoint config tests bash-run `entrypoint.sh`,
  whose config section embeds python3 heredocs — from the pinned
  `CI_DEBIAN_SNAPSHOT` archive (tied to the Dockerfile `ARG DEBIAN_SNAPSHOT`
  by `validate_config.py`), not the live deb.debian.org mirror. WI#561 moved
  the source to HTTPS. The helper installs `apt` alone with the old client and
  `Acquire::Retries=0`, requires APT `2.6.2` or newer, then installs
  `ca-certificates` and `python3` with the fixed client and `Acquire::Retries=3`.
  Before APT starts, the lane creates `/etc/ssl/certs` and Node writes its
  built-in `tls.rootCertificates` to the system bundle because the slim image
  may not ship one. Every call sets `Acquire::https::Timeout=60`, every update
  uses `--error-on=any`, and CA installation is followed by
  `update-ca-certificates`. `ci-apt-with-retry.sh` bounds the update at 240
  seconds and both installs together at 600 seconds
  (`timeout -k 30`, so a stalled apt is KILLed 30 s after it ignores TERM)
  and gives classified HTTP or HTTPS snapshot failures and timeout exit 124
  three attempts with 120/300-second delays plus job-id-based jitter
  (pipeline 7193, job 157425). The conservative timeout-plus-backoff total is
  2998 seconds, below the 1 h runner cap. Permanent package failures still
  exit on the first attempt; a full snapshot outage fails after the third
  attempt or the applicable time limit until the service recovers (retry the
  job).
  Runs on every MR/branch
  push and protected release tag on the digest-pinned `CI_NODE_IMAGE`, which
  `validate_config.py` ties to the node FROM digest(s) in
  `kimicode4lunarwing/Dockerfile` (fail-closed, like the bun tie). The tie
  follows the FROM repository's last path segment, so `docker.io/node`, a
  mirror path and the bare `node` spelling are all cross-checked while a
  `nodejs`-style name still fails closed (MR !1669 review IK-1). The tie is
  line-based: a FROM split by a line continuation, or a `FROM ${VAR}` whose
  `ARG` default drifted, is untied — the same textual-limit class the apt
  source rules record below (MR !1691 run-137 review IX-6). The
  real-CLI contract lane (`kimi_cli_contract_test`) self-skips here — the
  image carries no kimi binary — so the protected candidate image build
  remains the only place that contract is asserted against the real CLI.
  Like the opencode lane, the script is pinned line-for-line by
  `validate_config.py` (`WORKER_TS_LANE_SCRIPTS`, MR !1644 review HN-5):
  any script edit must update the tuple in the same commit.
  The pinned worker TS lanes also have an allowlist of job keywords after
  `extends` resolution (`WORKER_TS_LANE_KEYS`, MR !1647 review HP-1) and
  require exactly `tags: ["$CI_LINT_RUNNER_TAG"]`. Job-level `variables`,
  `parallel` matrices and `hooks` are refused, including inherited entries:
  they can bypass the pinned script without editing a command. Adding any
  other keyword (including `timeout`, `retry`, `inherit` or `after_script`)
  requires reviewing and updating the allowlist in the same commit.
  The same bypasses are refused when they arrive outside the job block
  (MR !1647 review HP-2, MR !1658 review IA-1..IA-7): the validator merges
  the CI files the way GitLab does — includes in order, the root file last
  with a deep merge — so a root-file entry for a lane (or a root-file
  `CI_NODE_IMAGE`/`CI_BUN_IMAGE` variable override, in string or
  `value:`/`description:` hash form, which likewise fails the digest pins)
  cannot replace the checked definition unseen; the workflow is read from
  the same merged view; an inherited `default.before_script`,
  `default.hooks` or deprecated top-level `before_script` is refused; every
  top-level variable must be in `GLOBAL_VARIABLE_ALLOWLIST` (a name denylist
  cannot enumerate the environment routes — `NODE_OPTIONS`, `npm_config_*`,
  `BUN_OPTIONS`, `PATH` — so adding a global variable means editing the
  allowlist in the same commit); `workflow:rules` and lane `rules` must not
  set `variables`; and root include entries must be plain `local:` files
  that do not themselves `include` anything, because nested or conditional
  includes are merged by GitLab but invisible here. `extends` chains resolve
  up to a depth budget of 11; a longer chain or a cycle fails closed instead
  of being certified from the keys visible at truncation. The runner tag
  variables' values are pinned too (`EXPECTED_RUNNER_TAGS`, MR !1658 review
  IA-9): an override of `CI_LINT_RUNNER_TAG`/`CI_RUST_RUNNER_TAG` reroutes
  the pinned jobs to another runner with the `tags:` lists untouched, so a
  deliberate runner change edits `defaults.yml` and the validator table in
  the same commit — and no job may name a runner tag variable in a job-level
  or rule-level `variables:` block either, since that overrides the pinned
  value for just that job (MR !1665 review IF-2). The release audit's
  advisory gates (`cargo-deny`, `satellite-advisory-sweep`,
  `lockfile-only-advisory-guard`, `default-graph-advisory-guard`) must not
  be `allow_failure` at any level: each gate must exist, carry exactly
  `.full-validation-context`'s rules (whose entries may carry only `if`,
  plus the final `when: never`), set no job-level `when`, and run on exactly
  the pinned runner tag — a rule-level `allow_failure`, a replaced rules
  list, a deleted gate, or a retag all fail the same way (MR !1665 review
  IF-1). Each gate's extends-resolved `script` and `before_script` are
  pinned exactly too, and only a fixed key set (`after_script`,
  `before_script`, `cache`, `image`, `needs`, `rules`, `script`, `stage`,
  `tags`) may survive extends resolution — a gate that never runs its
  checker (`exit 0` in the script or the job's or `.rust-job`'s
  `before_script`, `|| true` on the wrapper, an echoed wrapper name) is as
  optional as an `allow_failure` one, and job-level `variables`, `hooks`,
  `inherit`, `parallel` or `timeout` can hollow it out just as well, so a
  deliberate gate or `.rust-job` bootstrap change updates the pinned tuples
  in the same commit (MR !1680 review IP-1). The allowed inputs are also
  pinned by `ADVISORY_GATE_PINNED_VALUES`: the `$CI_RUST_IMAGE` image, the
  exact pull-only Rust caches, and only `cargo-metadata` with
  `artifacts: false` — blocking both checkout-overwriting artifacts and
  higher-precedence dotenv variables from upstream jobs (MR !1688, IU-1).
  `secret-history` has a separate blocking full-history contract; it is not an
  advisory gate. Three limits of the YAML validator
  remain, by design: it cannot see repo files the pinned scripts still
  honour — a project `.npmrc`, a `bunfig.toml` `preload`, or the
  `package.json` `test` script in the worker script directories stay trust
  surface reviewed in the diff, not pinned here (MR !1658 review IA-9);
  project-, group- or pipeline-level overrides of the `CI_*` variables
  themselves are allowed (the `defaults.yml` comment documents mirroring
  the pinned images to the project registry for Docker Hub quota) and
  invisible to a static tie (MR !1644 review HN-7); and a `sed`-style
  rewrite of the stamp inside `/etc/apt/sources.list` that never names
  `DEBIAN_SNAPSHOT` — or a source URL built from variables — is invisible
  to any line-based rule (MR !1665 review IF-4, MR !1680 review IP-2); the
  structural backstop would be an in-image assertion after the apt step,
  which runs only at the protected image build. What the tie does cover is every in-repo build entrypoint: a
  `DEBIAN_SNAPSHOT` build-arg or env reference in `build-worker-image.sh`,
  mt-admin's `05-tenant-build.sh`, `tests/docker-compose.test.yml`, or
  `kimicode4lunarwing/docker-compose.yml` is refused, and every
  `DEBIAN_SNAPSHOT` mention in `kimicode4lunarwing/Dockerfile` must be a
  plain `ARG` declaration or a `${DEBIAN_SNAPSHOT}` snapshot URL, with every
  apt source URI on every line — `deb`/`deb-src` with or without a
  bracketed options list under any apt URL scheme (`http(s)`,
  `mirror+http`, `tor+https`, `file:`), and every URI of a deb822 `URIs:`
  field — matched case-insensitively (printf-escaped separators included)
  and pointing at snapshot.debian.org, so one line carrying a snapshot
  source beside a live mirror fails too (MR !1644
  review HN-6, broadened by MR !1665 review IF-3 and MR !1680 review IP-2).
  YAML the validator cannot parse at all (e.g. a `!reference` tag, which
  `yaml.safe_load` rejects) fails closed with a clean one-line error naming
  the file, not a traceback (MR !1647 review HP-5).
- `worker-opencode2-ts`: the opencode2 worker's dependency-free Bun suites
  (`path_expand_test.ts`, `task_prompt_test.ts`, `opencode_result_test.ts`).
  The executor suite needs the image's built `@opencode/client` and stays
  gated at the (protected) worker image build. Runs on the same digest-pinned
  `CI_BUN_IMAGE` as the v1 lane on every MR/branch push and protected release
  tag, and is pinned by the same `WORKER_TS_LANE_SCRIPTS` machinery (WI#375
  DR-3), so a script edit must update the tuple in the same commit. The
  `CI_BUN_IMAGE` tie cross-checks both `opencode4lunarwing/Dockerfile` and
  `opencode2.4lunarwing/Dockerfile` (MR !1669 review IK-2), so a drifted bun
  digest in either worker image fails `ci-config`.
- `tui-ts`: Wingtip, the multimodal terminal client in `tui/` (Bun + OpenTUI 0.8.1;
  TUI design 11.3.6, milestone M1a): `cd tui`, `bun install
  --frozen-lockfile`, `./node_modules/.bin/tsc --noEmit` (strict, over the
  whole `src/` and `test/` tree) and `bun test` (unit, integration and
  OpenTUI `testRender` UI suites). Runs on the same digest-pinned
  `CI_BUN_IMAGE` and lint runner as the worker Bun lanes on every MR/branch
  push and protected release tag, with no path-only `changes:` filter, and
  is pinned by the same `WORKER_TS_LANE_SCRIPTS` machinery, so a script edit
  must update the tuple in the same commit. The suites are hermetic: mock
  servers listen only on `127.0.0.1:0`, temp directories come from
  `mkdtemp`, clocks are injected, and child processes are fakes; the
  `tui/bunfig.toml` test preload (`tui/test/setup.ts`) refuses the real
  recorders, clipboard, screenshot, notifier, opener and Hex binaries and
  any non-loopback fetch. The lane therefore needs no service, device or
  secret. That preload is repo trust surface like the worker lanes'
  `bunfig.toml` and `package.json` (reviewed in the diff, not pinned). The
  developer host runs Bun 1.3.14 (`engines: >=1.3.14`) and the lane runs the
  image's 1.4.4; both must pass.
- `worker-pebble-rust`: the pebble worker's Rust suite via
  `bash .gitlab/scripts/cargo-ci.sh test -j2 --locked --manifest-path
  ../pebble4lunarwing/Cargo.toml`, resolving under ic's vendored context on
  every MR/branch push and protected release tag (previously gated only at
  the protected image build; WI#375 DR-3). The lane extends `.rust-job` for
  the toolchain bootstrap and pull-only cache; `validate_pebble_rust_lane`
  pins the extends, the resolved `$CI_RUST_IMAGE` image and
  `$CI_RUST_RUNNER_TAG` tag, the merge_request_event rule, and the exact
  script, and refuses job-level `variables`/`hooks`/`parallel`/
  `before_script`/`after_script`/`image`/`tags` overrides of the audited
  template. The same holds at the template level (MR !1669 review IK-8): the
  extends-resolved job may carry only the audited `.rust-job` keys, and its
  inherited `before_script` must equal the pinned bootstrap line for line —
  a template `variables`/`hooks`/`inherit`/`parallel` entry or an `exit 0`
  appended to the shared bootstrap would otherwise hollow the lane out. The
  image value is pinned whole (MR !1691 review IX-1): an inherited
  `.rust-job` image `entrypoint` (or any other image key) fails the lane,
  not just a changed image name. Every worker lane must also declare
  `needs: []` exactly (MR !1691 review IX-2): without it a later-stage lane
  receives every earlier-stage job's artifacts and dotenv variables, which
  outrank the allowlisted YAML variables (`NODE_OPTIONS`/`BUN_OPTIONS`/
  `CARGO_TARGET_<triple>_RUNNER` would turn the pinned tests into no-ops).
  Any
  script edit must update `PEBBLE_RUST_LANE_SCRIPT` (and a deliberate
  bootstrap change `PEBBLE_RUST_LANE_BEFORE_SCRIPT`) in the same commit.
- `rust-xmpp-bridge`: the XMPP bridge and its contract crate, which sit
  outside the `ic` workspace (both listed in `ic/Cargo.toml`'s
  `[workspace] exclude`, each with its own `Cargo.lock`), so no workspace
  job ever compiled, tested or linted them (WI#864; WI#854's !2707 changed
  335 lines of bridge Rust with a green pipeline that built none of it).
  Runs `cargo-ci.sh test -j2 --locked` and `cargo-ci.sh clippy -j2
  --locked --all-targets -- -D warnings` for `bridges/xmpp-bridge` and,
  in its own invocation (the contract crate has dev-dependencies and is
  not a workspace member, so `-p` cannot test it from the bridge
  workspace), `openclaw-ports/xmpp/bridge`. Both run from `ic/`, so
  `ic/.cargo/config.toml`'s `vendor/` source replacement applies and the
  lane needs no crates.io access. Pinned by
  `validate_xmpp_bridge_rust_lane` (through the shared
  `validate_pinned_rust_lane` the pebble lane also uses): the extends, the
  resolved `$CI_RUST_IMAGE` image and `$CI_RUST_RUNNER_TAG` tag, the exact
  script (`XMPP_BRIDGE_RUST_LANE_SCRIPT`), and the exact MR/branch/tag
  rules (`XMPP_BRIDGE_RUST_LANE_RULES`), so replacing the rules with
  `when: never` or dropping a command fails `ci-config`. The lane declares
  `needs: []` like the pebble lane, so no earlier-stage artifacts or
  dotenv variables reach the pinned script. Any script edit must update
  `XMPP_BRIDGE_RUST_LANE_SCRIPT` in the same commit.
- Default and all-feature `cargo check` jobs plus `--tests` compilation for
  PostgreSQL-only and libSQL-only feature shapes.
- Workspace library tests, hermetic libSQL tests, and a non-skipping PostgreSQL
  workspace integration target against disposable pgvector/PostgreSQL 16.
- WI#935: `rust-test-libsql-integration` explicitly runs the ten targets that
  require `libsql,integration` and `html_to_markdown`. It uses `-j1`, no debug
  info, and serial test execution, in a separate job from `rust-test-libsql`.
  `engine_v2_irc_wasm` and `engine_v2_wasm_tool` require the component files
  supplied by `wasm-channel-test-artifacts` (DarkIRC, WeeChat, and test echo).
  `rust-test-wasm-channels` runs the DarkIRC, WeeChat, XMPP, and Multica unit
  suites natively. Both jobs are required on MRs into the release branch;
  no WI#935 suites are deliberately omitted.
- WI#1074: `rust-test-kex-policy` runs the on-the-wire KEX proofs,
  `tls_kex_policy`, `tls_kex_reqwest` and `ssh_kex_policy`. They were
  implemented but in no job's `--test` list, so a regression in the outbound
  KEX offer, in `classify_tls_kex`, or in the negotiated-algorithm recording
  passed every pipeline. `tls_kex_policy` and `tls_kex_reqwest` mint a
  throwaway CA with the image's `openssl` and need no server (`tls_kex_reqwest`
  drives the real reqwest client, so the `TlsInfo` accessors are covered).
  `ssh_kex_policy` spawns a real `sshd` and self-skips without one, so the
  lane installs the server through
  `.gitlab/scripts/install-ssh-kex-test-server.sh` rather than accept a
  vacuous green: the plain Rust image has no `sshd`, bookworm's OpenSSH 9.2
  predates `mlkem768x25519-sha256` (backports has 10.0), root's shadow field
  is `*` (sshd refuses a locked account, pubkey included), and `$USER` is
  unset (the suite would fall back to the shellless `nobody`). The three
  targets and the bootstrap are pinned in `validate_test_shapes`.
- Explicit onboarding, web, Kawarimi, and DarkIRC Python suites with zero skips.
- Fixture-only shell harnesses for mt-admin rendering, build policy, and health.
- `python-unit`, `shell-harnesses`, and `cavepony-wasm` (cavepony version assert
  + `wit_compat` test) are all required jobs; failures block merge.
- `wasm-tools-check` is likewise blocking (no `allow_failure`): a production
  tool that fails to build for `wasm32-wasip2`, fails its unit tests, or trips
  clippy fails the merge request.
- `ci-config` cheaply checks Cavepony's registry, capabilities, Cargo package,
  local lockfile entry, and CI version expectation together. The WASM build
  uses `--locked`; its runtime compatibility job still requires a fresh
  artifact and the existing 10-million-fuel budget.
  The host capabilities-schema test derives Cavepony's expected version from
  its Cargo manifest, so valid tool releases do not leave a stale version
  literal in `rust-test-lib`; WIT and no-host-capability assertions remain.
  Agreement alone does not satisfy `version-policy`: any change under a
  tool's source directory, including metadata or lockfile corrections, also
  needs a registry version newer than `CI_MERGE_REQUEST_DIFF_BASE_SHA`.
  Run `.gitlab/scripts/version-policy.sh` with the actual MR base before push.
- Blocking ratchets: `rust-clippy-all` (all-features, `-D warnings`) and
  `architecture-boundaries` (changed-line hard violations only; printed
  full-tree debt counts stay informational). Both run in the full-validation
  context since goals 2.1.1.0 item 23.
- The changed-line panic policy (`panic-policy` job) checks `ic/src` and
  `ic/crates` only; test bodies are excluded via the `#[test]`-attribute and
  `mod tests` walk in `ic/scripts/check_no_panics.py`, and cargo-fuzz targets
  under `fuzz/fuzz_targets/` are skipped outright as test-only harness code.
  For external modules, the checker follows ordinary `name.rs` and `name/mod.rs`
  declarations from `src/lib.rs` and `src/main.rs`. A literal `#[cfg(test)]`
  on a declaration (e.g. `pub mod testing;` in `ic/src/lib.rs`) covers its
  unambiguous subtree. A simple `cfg(all(test, …))` also proves test-only
  use; `not(test)` and `any(test, …)` do not. A leading inner `#![cfg(test)]`
  covers the file itself. Conflicting declarations, unresolved chains and
  possible `#[path]` or `include!` aliases in the same `src/` keep checking
  active. Alias checks use basenames, so can over-report. This is a
  conservative source check, not macro expansion or a compiler module graph.
- `standalone-deliverables` verifies locked Cargo metadata for every unit
  selected for that job in `.gitlab/deliverables.json`. Every non-vendor
  lockfile must be classified: Cargo roots belong in `deliverables`, while
  lock-only worker overrides belong in `build_inputs` (no invented sibling
  Cargo.toml). Build inputs must name a production consumer, the Dockerfile
  that copies them, and both `ci-config` and worker-candidate coverage;
  unclassified locks still fail validation. Pebble's patched upstream lock is
  one such input. `ci-config` checks its reviewed SHA256 default and runs
  `.gitlab/tests` regressions for the inventory and full package-record guard.
- `standalone-sidecars-check` (WI#980) tests and lints the production OCR and
  voice sidecars selected through `deliverables.json`, using `cargo test -j2
  --locked` and `cargo clippy -j2 --locked --all-targets -- -D warnings`. It
  installs the native build dependencies from both Dockerfiles, verifies the
  checked sherpa-onnx library checksums, and builds voice-sidecar's default
  `onnx` feature with `SHERPA_LIB_PATH` and the runtime library path set. Both
  sidecar images and CI use Rust 1.96.1. `rust-test-lib` runs the socket
  client's test and all-target clippy with `-D warnings`. `ci-config` rejects a
  production entry in the `standalone-deliverables` lane whose `ci` list names
  no blocking job that compiles its manifest, including either plan-driven
  runner. A production sidecar (manifest under `projects/`) that drops the
  `standalone-deliverables` opt-in fails as well, and the WASM plan runner only
  counts for registry tool sources, so naming `wasm-tools-check` cannot stand
  in for a sidecar (WI#988). The sidecar runner prefixes every Cargo command
  with `taskset -c
  0-5` and refuses to start one when `taskset` is unavailable. The sidecar job
  follows the `wasm-tools-check` MR, default/release branch, tag, schedule, and
  full-validation rules, with `**/*` changes globs.
- `wasm-tools-check` (WI#809) compiles, tests and lints every production WASM
  tool crate. `standalone-deliverables` only proves a tool's lockfile matches
  its manifest; before this job nothing compiled an `ic/tools-src` crate until
  a tenant build did, so a broken tool reached a tenant before any pipeline
  showed it. The job takes its crate list from `.gitlab/deliverables.json`
  (the entries whose `ci` names `wasm-tools-check`) and resolves each manifest
  through `ic/registry/tools/*.json` to the same `source.dir` a tenant build
  compiles — the `gotify` entry therefore builds
  `ic/tools-src/gotify -> ../../lunarwing-gotify-tool`, the copy that ships —
  then runs `cargo build --locked --release --target wasm32-wasip2`,
  `cargo test --locked` and `cargo clippy --locked --all-targets -- -D warnings`
  for that directory through `.gitlab/scripts/cargo-ci.sh`, sharing one
  `CARGO_TARGET_DIR` across the crates. `ci-config` fails when a production
  tool's `ci` names no blocking job that builds its registry directory (or
  runs the plan-driven `.gitlab/scripts/wasm-tools-check.py`), so a new tool is
  covered without editing the job. Coverage means an actual cargo compile
  subcommand run from that directory or with `--manifest-path` naming its
  manifest, directly or through `cargo-ci.sh`; a script that only mentions the
  path in an `echo`, a comment or a lone `cd` does not cover the tool
  (WI#825). Adding a tool means adding its
  `deliverables.json` entry with `wasm-tools-check` in `ci`; the MR-path
  `changes:` globs already cover every production tool directory. The job
  also runs on schedules and when `LUNARWING_CI_FULL_VALIDATION=1`, like
  every other required check.
- `ci-config` validation rejects jobs whose `stage:` is missing from the root
  `stages` list, so stage renames/removals fail at validation time instead of
  killing the whole pipeline after push. It also installs the pinned Go
  1.26.10 toolchain through `fetch-go-toolchain.py`, making the BuildKit
  parser fixtures mandatory in the Python test discovery lane. This is a
  required-gate availability dependency: every pipeline downloads the roughly
  64 MiB archive from go.dev, verifies its SHA-256, and extracts it with the
  tar `data` filter, so a go.dev outage fails `ci-config` until the job can be
  retried successfully. OpenCode 2 promotion hard-needs both the BuildKit
  parser guard and the tar/config verifier; neither can be removed or made
  optional without failing validation.
- The BuildKit parser gate intentionally requires its module's `go` directive
  to equal the **exact patch version** in the reviewed Go image, not just a
  compatible minimum (WI#500). `ci-config` also checks that
  `fetch-go-toolchain.py` declares the same literal `GO_VERSION`, without
  executing that script. A toolchain bump must update the image tag/digest in
  `ci/security.yml` and its `validate_config.py` pin, the parser's `go.mod`, and
  the bootstrap version/archive checksums together. Missing, malformed or
  duplicate declarations fail closed; the equality check derives its version
  from the CI image rather than adding another version constant. The parser
  jobs retain `GOTOOLCHAIN=local` and `GOFLAGS=-mod=readonly`.
- Worker promotion runs a 15-second registry auth-realm smoke test
  (`.gitlab/scripts/registry-realm-smoke.py`) before the promote script, so a
  broken realm fails cheaply instead of after the multi-hour candidate and
  scan jobs.
- JUnit reports: `python-unit` emits `junit-python.xml`, `shell-harnesses`
  emits `junit-shell.xml`; the worker scan emits a GitLab
  `container_scanning` report alongside its blocking CRITICAL gate.
<!-- deny-toml-guard-section:begin -->
- cargo-deny and redacted current-tree Gitleaks scans.
- cargo-deny runs unvendored: `.gitlab/scripts/cargo-deny-check.sh` executes
  from the repo root with an explicit `--manifest-path ic/Cargo.toml` so
  ic/'s vendored source replacement cannot hide the crates.io index. Run from
  inside ic/, the `yanked = "deny"` policy silently degraded to per-crate
  `warning[index-failure]` while the job still passed, and those diagnostics
  also pushed pipeline 4811's trace past GitLab's 4 MB log cap, hiding the
  verdict. The wrapper hides inclusion graphs and fails the job on any
  `index-failure` diagnostic, so the gate can never be silently skipped;
  `validate_config.py` rejects a cargo-deny job that bypasses it.
- The cargo-deny wrapper and installer tolerate transient runner egress
  flakes (pipeline #5294's cargo-deny job went red on a tree identical to
  the green MR pipeline minutes earlier). `install-cargo-deny.sh` retries
  the checksum-pinned GitHub release download three times (5s/10s backoff,
  checksum verified outside the retry loop), and `cargo-deny-check.sh`
  retries the audit up to three times with a 600s `timeout` per attempt —
  but accepts only a completed run with zero `index-failure` diagnostics,
  and never retries a run that reached a real verdict (`error[...]`), so
  the yanked and advisory gates keep their semantics. The retry contract
  is pinned by hermetic stubbed tests in
  `.gitlab/tests/test_cargo_deny_gate.py` (`CargoDenyRetryTests`).
- The cargo-deny gate queries `--workspace --all-features` (a superset of
  every CI compile graph — the `--workspace` lib-test job plus the
  root-package `--all-features` check/clippy jobs — including the vendored
  libsignal path deps); a root-package default query misses crates such as
  openssl and `lunarwing_health_metrics`. Two companion full-validation jobs
  complete the advisory surface (see `docs/ops/v2.1.6.0_CARGO_DENY_AUDIT.md`):
  `satellite-advisory-sweep` runs
  `.gitlab/scripts/check-satellite-advisories.sh`, which discovers every
  tracked `Cargo.lock` via `git ls-files` and applies the pinned cargo-deny
  `check advisories bans` with the shared `ic/deny.toml` policy to each manifest
  root (licenses/sources stay owned by the ic workspace gate). WI#626 also
  covers the manifest-less Pebble override lock in that same job: the pinned,
  SHA-256-verified cargo-audit 0.23.0 installer runs before the sweep, then
  `cargo-audit --file pebble4lunarwing/upstream/Cargo.lock` reads cargo-deny's
  exact advisory checkout with `--no-fetch --stale`. Vulnerability and unsound
  findings deny. Yanked-crate denial is best effort: without a fetch,
  cargo-audit can consult only the runner's existing crates.io index cache. A
  cached yanked version fails; each `couldn't check if the package is yanked`
  diagnostic is counted in the override's OK/FAIL status line. If the index
  cannot be opened, that line says no crates were checked for yanks instead of
  claiming a clean yank scan. The job requires exactly one `advisory-db-*`
  checkout and fails on zero or multiple directories rather than guessing;
  cargo-audit failures also fail the job. WI#1044 keeps a github.com outage
  from reding a root: each root gets one bounded (600s `timeout`) attempt and,
  if it fails with an advisory-db fetch diagnostic, one `--offline` retry
  (300s) against the cached db. A cached-db verdict is labelled in the root
  line and counted in the summary ("N root(s) audited against the cached db
  only"), so a stale cache is never silently presented as a fresh fetch; a
  root that fails offline too still fails, and a real advisory verdict is
  never retried. `cargo-deny --offline` is a global flag and must precede the
  `deny` subcommand. cargo-audit does not read
  `ic/deny.toml`, and there are no override-specific advisory acceptances
  today. To accept one, add an explicit `--ignore RUSTSEC-YYYY-NNNN` only to the
  override audit in `.gitlab/scripts/check-satellite-advisories.sh`, with an
  adjacent comment recording the reason and clearing owner `WI#N`, and update
  the argument-list tests and validator in the same change; an acceptance only
  in `ic/deny.toml` does not cover the override.
  `pebble4lunarwing/scripts/verify_upstream_lock.py` still independently gates
  the override's digest and allowlisted package delta;
  `lockfile-only-advisory-guard` runs
  `.gitlab/scripts/check-lockfile-only-advisories.sh` for pins cargo-deny
  cannot see (per-entry `absent`/`no-dev` modes; an entry whose crate leaves
  the lockfile fails as stale).
- WI#418 scopes the libSQL advisory acceptances with bans: only the exact
  legacy h2/rustls/webpki pins may remain below the modern version floors,
  and only libsql may depend directly on hyper-rustls 0.25.0. The
  `default-graph-advisory-guard` also rejects literal `libsql-remote-replica`
  or `--all-features` flags in the four shipped daemon build paths, and fails
  if a listed path disappears. This textual check is supplemented by a
  per-release review of effective flags and newly added build paths; it
  cannot resolve variable indirection.
- WI#788 pins the two-level chain behind the WI#781 heapless acceptances:
  `[bans]` restricts heapless below 0.9.4 to postcard and restricts postcard
  below 2.0.0 to its current parents (monty, wasmtime, wasmtime-environ,
  wasmtime-internal-cache). cargo-deny `wrappers` is a direct-parent check,
  so a new postcard parent fails the bans gate instead of silently
  inheriting all nine acceptances; `test_deny_toml_guards.py` asserts the
  wrapper list still matches the postcard parents in every lockfile.
- WI#363 pins the accepted-advisory ownership trail in `ic/deny.toml` (filed
  from MR !1505 review CP-2/CP-8 and MR !1518 review DC-7: the 2.1.5.0 reasons
  named WI#304/#305/#306, which were closed without the migrations landing,
  and nobody noticed until a review; on 2026-10-17 a bulk close orphaned
  WI#418/WI#368 the same way). The offline guard `validate_config.py`
  (`validate_deny_toml_advisories`, ci-config lane) requires every
  `[advisories].ignore` entry to be a table whose non-empty reason names a
  doc-only clearing owner — `clearing owner <repo-relative>.md` — and
  requires every repo-relative path cited by `ic/deny.toml` and by this
  marker-delimited section (`deny-toml-guard-section:begin`/`end`) to be
  tracked (`git ls-files`; in the git-less ci-config image, present inside
  the checkout — citations with `..` segments, symlink escapes, or a
  directory-symlink component are refused there too, matching what git mode
  can list (git lists the link itself, never the paths beneath it; a
  leaf-symlink citation stays accepted)) — bare
  filenames without a repo-relative path and `file:line` anchors are the
  documented out-of-scope limits.
- WI#779 (2026-11-21) replaced the work-item owner with the doc-only model
  because every work-item owner the acceptances cited (WI#367, WI#418,
  WI#749, WI#781) was closed with the pins still locked, and WI#418's own
  decision record states the rule they broke: a closed work item cannot own
  a standing acceptance. The guard therefore requires every reason to name
  a document owner — `clearing owner <repo-relative>.md`; a reason whose
  only owner is a work item (the old `clearing owner WI#N` form) is refused
  because it names no document. It also requires the named document to
  resolve inside the checkout and to list the advisory ID it owns as the
  first cell of a table row, so a deleted, renamed or split decision record
  fails offline. A historical work-item phrase kept next to the document
  owner (the RUSTSEC-2021-0145 reason records `historical clearing owner
  WI#367`) is allowed. The standing owner for every current entry
  is `docs/ops/v2.2.2.0_STANDING_ADVISORY_OWNERS.md`. Checking whether a
  work item is still open (owner liveness) remains out of scope per the
  WI#363 scope decision of 2026-10-20 — an online owner gate could only run
  failed-allowed — and the doc-only form removes the question rather than
  polling it; no owner-liveness job or network call exists. The guard
  carries unit tests under `.gitlab/tests` (`test_deny_toml_guards.py`),
  also registered in the `python-unit` suite.
<!-- deny-toml-guard-section:end -->
- Rust concurrency is host-managed: memory-constrained runners restrict eligible
  jobs and concurrent compiles; larger hosts can accept parallel work.
- CI parallelism is intentional: `-j2` (libSQL `-j1`) caps peak memory within
  the 16 GB runner for four-way check jobs; `-j6` in AGENTS.md is the local-dev
  budget. Normal test jobs retain line tables only; libSQL test jobs omit debug
  info entirely to avoid OOM near 16 GB.
- Rust jobs have no project-wide resource lock. Worker promotion retains its
  per-worker resource groups to serialize registry publication.

Known current-tree Gitleaks findings are listed by exact `path:rule:line`
fingerprint in `/.gitleaksignore`. Broad path or rule exclusions are forbidden.
The `secret-detection` job first scans the non-vendor tree with the default rules,
then scans `ic/vendor/` with `.gitlab/gitleaks-vendor.toml`. That second pass
disables only `generic-api-key`, `pkcs12-file`, and `private-key`, whose pinned
third-party fixtures otherwise produce thousands of findings; every other
default rule remains enabled. Residual vendor fixtures use exact fingerprints,
not path allowlists. Review a fresh scan with the pinned Gitleaks image before
changing the disabled-rule set. The second pass therefore does not detect a new
PEM private key, PKCS#12 bundle, or generic API token in existing vendor
content: review refresh-vendor diffs and `LUNARWING-PATCH.md` edits for those
shapes.

`scan-secrets.sh` makes up to `SCAN_SECRETS_CLEANUP_ATTEMPTS` removal attempts
per temporary root (1–5, default 3), waiting `SCAN_SECRETS_CLEANUP_DELAY`
seconds between attempts (0–5, default 2). Each override must be a single
decimal digit in range. Invalid settings fail before either root is allocated.

If cleanup recovers from a transient failure such as `Directory not empty` on
runners 10 and 12, two clean scans still pass. If retries are exhausted, the
script reports each root it could not remove and exits 1 after clean scans.
A failed scan or allocation keeps its original exit status even if cleanup
fails. A primary scan failure skips the vendor pass.
`.gitlab/tests/test_scan_secrets.py` covers these outcomes and both retry limits.

`secret-history` is a blocking schedule/protected-release-tag job. It sets
`GIT_DEPTH: "0"` and refuses a shallow checkout before invoking Gitleaks. Its
`--log-opts="--all"` scan covers HEAD and every branch, remote-branch, tag, and
other ref present in the runner checkout: the schedule target's fetched refs or
the protected tag's fetched refs, rather than only commits reachable from HEAD.
The committed baseline is generated from a superset of those refs—a full mirror
with all branches, tags, and `refs/merge-requests/*`.

A weekly schedule on a protected branch is recommended so a missing pin is found
before a release tag. Pipeline schedules are GitLab project settings, not
version-controlled job definitions, so creating a durable one remains a
project-operator action under **CI/CD > Schedules**. The acceptance evidence in
the dispositions log's closure section came from a temporary schedule that was
removed after one green blocking run; no durable schedule exists as of
2026-11-18. Until an operator adds and verifies one, protected release tags
remain the only committed trigger.

Historical suppressions live separately in
`.gitlab/gitleaks-history-ignore` and must be exact
`commit:path:rule:line` fingerprints. The scanner uses a temporary worktree view
without the current-tree `/.gitleaksignore`, so a path-only current-tree pin
cannot suppress the same secret introduced by a new commit. The baseline stores
no secret values or matched content. `test-secret-history.sh` runs first in the
same pinned Gitleaks image and proves that unchanged history passes, a new
synthetic finding fails, a baselined finding repeated at the same path and line
in a new commit fails, a shallow checkout fails closed, a path-only ignore is
rejected before scanning, and a baseline that pins a pending finding, or a
missing pending-findings file, is refused before scanning. Test secrets are
constructed at runtime and scanner output is checked for complete redaction. The
blocking `secret-history-regression` job runs this harness on merge-request
pipelines so scanner or isolation regressions cannot first appear on a release
tag. The group-level classification of the pre-rule historical pins is recorded
under *Historical baseline triage closure* in
`.gitlab/gitleaks-history-dispositions.md`.

After `ic/scripts/refresh-vendor.sh` adds or moves vendor fixtures, regenerate
the history baseline from a non-shallow full mirror. Fetch the complete ref
superset, then use the draft/review/accept flow with Gitleaks v8.30.1 on `PATH`
(or set `GITLEAKS_BIN`):

```bash
git fetch origin '+refs/heads/*:refs/remotes/origin/*' \
  '+refs/tags/*:refs/tags/*' '+refs/merge-requests/*:refs/merge-requests/*'
draft="$(git rev-parse --absolute-git-dir)/secret-history-accept.ignore"
python3 .gitlab/scripts/refresh-secret-history-baseline.py --draft-accept "$draft"
# Add every approved row's disposition to
# .gitlab/gitleaks-history-dispositions.md.
# Uncomment exactly those approved rows; leave every other row commented out.
${EDITOR:-vi} "$draft"
python3 .gitlab/scripts/refresh-secret-history-baseline.py --accept "$draft"
```

The first command's non-zero status is expected when it finds unclassified rows.
The helper requires branch, tag, and merge-request refs, performs a fully
redacted scan without either ignore file, and validates every fingerprint.
Unclassified vendor rows are printed with counts grouped by crate and rule;
non-vendor rows remain separate. `--draft-accept` writes all and only the
unclassified rows as commented-out acceptance rows, excluding pending rows, so
the reviewer edits a draft instead of copying terminal output. Passing an
unchanged draft to `--accept` pins nothing; each approved row must be
uncommented individually. The draft and cache are local mode-0600 files and
contain no secret values or matched content.

The first run saves the redacted fingerprint list. In a non-bare checkout the
default cache is `.git/secret-history-baseline-cache.json`; for a bare mirror it
is adjacent to the mirror as `<mirror-name>.secret-history-cache.json`. The
second run reuses that list and says so when HEAD, every ref name/object ID, the
scanner command, and Gitleaks v8.30.1 are unchanged. Thus the documented
review/accept flow needs one history scan. Changing any ref or the scanner
command forces a fresh scan; refs changing during a scan abort it. Use
`--no-cache` to force a fresh scan without reading or writing the cache, or
`--cache <file>` to choose another local cache path.

The helper starts from the committed baseline and preserves every existing pin.
Old pins are deliberately not auto-pruned as the mirror's refs change, because
old refs can return. Every new fingerprint, including one under `ic/vendor/`, is
left unpinned unless an explicit `--accept <file>` names its exact commit-bound
fingerprint. Record each newly accepted row in
`.gitlab/gitleaks-history-dispositions.md`, the durable non-confidential
disposition log, before supplying that file. The helper refuses the entire
refresh if any newly approved fingerprint lacks its own exact table row, and
the error names every missing fingerprint. Every fingerprint row must have a
non-empty disposition and a non-empty reason; `--accept` refuses a row with
either field empty and names every incomplete row's fingerprint. The log
defaults to `<repo>/.gitlab/gitleaks-history-dispositions.md`;
`--dispositions <file>` reads it from another path, such as a working tree
outside a bare mirror (where `--output` and `--pending` must also name their
files explicitly). Pins already in the committed baseline predate this rule and
do not need retroactive disposition rows. Do not copy confidential findings out
of WI#575 into the log. Accepted vendor additions
are printed by crate and rule for comparison with the refresh-vendor diff. An
accepted entry that matches no scanned row produces a warning. Never suppress
new vendor churn by adding a path or rule exclusion.

Automatic vendor-path acceptance is deliberately forbidden. Comparing a file
with its crate's `.cargo-checksum.json` cannot establish upstream provenance:
a sanctioned in-place patch updates both the source and that metadata. Requiring
classified acceptance for every new row avoids either silently pinning a newly
introduced vendor credential or adding an upstream-tarball network dependency to
the refresh path.

Unclassified rows make the helper exit non-zero; explicitly accepted additions
are still written. `.gitlab/gitleaks-history-pending` lists findings awaiting
external disposition. The helper refuses those rows even when `--accept` names
them; remove a pending row only after its required evidence is recorded in the
confidential triage and its exact baseline pin is deliberate. The list is empty
as of 2026-11-12: its last row, the `gitlab-pat`-shaped example at `59b4247c2`,
was settled by an instance administrator (WI#599: `POST /api/v4/admin/token`
returned 404, so it is not a token on this host) before its exact pin was added.
Keep the file even when empty; the scanner refuses a missing pending list.

The helper's exit status is 1 when a new unclassified finding was left unpinned,
or when `--accept` named a pending row and was refused. A pending row that is
merely still in history is reported on stderr and does not change the status, so
status 0 means "nothing new". The pending list is enforced in two more places,
because a hand edit of the baseline bypasses the helper:
`scan-secret-history.sh` exits 2 before scanning when the baseline pins a
pending row or the pending file is missing, and
`test_secret_history_baseline.py` asserts on every merge request that the two
committed files share no fingerprint. Worker-image
CRITICAL findings that Debian has not fixed for the pinned toolchain
dependencies are listed by exact CVE with a rationale comment and an expiry
date in Trivy's own syntax (`CVE-… exp:YYYY-MM-DD`, one entry per line) in
`.gitlab/trivy-ignore`. Trivy's ignore-file parser only recognises the `exp:`
prefix and stops suppressing an entry on its date (00:00 UTC), so expired
entries fail the scan gate again until the finding is re-reviewed (WI#361:
the earlier `expiring:` spelling was never Trivy syntax, so those entries
silently never expired). Every trivy call in the scan runs with
`--config /dev/null` from an emptied `TRIVY_CACHE_DIR`, and
`validate_config.py` pins the scan template's script, image, tags and
variables exactly and lets the `worker-*-scan` jobs add only `needs`, so a
checkout-root `trivy.yaml`, a committed `.trivy-cache` database, or a
`TRIVY_*` variable in the committed CI YAML cannot hide a CRITICAL.
Variables set outside the YAML (project or group CI/CD settings,
`git push -o ci.variable`, runner configuration) are not visible to the
validator. `validate_config.py` also rejects any non-comment line in another
shape and any expiry more than six months out.

`skip-version-check` is inert unless a maintainer also supplies
`ALLOW_VERSION_CHECK_SKIP=1`; commit messages cannot bypass version policy.

### Built-image ssh capability probe (WI#1128)

`#1097` acceptance item 2 asks for a capability check against the **built
image**. Before this gate the only ssh assertions were a `command -v ssh` run
on the CI runner's own shell against a PATH shim
(`.gitlab/tests/test_worker_ssh_agent_matrix.py`) and a Dockerfile string
match, so a lane whose Dockerfile installed `openssh-client` in a stage the
runtime image never copied passed every gate while shipping no client.

`worker-<lane>-ssh-probe` closes that. The candidate jobs have BuildKit only —
no podman, no docker — so the probe cannot run the image the way mt-admin's
`worker_ssh_client_smoke` does at tenant build time. It reads the candidate's
exported rootfs tar (the same export `worker-opencode2-exposure-verify`
consumes), resolves the image's own `PATH` from its published config, and
requires an executable `ssh` to be reachable through it. A client installed in
a discarded stage is absent from the export, which is exactly the hole.

Presence is not usability, though, and WI#1097 acceptance item 1 asks for a
**usable** client. A binary that is present, mode-0755 and on `PATH` still
fails at fork when its ELF interpreter or any `DT_NEEDED` shared library is
missing from the runtime export — and the kernel names the *binary* in that
error, so the operator reads `cannot run ssh: No such file or directory`, the
#1089 symptom, on a lane every presence gate passed. The probe therefore also
parses the client's ELF headers and resolves its interpreter and every needed
library through the same exported filesystem, following symlinks and hard links
the way the loader does. The search path is read from the image's own
`/etc/ld.so.conf.d` rather than assumed: the socket lanes are Debian bookworm,
whose multiarch directories glibc's compiled-in defaults do not name, so a
fixed list would refuse every real lane.

The lane set is **not** hardcoded: `.gitlab/scripts/verify-worker-ssh-client.py`
shells out to `worker_ssh_agent_lanes` in
`ic/scripts/mt-admin-lib/05-tenant-build.sh` — the same helper the socket
mount site and the tenant-build smoke gate call — and skips a lane that does
not receive `SSH_AUTH_SOCK`, so kimi and lunardepth are not required to ship a
client. Every candidate carries a probe job anyway, so adding a lane to the
allowlist is enforced without a CI edit. `validate_config.py` refuses a lane
the helper enables with no probe job, pins the probe template the way the other
worker gates are pinned, and requires every `worker-<lane>-promote` to
hard-need its probe. The PATH-shim test stays as the cheap early gate.

### Built-image ssh negative control (WI#1097 acceptance item 3)

A gate nobody has watched fail is not yet a gate. Every socket-enabled lane ships
an ssh client, so `worker-<lane>-ssh-probe` has only ever gone green on a real
image — and acceptance item 3 ("adding a worker to the socket matrix without an
ssh client fails CI") was the one box no pipeline could demonstrate, because no
such lane exists.

`worker-<lane>-ssh-negative-control` is the deliberate negative control. It takes
the candidate's **own** exported rootfs — the same tar the probe job reads — and
derives two clientless exports from it, then requires the **production probe's**
own `check_archive` to refuse each one:

1. **no client at all** — nothing on the image's PATH resolves to an executable
   `ssh`. This is the #1089 shape, and the probe must refuse it for absence.
2. **a client that cannot start** — `ssh` is still present, mode-0755 and on PATH,
   but its ELF interpreter and every `DT_NEEDED` library are gone. The kernel names
   the *binary* when that fails at fork, so an operator reads
   `cannot run ssh: No such file or directory` on a lane every presence gate
   passed. Only the usability half of the probe catches this, so this shape is
   what proves that half is wired into the gate.

The refusal must also name the reason its shape was built for; a control that
passed on the wrong refusal would claim to prove the usability half while only
exercising the presence half. A probe that accepted a clientless export fails the
job loudly rather than certifying the hole it exists to close.

The lane set comes from `worker_ssh_agent_lanes` inside the control script, so a
lane added to the allowlist gains the control without a CI edit. Only
socket-enabled lanes carry one: a control on kimi or lunardepth would exercise
the probe's skip path instead of its refusal path, so `validate_config.py`
requires a control job and a promotion hard-need for exactly the enabled lanes
and none for the excluded ones. The control runs at `allow_failure: false` on both
protected rules, alongside the probe.

## Observational jobs

This runs with `allow_failure: true`:

- `rust-msrv-check`: becomes blocking once the declared MSRV (1.96.1) is confirmed
  green, closing the plan §15.5 reconciliation.

Formerly observational, now blocking: `rust-clippy-all` and
`architecture-boundaries` (goals 2.1.1.0 item 23), plus `secret-history`
(WI#590; exact historical baseline and real-scanner regressions landed).

Each job names its owner and removal condition in `.gitlab/ci/*.yml`. Do not add
new permanent `allow_failure` jobs.

## GitLab setup runbook

The public `/help` page confirms this instance runs GitLab Community Edition.
An administrator must confirm the exact version before activation; the version
API requires authentication. Phase 1 uses no paid-tier security scanner or
deployment-approval feature.

### 1. Create isolated project runners

In the project, open **Settings > CI/CD > Runners**, then create two project
runners. Use the generated runner authentication token and registration command
shown by GitLab. Tokens are secrets: enter them only on the runner host; never
commit them or save them as project variables.

Create the lint runner with:

- Tag: `lint`.
- **Run untagged jobs**: disabled.
- **Protected**: disabled. This runner must accept unprotected MR jobs safely.
- Executor: isolated Docker or Kubernetes, never shell executor.
- Capacity: 2-4 CPUs and 4-8 GB RAM.

Create the Rust runner with:

- Tag: `rust-x86_64`.
- **Run untagged jobs**: disabled.
- **Protected**: disabled.
- Executor: isolated Docker or Kubernetes, never shell executor.
- Capacity: six available CPUs numbered `0-5`, 16 GB RAM, and at least 40 GiB
  free disk. Budget approximately 1.5 GiB for checkout/vendor, 10 GiB for
  sccache, 10 GiB for Cargo registries and test targets, and at least 18 GiB of
  safety headroom. The former 80 GiB cache cap on a 25 GB runner let the
  filesystem fail before sccache could evict entries.
- For the 16 GB host profile below, allow one heavy Rust job at a time.
  Higher-capacity hosts may accept more according to their configured memory
  budgets. Cargo jobs pin themselves to CPUs `0-5`, so also account for CPU
  contention when sizing concurrency.
- Maximum job timeout: at least eight hours for the protected
  `container-build` runner and at least two hours for Rust runners. The project
  timeout must be at least eight hours; GitLab applies whichever project/runner
  limit is lower. Ordinary validation jobs still use their two-hour YAML cap.

Example Docker executor settings for the 16 GB host profile belong in runner-host
`config.toml`, not in this repository:

```toml
[[runners]]
  executor = "docker"
  limit = 1

  [runners.docker]
    image = "docker.io/library/rust:1.96.1-bookworm@sha256:a339861ae23e9abb272cea45dfafde21760d2ce6577a70f8a926153677902663"
    privileged = false
    cpuset_cpus = "0-5"
    memory = "16g"
    volumes = ["/cache"]
```

Do not mount `/var/run/docker.sock`, host service directories, tenant homes,
`/etc/lunarwing`, SSH state, or secret files. Keep build runners unable to route
to production or tenant networks. If runner image allowlists are enabled, allow
only the digest-pinned images listed above.

Runner egress must reach:

- This GitLab repository.
- Docker Hub authentication and registry endpoints.
- Debian Bookworm package mirrors.
- crates.io index/static files and the pinned Git dependencies in `Cargo.lock`.
- PyPI and Python package file hosts.
- GitHub release assets for checksum-pinned cargo-deny and the RustSec advisory
  database.

Block all production, tenant, service-management, and private control-plane
networks. Phase 1 jobs need no Docker daemon, PostgreSQL, XMPP, LLM, deployment,
or tenant access.

### 2. Configure project CI/CD settings

Open **Settings > CI/CD** and apply:

1. Disable Auto DevOps for this project.
2. Under **General pipelines**, keep **Use separate caches for protected
   branches** enabled. Never allow protected and unprotected refs to share one
   cache namespace.
3. Set the project build timeout to at least eight hours. Set Rust runner
   maximum timeout to at least two hours and protected `container-build` runner
   maximum timeout to at least eight hours; the lower project/runner limit wins.
4. Keep **Allow merge request pipelines to access protected variables and
   runners** disabled under **Variables**.
5. Add no secrets for phase 1. Jobs need no API keys, database URLs, signing
   keys, registry credentials, tenant tokens, or deployment credentials.
6. If local runner tags differ, add unprotected, unmasked project variables
   `CI_LINT_RUNNER_TAG` and `CI_RUST_RUNNER_TAG`. Their values must identify only
   unprivileged MR-safe runners.
7. Do not define `ALLOW_VERSION_CHECK_SKIP` persistently. A temporary value of
   `1` is valid only for a maintainer-approved exception paired with the
   `skip-version-check` MR label and a recorded reason.
8. Under **Job token permissions**, keep the inbound/outbound allowlist limited
   to this project unless one reviewed dependency needs broader access.
9. Under **Artifacts**, turn **Keep artifacts from most recent successful
   jobs** off (WI#791). It keeps the newest artifact set of every ref forever,
   whatever `expire_in` says, and one branch per work item makes that one pinned
   artifact set per branch. Artifacts were 99.3% of project storage while it was
   on. Every job's expiry and the ceiling live in
   [`docs/ops/CI_ARTIFACT_RETENTION.md`](../docs/ops/CI_ARTIFACT_RETENTION.md).

Artifact retention is per job, and `ci-config` fails a job that declares
`artifacts:` without a bounded `expire_in` (longer than one year is refused;
rootfs tars must expire within two days; SBOM and promotion evidence must be
kept at least 30 days). Evidence is kept 30 days at most in practice: the
project deletes pipelines after 30 days, and a pipeline's jobs, logs and
artifacts go with it whatever `expire_in` says. A top-level
`default:artifacts:expire_in` in `defaults.yml` is only a backstop, and a
narrow one: GitLab applies `default:` only to jobs that do not define the
keyword, so it does not reach a job with its own `artifacts:` block and no
`expire_in`. Change the YAML and the expected values in
`.gitlab/tests/test_artifact_retention.py` together.

Runner cache credentials, if a shared cache backend is used, stay in runner
`config.toml`. Never expose them as merge-request CI variables. Merge requests,
tags, schedules, and manually started pipelines use pull-only caches; only the
`rust-cache-refresh` job on a protected default-branch push publishes compiler
cache state. On those pushes it also serves as the default-feature compile gate:
`rust-check-default` is omitted, and `rust-test-lib`/`cavepony-wasm` wait for
`rust-cache-refresh` instead. Other contexts run `rust-check-default`. This
avoids checking the same feature set twice
without allowing merge-request jobs to write caches. Rust jobs report
before/after disk use, target/cache sizes, and sccache statistics. Cache only
the dependency paths declared in `defaults.yml`; do not add `target/`, tenant
data, environment files, or credentials.

The cache policy validator checks merged, extends-resolved definitions:
validation caches must have literal `policy: pull` (including inherited and
default caches), `cache:unprotect` is forbidden, and the sole writer's rules
must match the protected default-branch push predicate exactly, with no
job-variable overrides. Push-only, implicit `pull-push`, variable policies,
and an extra MR condition on the writer are refused (MR !1688, IU-3).

`bootstrap-sccache.sh` verifies the pinned SHA256 of the sccache **binary**
before accepting a cache hit or executing a new installation, in addition to
verifying the release archive. A matching `--version` string is not trusted.
Rejected cached binaries are removed before downloading, and a failed binary
check removes the installation so `after_script` cannot execute it. Verified
cache hits stay offline; rejected entries require a verified download (IU-2).
Both Rust templates also use this helper's `--show-stats` mode in
`after_script`: it rechecks the same binary pin before execution, removes
rejected entries, and skips missing binaries without downloading. This
protects telemetry even if an earlier bootstrap step fails before the normal
sccache verification runs (IZ-1).

Both tool installers try the project's generic package registry before GitHub.
Maintainers must publish the exact upstream archives as package
`lunarwing-ci-tools`, after verifying them against the checked-in SHA256 pins,
and protect that package name with a Maintainer-only push rule: sccache 0.17.0
uses version `0.17.0` and file
`sccache-v0.17.0-x86_64-unknown-linux-musl.tar.gz`; ShellCheck 0.11.0 uses
version `0.11.0` and file `shellcheck-v0.11.0.linux.x86_64.tar.xz`. CI builds the
URL from `CI_API_V4_URL` and `CI_PROJECT_ID`. Registry and GitHub downloads are
anonymous, so redirects never forward a CI job token. Each source retries only
transient failures and refused connections five times with a five-second delay;
permanent HTTP errors such as a missing registry archive's 404 fall through
immediately. Every attempt is bounded by a 15-second connect timeout and a
300-second total, so a source that drops packets costs about two minutes before
the next source is tried, not a quarter of an hour. Every downloaded archive must match its checked-in SHA256. A tool
bump must publish the new archive and update both pins in the same change.

Check the whole contract (WI#598) with
`python3 .gitlab/scripts/verify-ci-tools-registry.py --token-file ~/.gl-maint-header`
(omit the token to check only publication): it reads both pins from the
installers, downloads the archives anonymously, and compares hashes. The rule
check needs a Maintainer's token, because GitLab answers a Developer's request
for the rules with 403. The token is sent to the API host only: over `https`
(plain `http` only for a loopback address), and never to a redirect target. It
exits 1 on a pin mismatch or an unreadable pin, 2 when an archive is absent
(404) or the registry is unreachable, 3 when no generic rule keeps push at
Maintainer or above or the rule check cannot be completed, and 4 when a
download gets any other HTTP status: that is an error to retry, not proof of
absence. The highest code wins. A protection rule does not constrain instance
admins — GitLab admits admin-flagged accounts at every level, and an agent
service account can carry that flag — so confirm the publishing account is a
plain Maintainer before trusting the rule as a boundary.

If every sccache source is unreachable, the installer exits 75 (`EX_TEMPFAIL`)
and both Rust templates source `disable-sccache.sh`, print a warning, unset
`RUSTC_WRAPPER` and every exported `SCCACHE_*` variable, and continue without
the optional compiler cache. Checksum mismatches and all other installation
failures remain fatal. A total ShellCheck download outage also remains fatal
and names the registry URL: ShellCheck is a correctness gate and must never
silently fall back to the older distro package.
`ic/scripts/tests/test-ci-tool-downloads.sh` covers source order, token and
retry and time-bound policy, checksum rejection, and the exact Rust template's outage and
integrity-failure paths with stubbed downloads.

**Compiler-cache trust limit (IU-3):** the binary pin does not authenticate
compiled objects in `.ci-cache/sccache/`. The checked-in pipeline permits
writes only from `rust-cache-refresh` on protected default-branch pushes;
MRs and unprotected target branches read only. This still trusts the cache
backend, protected writers, and GitLab's separate protected/non-protected
cache setting above, which the YAML validator cannot verify. Discard caches
produced under weaker policies before relying on cached test results.

### Worker scheduling and pipeline latency

Worker candidates use `needs: []`: on protected default-branch/release-tag pushes,
play `worker-<name>-candidate` immediately, without waiting for the Rust matrix.
Its scan runs automatically using that candidate's artifacts; there is no second
manual scan step. Candidate artifacts expire after two days (WI#791 — the rootfs
tars were most of the project's storage), so play a manual promotion from its
own pipeline, within that window; otherwise re-run the candidate and scan first.
On `master` these lanes remain optional. On release tags the
candidate and scan remain blocking, and promotion remains manual and requires
both. A failed candidate may still cause an optional scan to fail for missing
artifacts; finish/retry the candidate first, then retry the scan if needed.
Canceled candidates cannot produce a usable scan or promotion.

Each candidate also records `worker-inputs.sha256`: the reviewed per-worker
list of build-read files (the Dockerfile, lockfiles, and every script the
build executes — CY-4 precedent) hashed into the promotion evidence in
`worker-image-evidence.json`. `validate_config.py` requires every listed
entry to exist under the repo root and, for the kimi lane, to cover the
fixed build-read set plus every on-disk `kimicode4lunarwing/scripts/*.ts`
(the Dockerfile's `COPY scripts/*.ts` glob), so a new bridge source must
join the list in `build-worker-image.sh` in the same commit. The kimi core
set includes the shipped `health_server.py` and `agent_comm_protocol.json`
(MR !1670 IL-1). Every worker block must assign `input_files` exactly once,
with no assignments outside the blocks (IL-3); `export`, `declare`,
`readonly` and `+=` assignment lines also count, so a later assignment
cannot replace the checked list before hashing.

Both OpenCode lanes require every literal local `COPY scripts/<file>` source
in the first (builder) stage to appear in that lane's manifest. Examples are
`scripts/worker-download-retry.sh` in both lanes, the v1 models.dev guard and
v2's build and tunnel patchers. The BuildKit-parser Dockerfile policy gate is
separate.

The original WI#1167 audit found that this builder-only check missed 12
build-executed suites (9 of 9 for v1, 3 of 18 for v2). The hash rows below
include the Dockerfile; the distinct local files copied do not.

| Revision | Lane | Hash rows | Files copied | Copies without a hash |
| --- | --- | ---: | ---: | ---: |
| Original audit (`b1707b5c1`) | v1 | 6 | 34 | 29 |
| Original audit (`b1707b5c1`) | v2 | 38 | 53 | 16 |
| Base of !3275 (`94e13b5b1`) | v1 | 6 | 34 | 29 |
| Base of !3275 (`94e13b5b1`) | v2 | 40 | 54 | 15 |

`OPENCODE_CONTEXT_COPY_LANES` binds each lane to its own build context.
`ci-config` requires a row for the lane's `Dockerfile` and for every local
file copied in **any** stage, including runtime launchers and all files under
copied directories such as `scripts/` and `config/`.

- Shell and JSON `COPY` forms, options and continuations are supported.
  Paths start at the lane directory, even with a leading slash (`/README.md`).
  `*` and `?` match within a path component, as in `COPY *.md /app/docs/`.
- `ci-config` rejects local sources containing `..` path components, brackets,
  `**`, `$` or backslashes. Shell-form COPY cannot use literal backslashes
  in operands. Use literal paths or simple wildcard
  patterns instead. A malformed `COPY` also fails validation.
- Only a nonempty `--from` names a stage or image. An empty value (including
  `--from=""`) selects the local context in BuildKit and fails validation here.
  Use a stage name without whitespace. JSON filenames keep embedded
  whitespace, and a backslash continuation
  joins the lines without inserting a space. The directory walk excludes
  `target`, `node_modules`, Python bytecode and its caches. Git-ignored paths
  are excluded when Git is available.

This describes what `ci-config` rejects, not when it runs relative to a
candidate: `.worker-candidate` has `needs: []`, so a protected candidate job
may finish before `ci-config` does. A manifest omission is a pipeline
failure whenever `ci-config` runs; the candidate's own artifacts are what
promotion later consumes, so compare them against the build revision rather
than assuming a particular job order.

The pebble lane (WI#806) is checked against its whole Dockerfile instead,
because its manifest is a hand-maintained per-file list that had already
drifted from the image: `entrypoint-split.sh` and `src/task_runner.rs` were
COPY'd but unhashed. `DOCKERFILE_BUILD_CONTEXTS` binds that lane to its
build context, and every literal local COPY source in any stage must appear
in the manifest — including every file beneath a directory source such as
the builder's `src` tree, so a new bridge module cannot ship unrecorded.
Cross-stage `--from=` sources, globs, and sources outside the context stay
outside this check, and a malformed COPY fails closed.

`ci-config` proves the checked-in list is complete; it cannot prove what a
candidate job actually published, and `.worker-candidate` has `needs: []` so a
protected candidate can finish before `ci-config` runs at all. Compare the
published artifact against the revision that built it, within the two-day
artifact window:

```bash
curl -sS -o /tmp/worker-inputs.sha256 \
  "$CI_API_V4_URL/projects/$CI_PROJECT_ID/jobs/<job>/artifacts/worker-inputs.sha256"
curl -sS -o /tmp/candidate.trace \
  "$CI_API_V4_URL/projects/$CI_PROJECT_ID/jobs/<job>/trace"
python3 .gitlab/scripts/verify-opencode-worker-inputs.py \
  --lane opencode2 --manifest /tmp/worker-inputs.sha256 \
  --trace /tmp/candidate.trace --commit "$CI_COMMIT_SHA"
```

The helper is read-only and exits non-zero on any mismatch: it checks the
`source_ref`, `source_sha` and `source_date_epoch` lines separately from the
file rows, then every row's path and digest against that commit, the local
files the lane's Dockerfile copies from its own context, the checked-in list
in `build-worker-image.sh`, and every lane script the trace executes.
Pass `--tree-dir` for an exported tree instead of a commit; that mode cannot
verify `source_sha` or `source_date_epoch` and says so.

The former `rust-compile-16gb` lock serialized heavy Rust work across pipelines:
for example, pipeline #3812 waited while #3811 ran its backend tests. That lock
is now removed; ready jobs can run concurrently on eligible runners within their
configured limits. Container builds also bypass the Rust stage barrier, and the
default-feature check runs only once per pipeline.
Existing pipelines retain their original job graph; the new scheduling applies
to pipelines created from the updated configuration.

### 3. Protect refs and merges

Open **Settings > Repository**:

1. Protect `master`.
2. Set **Allowed to merge** to Maintainers.
3. Set **Allowed to push and merge** to **No one** for direct pushes when the
   installed version offers that control; otherwise restrict direct push to
   Maintainers. Merge through reviewed MRs.
4. Under **Protected tags**, protect `v*` and allow creation only by Maintainers.
   The pipeline rejects malformed or unprotected release-looking tags.

Open **Settings > Merge requests > Merge checks**:

1. Enable **Pipelines must succeed**.
2. Enable **All discussions must be resolved** if that matches project policy.
3. Do not treat skipped required pipelines as successful.
4. Keep merged-result pipelines and merge trains disabled until this pipeline is
   separately validated in those modes.

Add a real owner group to `CODEOWNERS`, then require its review for
`.gitlab/**`, future release/package scripts, and
`ic/scripts/lunarwing-mt-admin.sh`. GitLab CE installations without enforceable
CODEOWNERS approvals must use protected `master` plus a documented Maintainer
review policy.

Create a protected `container-build` runner. Keep `privileged = false`, do not
mount a Docker socket, and permit only the user-namespace/mount syscalls required
by rootless BuildKit through a reviewed seccomp profile. Do not use
`seccomp:unconfined`. The runner must be unable to route to production or tenant
networks and must have at least an eight-hour maximum timeout: each candidate is
rebuilt once with `--no-cache` and promotion requires identical digests.

### 4. Validate and activate

Local includes cannot be fully linted until this branch exists on GitLab.

1. Push the implementation branch without merging it.
2. Open **Build > Pipeline editor > Validate** (CI Lint), select the branch, and
   validate the merged configuration. Inspect merged YAML, not only root syntax.
3. Simulate merge-request, branch, default-branch, schedule, and `v*` tag
   contexts when the installed CI Lint UI supports pipeline simulation.
4. Open a draft MR. Confirm all required jobs are assigned only to `lint` or
   `rust-x86_64` runners.
5. Push a second commit to the same MR. Confirm exactly one pipeline starts for
   that commit and no duplicate branch pipeline appears.
6. Confirm no MR job receives protected variables, uses a protected runner,
   mounts a Docker socket, or reaches tenant/production networks.
7. Confirm required jobs block merge. Observational jobs may fail only where
   documented in `.gitlab/ci/*.yml`.
8. Merge after CI Lint and one clean runner pipeline pass. Confirm the resulting
   default-branch pipeline starts.
9. Create a protected RC tag on that exact SHA. Confirm the complete feature,
   test, Cavepony, source-policy, secret, and cargo-deny gates appear. Trigger
   one worker candidate. It must finish an uncached second build with the same
   digest before its scan, SBOM, and promotion become reachable.
10. Confirm an ordinary branch, MR, web/API/trigger pipeline, and an unprotected
    tag receive no registry-writing jobs. Confirm re-running a candidate creates
    a new full-SHA/pipeline/job tag and cannot replace the first candidate.
11. Promote once and retain `worker-image-evidence.json`. Promotion writes a
    worker-specific tag such as `v2.1.0.0-rc1-kimi`; a second promotion to that
    tag must be idempotent for the same digest and fail if it points to different
    bytes. Tenant configuration must use the recorded digest, never `latest`.

### 5. Add the nightly observation schedule

Open **Build > Pipeline schedules > New schedule**:

- Description: `Nightly CI observation`.
- Target branch: `master`.
- Cron: `0 3 * * *`.
- Time zone: `UTC`.
- Variables: none.
- Owner: a maintained service/operator account, not a departing individual.

Run it once manually. Confirm `rust-clippy-all`, `architecture-boundaries`, and
`secret-history` appear as blocking jobs and only `rust-msrv-check` remains
observational. This schedule must not receive production secrets or use
deployment runners.

### 6. Activation evidence

Record these results in the MR before making the pipeline mandatory:

- Exact GitLab and GitLab Runner versions.
- Runner executor, tags, protected status, CPU/RAM/disk limits, and network
  policy.
- Confirmation that runner eligibility and aggregate host concurrency fit each
  host's memory budget (`limit = 1` for the dedicated 16 GB Rust profile)
  (prevents CPU 0-5 contention between parallel Rust jobs on one host).
- CI Lint result and merged-YAML review.
- One MR commit with exactly one pipeline.
- One fully green required-job pipeline on clean runners.
- One default-branch pipeline and one manual schedule run.
- Confirmation that protected variables/runners were absent from MR jobs.
- Current durations and cache hit rates for each Rust job. The plan's Phase 1
  exit criteria (see `docs/proposals/GITLAB_CI_CD_PLAN.md`) require warm-cache
  p95 ≤ 30 min; record this so subsequent phases can compare.

Phase 1 scope and exit criteria are defined in
`docs/proposals/GITLAB_CI_CD_PLAN.md`; this README is the operator runbook.

## Local validation

```bash
python3 .gitlab/scripts/validate_config.py
python3 -m unittest discover -s .gitlab/tests -p 'test_*.py'
bash .gitlab/scripts/shell-syntax.sh
bash .gitlab/scripts/install-shellcheck.sh && PATH="$PWD/.ci-bin:$PATH" bash .gitlab/scripts/shellcheck.sh
python3 .gitlab/scripts/python_syntax.py
python3 .gitlab/scripts/registry_json.py
taskset -c 0-5 cargo fmt --manifest-path ic/Cargo.toml --all -- --check
```

The shellcheck scan requires ShellCheck **0.11.0+** (the project floor since
MR !988 — Debian bookworm's apt 0.9.0 false-flags SC2218 on the mt-admin
harnesses). `install-shellcheck.sh` installs a checksum-pinned 0.11.0 into
`.ci-bin`; CI jobs do the same and prepend it to PATH. The installer needs
`curl`, `sha256sum`, and `xz` to unpack the upstream `.tar.xz` — CI images get
them from `bootstrap-shell.sh` (`xz-utils`).

GitLab CI Lint remains required. Generic YAML parsing cannot validate merged
GitLab semantics, runner availability, protected variables, or project-level
settings.

`validate_config.py` also cross-checks two non-CI surfaces against their
authority: mt-admin's `EXTERNAL_WORKER_PROXY_TOOLS`
(`ic/scripts/mt-admin-lib/09-worker-config.sh`) must equal the daemon's
`PROXY_TOOL_ALLOWLIST` (`ic/src/orchestrator/external_worker.rs`) name for
name (MR !1780 review LM-5) — a daemon set widened without the shell
catching up is refused at the operator boundary, and a narrowed one writes a
grant the daemon strips at load, so a deliberate phase-1 set change edits
both lists in the same commit. The check fails closed on a renamed constant
or a missing file, and ignores quoted names inside the Rust const's
comments.
