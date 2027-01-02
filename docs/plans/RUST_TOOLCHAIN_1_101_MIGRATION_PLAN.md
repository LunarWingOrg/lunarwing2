# Rust 1.96.1 → 1.101.0 toolchain and MSRV migration plan (2.2.8.0)

Tracker: [work item #1356](https://git.lunarwing.org/lunarwing/lunarwing2/-/work_items/1356).
Status: **planning only — no pin has been changed by this item.** The baseline
is still Rust 1.96.1 in `ic/rust-toolchain.toml:2` and `ic/Cargo.toml:33`, at
`aragents/kimil00p/v2.2.7.0` `0b6d8d870` (checked 2027-01-02). Implementation
requires approval of the pins recommended below; the ordered plan in
[§5](#5-ordered-implementation-plan) is the deliverable for that approval.

Companion records: [`docs/ops/WI920_MSRV_MIGRATION_SCOPE.md`](../ops/WI920_MSRV_MIGRATION_SCOPE.md)
(dependency candidates and their separate review gates) and
[`.gitlab/README.md`](../../.gitlab/README.md) (CI pin enforcement).

## 1. Recommendation

**Pin the release compiler and the declared MSRV to `1.101.0` together, with no
policy change.**

| Pin | Current | Recommended | Where it is written |
|---|---|---|---|
| Build/release compiler | 1.96.1 | **1.101.0** | `ic/rust-toolchain.toml:2` |
| Declared MSRV | 1.96.1 | **1.101.0** | `ic/Cargo.toml:33` and the five workspace members |
| Primary CI image | `rust:1.96.1-bookworm` | `rust:1.101.0-bookworm` | `.gitlab/ci/defaults.yml:61` |
| MSRV CI image | same as primary | same as primary | `.gitlab/ci/defaults.yml` `.rust-msrv-job` |
| PG TLS KEX CI image | `rust:1.96.1-trixie` | `rust:1.101.0-trixie` | `.gitlab/ci/defaults.yml:67` |
| Validator constant | `"1.96.1"` | `"1.101.0"` | `.gitlab/scripts/validate_config.py:215` |

### 1.1 Why the two pins move together

They cannot move separately under current policy. `ci-config` enforces a
*single* value across five surfaces through one constant,
`EXPECTED_RUST_VERSION` (`.gitlab/scripts/validate_config.py:215`):

- `ic/Cargo.toml` `rust-version` must equal it (`validate_config.py:5808-5812`);
- `ic/rust-toolchain.toml` `channel` must equal it (`validate_config.py:5893-5901`);
- the `.rust-job` image tag's version must equal it (`validate_config.py:5855-5861`);
- the `.rust-msrv-job` image tag's version must equal it, **and** that image must
  be the same tag and digest as `.rust-job` (`validate_config.py:5863-5874`);
- the opencode, opencode2 and kimi worker Dockerfiles' `--default-toolchain`
  must equal it (`validate_config.py:5817-5850`).

There is no independent MSRV lane to move separately: `rust-msrv-check` uses
`$CI_RUST_IMAGE`, moves `ic/rust-toolchain.toml` aside and relies on the image
rustc (`.gitlab/ci/defaults.yml:143-169`, `.gitlab/ci/rust.yml:124-135`). A
compiler-only bump to 1.101.0 with MSRV left at 1.96.1 therefore fails `ci-config`
outright, and a "newer build compiler alone" would also leave the declared
minimum constraint in place — the drift the current validator exists to prevent.

Splitting the pins (compiler 1.101.0, lower declared MSRV) is a real option but
is a **policy change, not a pin change**: it needs a second validator constant, a
separate MSRV image variable and digest, a reworked `.rust-msrv-job` bootstrap
that asserts the MSRV rather than the primary toolchain, and a separate MSRV
cache namespace. That work is out of scope here and should be its own work item
if the project wants a floor below the release compiler.

### 1.2 Why 1.101.0 is a safe floor for the current dependency set

- **No vendored crate is blocked by either pin.** 830 crates under `ic/vendor/`
  declare `rust-version`; none declares a floor above 1.96.1. The highest is
  1.95.0 (the `wasmtime-internal-*` / `cranelift-*` / `wiggle` family), so the
  committed, vendored, `--locked` dependency closure compiles at 1.96.1 and at
  1.101.0 alike.
- **1.101.0 is a complete, installable toolchain.** Verified 2027-01-02 against
  the stable channel manifest (`channel-rust-stable.toml`, dated 2026-12-24):
  `rustc 1.101.0 (4fe83d837 2026-12-22)`, `cargo 0.102.0 (6b5fa4792 2026-12-16)`,
  `clippy-preview 0.1.101` and `rustfmt-preview 1.12.0` available for
  `x86_64-unknown-linux-gnu`, and `rust-std` published for `wasm32-wasip2`.
  Those are exactly the components and target the pinned toolchain file and the
  CI jobs require (`clippy`, `rustfmt` in `ic/rust-toolchain.toml`; the
  `wasm32-wasip2` target in `.gitlab/ci/rust.yml:91` and
  `.gitlab/ci/integration.yml:47,100`).
- **The candidate images exist and their digests are resolvable.** See
  [§2.2](#22-ci-images-digests-and-cache-keys); the resolution method was
  validated by reproducing both committed 1.96.1 digests exactly.

### 1.3 Impact

**Developers.** The floor rises from 1.96.1 to 1.101.0. `rustup` will fetch
1.101.0 automatically from `ic/rust-toolchain.toml` on the next cargo command
in `ic/`; a developer pinned to an older toolchain cannot build or test the
workspace. No source change is expected — see the compatibility evidence in
[§4.1](#41-compatibility-evidence-recorded-for-this-plan). Developer-facing text
to update: `README.md:143`, `AGENTS.md`, `ic/AGENTS.md:56`, `context7.json:34`,
`docs/guides/CODE-CONTRIBUTION-POLICY.md:26`.

**Packaged builds and tenants.** Every shipped builder moves with the pin:
`ic/Dockerfile:10`, `ic/Dockerfile.test:12`, `ic/Dockerfile.worker:12,51`,
`projects/voice-sidecar/Dockerfile:3`, `projects/ocr-sidecar/Dockerfile:4`,
`pebble4lunarwing/Dockerfile:5,205`, and the three worker toolchain profiles
(`opencode4lunarwing/Dockerfile:244`, `opencode2.4lunarwing/Dockerfile:268`,
`kimicode4lunarwing/Dockerfile:219`). Tenant and sidecar images must be rebuilt
after the bump; an old image keeps working, but a rebuild on a host whose
`ic/rust-toolchain.toml` has moved requires the new toolchain. The five
`docs/guides/*_PACKAGE_LIST.md` files and
`docs/guides/MIGRATE_IRONCLAW_TO_LUNARWING.md:14` state the pin and must follow.

**Currently blocked dependencies.** A 1.101.0 MSRV satisfies every floor that
currently blocks an upgrade, but **no dependency upgrade rides along with this
migration** — see [§6](#6-separate-dependency-upgrades-and-blockers). The floors,
re-verified against the crates.io sparse index on 2027-01-02:

| Crate | Locked | Blocked upgrade | Declared floor | Satisfied by 1.101.0 |
|---|---|---|---|---|
| `html-to-markdown-rs` | 3.19.1 (floor 1.88) | 3.20.0 – 3.24.0, 4.0.0 – 4.3.1 | 1.99 | yes |
| `astral-html` | not locked | 0.0.4 (the parser 3.20.0+ switches to) | 1.97 | yes |
| `rig-core` | 0.40.0 (no declared floor) | 0.45.0 – 0.48.0 | 1.97.1 | yes |

**Cargo's `rust-version` comparison is numeric per component, not
lexicographic**, so `1.99` is *below* `1.101.0` and a 1.101.0 compiler accepts it.
Verified empirically on this host: rustc 1.96.1 rejects `rust-version = "1.99"`
and `"1.100"`, and rustc 1.101.0 accepts `"1.99"`, `"1.100"` and `"1.101.0"`.
This matters because `1.99` sorts *after* `1.101.0` as a string; the validator's
own comparisons are exact string equality and are unaffected.

### 1.4 Policy changes required

None for the recommended pins. The single-constant, all-surfaces-must-agree
policy stays as it is. Two policy-adjacent items are **not** part of this
migration and are recorded as follow-ups in [§7](#7-follow-ups-not-in-this-migration):

1. the stale-Rust-tag detector in `validate_config.py:5884` is version-shaped
   (`rust:1\.9[0-6](?:\.\d+)?-bookworm`) and silently stops detecting stale
   bookworm tags once the pin leaves the 1.9x series;
2. `rust-msrv-check` remains observational (`allow_failure`) and its stated
   removal condition — "block after MSRV is confirmed green" — is unchanged by
   this migration.

## 2. Inventory of changes

Every surface that carries the pin, grouped by kind. "Validator" means
`ci-config` (`python3 .gitlab/scripts/validate_config.py`) fails if the surface
disagrees with `EXPECTED_RUST_VERSION`; "Reviewed" means a human reviews it and
no validator reads it.

### 2.1 Manifests and toolchain files

| File | Line(s) | Change | Enforcement |
|---|---|---|---|
| `ic/rust-toolchain.toml` | 2 | `channel = "1.101.0"` | Validator (`:5893-5901`) |
| `ic/Cargo.toml` | 33 | `rust-version = "1.101.0"` | Validator (`:5808-5812`) |
| `ic/crates/lunarwing_common/Cargo.toml` | 5 | `rust-version = "1.101.0"` | Reviewed; must match the root or `cargo` warns about inconsistent MSRVs |
| `ic/crates/lunarwing_engine/Cargo.toml` | 5 | same | Reviewed |
| `ic/crates/lunarwing_health_metrics/Cargo.toml` | 5 | same | Reviewed |
| `ic/crates/lunarwing_safety/Cargo.toml` | 5 | same | Reviewed |
| `ic/crates/lunarwing_skills/Cargo.toml` | 5 | same | Reviewed |
| `projects/voice-sidecar/Cargo.toml` | 5 | `rust-version = "1.101.0"` | Reviewed; outside the `ic/` vendoring boundary, own lockfile |
| `projects/ocr-sidecar/Cargo.toml` | — | **no change** (declares no `rust-version`, edition 2021) | Reviewed |
| `ic/patches/*/Cargo.toml` | — | **no change** (`monty` 1.90, `reqwest` 1.85.0, `wasmtime-internal-cache` 1.95.0 are all below the new floor) | Reviewed |

Satellite crates with **no** `rust-version` and no toolchain file inherit
`ic/rust-toolchain.toml` when built from `ic/` and otherwise use the ambient
toolchain: `ic/bridges/xmpp-bridge`, `ic/openclaw-ports/xmpp/bridge`,
`ic/channels-src/xmpp`, `ic/channels-src/multica`, `ic/tools-src/*`,
`ic/unix-socket-client`, `ic/lunarwing-gotify-tool`,
`ic/tests/fixtures/test-echo-tool`, `darkirc_channel_for_lunarwing/darkirc`,
`lunarwing_weechat_wss/weechat_relay`, `pebble4lunarwing`. They need no edit, but
they are the reason the validation matrix in [§4](#4-validation-matrix) has to
cover them.

### 2.2 CI images, digests and cache keys

| File | Line(s) | Change | Enforcement |
|---|---|---|---|
| `.gitlab/ci/defaults.yml` | 61 | `CI_RUST_IMAGE` → `rust:1.101.0-bookworm@sha256:<new>` | Validator: version, digest shape, and `.rust-msrv-job` must use the same tag and digest (`:5855-5874`) |
| `.gitlab/ci/defaults.yml` | 67 | `CI_PG_TLS_KEX_IMAGE` → `rust:1.101.0-trixie@sha256:<new>` | Validator (`:5093-5100`) |
| `.gitlab/ci/defaults.yml` | 127, 135 | cache prefixes `rust-1.96.1-dependencies` / `rust-1.96.1-sccache` → `rust-1.101.0-…` | Reviewed; the cache-key literal is also pinned in the validator |
| `.gitlab/ci/defaults.yml` | 161, 169 | MSRV cache prefixes `rust-1.96.1-msrv` / `rust-1.96.1-msrv-sccache` → `rust-1.101.0-…` | Reviewed |
| `.gitlab/ci/rust.yml` | 32 | `rust-cache-refresh` pull-push cache keys → `rust-1.101.0-…` | Validator: `rust-cache-refresh` is the only job allowed to write caches |
| `.gitlab/ci/rust.yml` | 91 | `rustup target add --toolchain 1.101.0 wasm32-wasip2` | Reviewed |
| `.gitlab/ci/integration.yml` | 47, 100 | same `rustup target add --toolchain 1.101.0 wasm32-wasip2` | Reviewed |
| `.gitlab/scripts/bootstrap-rust.sh` | 23-29 | assert `rustc 1.101.0`, then `ensure-rust-components.sh 1.101.0` | Reviewed; unit-tested by `.gitlab/tests/test_rust_bootstrap.py` |
| `.gitlab/scripts/bootstrap-msrv.sh` | 23-26 | assert `rustc 1.101.0` | Reviewed |
| `.gitlab/scripts/wasm-tools-check.py` | 217 | the `rustup target add --toolchain …` hint in its error message | Reviewed |
| `.gitlab/README.md` | 67-70 | replace the two Rust OCI digests (the validator requires the current `CI_RUST_IMAGE` digest to appear in this file) | Validator (`:5876-5882`) |
| `.gitlab/README.md` | 85, 694, 1063, 1128 | prose pins "Rust 1.96.1" and the runner example image | Validator for the stale-tag regex at `:5884`; rest reviewed |

**Candidate digests.** Resolved from the Docker Hub registry on 2027-01-02 and
recorded so the implementer can verify rather than re-derive them. The method was
validated by reproducing both committed 1.96.1 digests byte-for-byte.

| Tag | OCI index digest | Status |
|---|---|---|
| `rust:1.96.1-bookworm` | `sha256:a339861ae23e9abb272cea45dfafde21760d2ce6577a70f8a926153677902663` | committed today; reproduced |
| `rust:1.96.1-trixie` | `sha256:1f0dbad1df66647807e6952d1db85d0b2bda7606cb2139d82517e4f009967376` | committed today; reproduced |
| `rust:1.101.0-bookworm` | `sha256:2c873f08f668851095c2df73442a1a3097ba696d5a3ad46b05b52b69cf6b2e19` | candidate — **re-resolve at implementation time** |
| `rust:1.101.0-trixie` | `sha256:5acc77a1b13f4770295cabb9bec92ad15fea1f773af2e468a26af954b2fb31be` | candidate — **re-resolve at implementation time** |
| `rust:1.101.0-slim-bookworm` | `sha256:caa025454039d15b7ee1b7b546feda744fd691614fb9a9299c92b33459e0d7de` | for `ic/Dockerfile`, `ic/Dockerfile.test` and the sidecars |

Re-resolve before use: Docker Hub tags are mutable, and the validator only checks
that the README digest matches `defaults.yml`, not that either is current.

### 2.3 Configuration validation

| File | Line(s) | Change | Note |
|---|---|---|---|
| `.gitlab/scripts/validate_config.py` | 215 | `EXPECTED_RUST_VERSION = "1.101.0"` | The single source of truth for all five enforced surfaces |
| `.gitlab/scripts/validate_config.py` | 1481, 1490 | pinned cache-key literals in `ADVISORY_GATE_PINNED_VALUES` → `rust-1.101.0-…` | These literal keys must match `.rust-job`'s caches |
| `.gitlab/scripts/validate_config.py` | 5884 | **do not change blindly** — `rust:1\.9[0-6](?:\.\d+)?-bookworm` is a version-shaped stale-tag detector that will no longer match anything once the pin is 1.101.0 | Follow-up in [§7](#7-follow-ups-not-in-this-migration) |

### 2.4 Worker toolchains, daemon and sidecar images

| File | Line(s) | Change | Enforcement |
|---|---|---|---|
| `opencode4lunarwing/Dockerfile` | 244 | `--default-toolchain 1.101.0` | Validator (`:5817-5826`) |
| `opencode2.4lunarwing/Dockerfile` | 268 | `--default-toolchain 1.101.0` | Validator (`:5828-5838`) |
| `kimicode4lunarwing/Dockerfile` | 219 | `--default-toolchain 1.101.0` | Validator (`:5840-5850`) |
| `pebble4lunarwing/Dockerfile` | 5 | builder `FROM rust:1.101.0-bookworm@sha256:<new>` (currently shares the CI digest) | Reviewed; **not** validator-enforced |
| `pebble4lunarwing/Dockerfile` | 205 | `--default-toolchain 1.101.0` in the fat-toolchain profile | Reviewed |
| `ic/Dockerfile` | 10 | `FROM rust:1.101.0-slim-bookworm` | Reviewed |
| `ic/Dockerfile.test` | 12 | `FROM rust:1.101.0-slim-bookworm` | Reviewed |
| `ic/Dockerfile.worker` | 12, 51 | `FROM rust:1.101.0-bookworm`, `--default-toolchain 1.101.0` | Reviewed |
| `projects/voice-sidecar/Dockerfile` | 3 | `FROM rust:1.101.0-slim-bookworm` | Reviewed |
| `projects/ocr-sidecar/Dockerfile` | 4 | `FROM rust:1.101.0-slim-bookworm` | Reviewed |
| `lunardepth4lunarwing/Dockerfile` | — | **no change** (TypeScript worker, no Rust toolchain) | — |

Worker image rebuilds are required after the bump; each lane also carries
`ARG DEBIAN_SNAPSHOT`, which is a separate pin and is not touched.

### 2.5 Contributor documentation and agent context

| File | Line(s) | Change |
|---|---|---|
| `README.md` | 143 | "Rust 1.96.1, edition 2024" → 1.101.0 |
| `AGENTS.md` | build constraints | "Rust 2024, MSRV 1.96.1" → 1.101.0 |
| `ic/AGENTS.md` | 56 | same |
| `context7.json` | 34 | same |
| `docs/guides/CODE-CONTRIBUTION-POLICY.md` | 26 | "MSRV pinned to 1.96.1" → 1.101.0 |
| `docs/guides/{ARCHLINUX,DEBIAN,FEDORA,GENTOO,UBUNTU}_PACKAGE_LIST.md` | ~102-130 | "`ic/rust-toolchain.toml` pins Rust `1.96.1`" → 1.101.0 |
| `docs/guides/MIGRATE_IRONCLAW_TO_LUNARWING.md` | 14 | "Rust 1.96.1+ when building the release locally" → 1.101.0+ |
| `docs/ops/WORKER-CONTAINERS.md` | 2227, 4601 | "the toolchain image uses Rust 1.96.1" / "`--with-toolchains` enables Rust 1.96.1" → 1.101.0 |
| `docs/ops/WI920_MSRV_MIGRATION_SCOPE.md` | header + body | Add a note that the floor this document assumed (1.96.1) is superseded by [this plan](RUST_TOOLCHAIN_1_101_MIGRATION_PLAN.md) once approved; its per-dependency gates stay valid |
| `docs/plans/README.md` | active-plans table | Add this plan |
| `docs/ops/README.md` | planning ledger | Add a pointer to this plan |

**Do not touch.** `docs/releases/RELEASE-*.md`, `docs/ops/history/**`,
`docs/ops/wi-1243-evidence/**`, `docs/ops/AGENT_GOALS_2.2.0.0.md` and the
`docs/ops/ITEM*_TEST_TENANT_*.md` records state the toolchain as it was when they
were written. `docs/proposals/GITLAB_CI_CD_PLAN.md:75-77` deliberately says
"Historical release notes retain their original toolchain claims", and
`docs/proposals/WINGTIP_DESIGN.md:2531,3409` cite 1.96.1 as an MSRV fact in
design prose — those are historical records, not pins.

### 2.6 CI test fixtures coupled to the pin

`ci-config` runs `python3 -m unittest discover -s .gitlab/tests`, so these
fixtures fail the pipeline unless they move with the constant. Each hardcodes
`1.96.1` rather than deriving it from `config.EXPECTED_RUST_VERSION`.

| File | Line(s) | Fixture | Why it breaks |
|---|---|---|---|
| `.gitlab/tests/test_rust_bootstrap.py` | 30, 41, 44, 79-80, 82, 91, 97, 99, 103, 118-119 | rustc/rustup stubs and expected install calls | `bootstrap-rust.sh` will assert 1.101.0, so the fixture's `rustc 1.96.1` output fails the assertion and its `rustup run 1.96.1` expectations no longer match |
| `.gitlab/tests/test_goal1_ci.py` | 2223, 2225 | `BunImageTieTests` variables | `CI_PG_TLS_KEX_IMAGE` must start with `rust:{EXPECTED_RUST_VERSION}-trixie`, and that check lives in the same `validate_ci_tool_image_pins` the class asserts clean |
| `.gitlab/tests/test_goal1_ci.py` | 2717, 2721 | `TrustSensitiveImagePinTests.BASE` | `test_base_pins_produce_no_pin_errors` filters for "must declare"/"is not digest-pinned" only, so it survives — but the trixie tag check would fire for other assertions in the class |
| `.gitlab/tests/test_goal1_ci.py` | 2850, 2852 | `NodeImageTieTests` variables | same trixie-prefix check |
| `.gitlab/tests/test_goal1_ci.py` | 3005, 3007 | `DebianSnapshotTieTests` variables | same trixie-prefix check |
| `.gitlab/tests/test_goal1_ci.py` | 3676, 3686 | `CacheTrustTests` cache keys | Cosmetic unless the key literals change; update for consistency |
| `.gitlab/tests/test_tool_compile_coverage.py` | 219 | `wasm-tools-check` job script | Cosmetic; update the `--toolchain` string for consistency |
| `.gitlab/tests/test_pebble_build_inputs.py` | 705 | stub `rustup` toolchain directory `1.96.1-stub-…` | Derives a path, not a version assertion — update to keep the fixture honest |
| `.gitlab/tests/test_log_scrubber_feature_guard.py` | 28 | `ROOT_MANIFEST` fixture text | Synthetic manifest, not read from the repo — update for consistency only |

`.gitlab/tests/test_goal1_ci.py:2765` already derives its tag from
`config.EXPECTED_RUST_VERSION`; the classes above should be converted the same
way rather than re-hardcoded.

## 3. Separate decision: the toolchain bump is not a dependency upgrade

The migration changes **compiler and floor only**. It must not carry any
dependency version change, `Cargo.lock` edit, vendor refresh or `[patch]` change
in the same review. Reasons:

- `ic/vendor/` is pinned third-party source and `refresh-vendor.sh` re-resolves
  the whole closure; a lock change would make the toolchain bump and a
  dependency bump indistinguishable in a bisect or a rollback.
- Each blocked upgrade already has its own gate list in
  [`WI920_MSRV_MIGRATION_SCOPE.md`](../ops/WI920_MSRV_MIGRATION_SCOPE.md), and
  those gates are behavioural (finish-reason parity, converter fixtures,
  Wasmtime host/capability tests), not toolchain gates.
- A compiler bump is revertible by editing one constant and one toolchain file.
  A lock/vendor change is not.

See [§6](#6-separate-dependency-upgrades-and-blockers) for the specific
upgrades this unblocks and what each still needs on its own.
