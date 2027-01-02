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
*single* value through one constant, `EXPECTED_RUST_VERSION`
(`.gitlab/scripts/validate_config.py:215`). Seven comparisons against it cover
the manifest, the toolchain file, the two CI images and three worker
Dockerfiles; the MSRV image must additionally equal the primary image's tag and
digest, and the README must carry the current digest:

- `ic/Cargo.toml` `rust-version` must equal it (`validate_config.py:5808-5812`);
- `ic/rust-toolchain.toml` `channel` must equal it (`validate_config.py:5893-5901`);
- the `.rust-job` image tag's version must equal it (`validate_config.py:5855-5861`);
- the `.rust-msrv-job` image tag's version must equal it, **and** that image must
  be the same tag and digest as `.rust-job` (`validate_config.py:5863-5874`);
- the opencode, opencode2 and kimi worker Dockerfiles' `--default-toolchain`
  must equal it (`validate_config.py:5817-5850`).

There is no independent MSRV lane to move separately: `rust-msrv-check` uses
`$CI_RUST_IMAGE`, moves `ic/rust-toolchain.toml` aside and relies on the image
rustc (`.gitlab/ci/defaults.yml:144-169`, `.gitlab/ci/rust.yml:124-135`). A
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
| `ic/crates/lunarwing_common/Cargo.toml` | 5 | `rust-version = "1.101.0"` | Reviewed; no validator and no Cargo warning enforces it — verified that a workspace member with a lower `rust-version` compiles silently — so it must be changed by review to keep the declared floor honest |
| `ic/crates/lunarwing_engine/Cargo.toml` | 5 | same | Reviewed, same reason |
| `ic/crates/lunarwing_health_metrics/Cargo.toml` | 5 | same | Reviewed, same reason |
| `ic/crates/lunarwing_safety/Cargo.toml` | 5 | same | Reviewed, same reason |
| `ic/crates/lunarwing_skills/Cargo.toml` | 5 | same | Reviewed, same reason |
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

## 4. Validation matrix

The matrix is the acceptance gate for the implementation MR. Every row is a
command that must be green **on 1.101.0** before the bump merges. "Verified" marks
what was actually run on this host for this plan (2027-01-02, rustc 1.101.0
`4fe83d837`, cargo 0.102.0, x86_64-unknown-linux-gnu, 18 threads); everything
else is **untested** and must be run in the implementation MR.

### 4.1 Compatibility evidence recorded for this plan

Run from `ic/` with a scratch `CARGO_TARGET_DIR`, `--locked`, against the
committed `ic/vendor/` closure. No manifest, lock or source file was changed.

| Check | Command | Result |
|---|---|---|
| Toolchain installs with required components | `rustup toolchain install 1.101.0 --profile minimal -c clippy -c rustfmt` | **pass** |
| `rustc` / `cargo` | `rustup run 1.101.0 rustc --version` / `cargo --version` | **pass** — `rustc 1.101.0 (4fe83d837 2026-12-22)`, `cargo 1.101.0 (6b5fa4792 2026-12-16)` |
| Offline locked default check | `cargo check -j18 --locked` | **pass** (RC 0, 2m31s) |
| Baseline comparison | same command on 1.96.1 | **pass** (RC 0, 2m42s) |
| rustfmt | `cargo fmt --all -- --check` | **pass** (RC 0) |
| `rust-version` floor semantics | scratch crate with `rust-version = "1.99"` / `"1.100"` / `"1.101.0"` | 1.101.0 accepts all three; 1.96.1 rejects the first two |
| `wasm32-wasip2` std availability | stable channel manifest inspection | **available** for 1.101.0 |
| `cargo check --locked --tests --no-default-features --features postgres` | as check 2 below | **pass** (RC 0) |
| `cargo check --locked --tests --no-default-features --features libsql` | as check 3 below | **pass** (RC 0) |
| `cargo check --locked --all-features` | as check 4 below | **pass** (RC 0) |
| Clippy, all targets, all features, `-D warnings` | `cargo clippy -j18 --locked --all --benches --tests --examples --all-features -- -D warnings` | **fails** on 1.101.0 (RC 101, 18 findings), **passes** on 1.96.1 (RC 0, zero warnings) — see §4.3 |

**Warnings 1.101.0 adds that 1.96.1 does not emit.** The default `cargo check` is
warning-free on 1.96.1 and produces 25 warning lines on 1.101.0. They are new
lints, not new code problems, but the project's zero-warning policy makes them
part of this migration:

| New warning | Sites | Effect |
|---|---|---|
| `deprecated`: `Atomic::fetch_update` renamed to `try_update` | `ic/src/channels/web/sse.rs:264`, `ic/src/channels/unix_socket_repl/writer.rs:100`, `ic/src/history/activity.rs:29`, `ic/src/tools/mcp/transport.rs:46`, `ic/src/bin/lunarwing-darkirc-key-helper/unix.rs:1091` | `warn` by default; five production call sites |
| `package.homepage` is redundant with `package.repository` | `ic/Cargo.toml` and the five `ic/crates/*/Cargo.toml`, plus vendored `ic/vendor/libsignal-protocol{,-sys}` | `warn`; the vendored pair cannot be edited (pinned third-party source) |
| `unused dependency` `tokio-postgres-rustls` | `ic/Cargo.toml:68` | `warn` from `cargo::unused_dependencies`; the dependency is feature-gated behind `dep:tokio-postgres-rustls` (`:316`) and only referenced in doc comments and a local helper name in `ic/src/db/tls.rs` |

Two more `fetch_update` call sites exist in `ic/src/workspace/embedding_cache.rs:450,462`
inside a `#[cfg(test)]` module (line 229); they did not appear in the default
check and will surface under `--tests` / `--all-targets`.

The `package.homepage` warnings on `ic/vendor/libsignal-protocol{,-sys}` cannot be
fixed in-tree — those are pre-vendored path dependencies that must not be
hand-edited. The implementation must either allow that specific lint for those
crates, accept the warning, or escalate. This is a real decision, not a cleanup.

### 4.2 Required checks

Workspace and feature configurations, from `ic/`:

| # | Check | Command | Status |
|---|---|---|---|
| 1 | Default features, locked, offline | `taskset -c 0-17 cargo check -j18 --locked` | **verified pass** |
| 2 | PostgreSQL only, with tests | `taskset -c 0-17 cargo check -j18 --locked --tests --no-default-features --features postgres` | **verified pass** (RC 0) |
| 3 | libSQL only, with tests | `taskset -c 0-17 cargo check -j18 --locked --tests --no-default-features --features libsql` | **verified pass** (RC 0) |
| 4 | All features | `taskset -c 0-17 cargo check -j18 --locked --all-features` | **verified pass** (RC 0) |
| 5 | Clippy, zero warnings, all features | `taskset -c 0-17 cargo clippy -j18 --locked --all --benches --tests --examples --all-features -- -D warnings` | **verified fail** on 1.101.0, **verified pass** on 1.96.1 (§4.3) |
| 6 | rustfmt | `taskset -c 0-17 cargo fmt --all -- --check` | **verified pass** |
| 7 | Vendored/git-source integrity, cold Cargo home | `python3 ic/scripts/check-vendor-git-sources.py --offline` | untested — must run |
| 8 | Lock metadata | `taskset -c 0-17 cargo metadata --locked --no-deps --format-version 1` | untested |
| 9 | Unit tests, workspace libs | `taskset -c 0-17 cargo test -j18 --locked --workspace --lib -- --test-threads=1` | untested |
| 10 | libSQL unit tests | `taskset -c 0-17 cargo test -j18 --locked --no-default-features --features libsql --no-fail-fast -- --test-threads=1` | untested |
| 11 | libSQL + integration suites | `taskset -c 0-17 cargo test -j18 --locked --no-default-features --features libsql,integration,html-to-markdown --no-fail-fast --test e2e_thread_scheduling --test engine_v2_eager_init --test engine_v2_interrupt_ingress --test engine_v2_channel_delivery --test engine_v2_irc_wasm --test engine_v2_wasm_tool --test engine_v2_mcp_compatibility --test engine_v2_skill_selection --test engine_v2_tool_info_missions --test engine_v2_tensorzero_streaming --test html_to_markdown -- --test-threads=1` | untested |
| 12 | TLS/SSH KEX policy suites | `taskset -c 0-17 cargo test -j18 --locked --no-default-features --no-fail-fast --test tls_kex_policy --test tls_kex_reqwest --test ssh_kex_policy -- --test-threads=1 --nocapture` | untested; needs `install-ssh-kex-test-server.sh` |
| 13 | PostgreSQL integration suites | `taskset -c 0-17 cargo test -j18 --locked --no-default-features --features postgres,integration --test workspace_integration --test postgres_settings_migrations --test postgres_cron_retention --test postgres_history_pagination --test job_estimate_postgres --test kawarimi_import_index_consistency_postgres --test db_tls_kex_policy --test db_tls_kex_handshake -- --test-threads=1` | untested; needs a live PostgreSQL 18 + OpenSSL ≥ 3.5, i.e. the trixie image |
| 14 | MSRV lane | `taskset -c 0-17 cargo check --locked` with `ic/rust-toolchain.toml` moved aside, on the `rust:1.101.0-bookworm` image | untested; observational job |

Offline locked dependencies and patches (all under `ic/`, all `--locked`, all
resolved from `ic/vendor/` and `ic/patches/`):

| # | Crate | Command | Status |
|---|---|---|---|
| 15 | XMPP bridge | `cargo test -j18 --locked --manifest-path bridges/xmpp-bridge/Cargo.toml` then `cargo clippy -j18 --locked --manifest-path bridges/xmpp-bridge/Cargo.toml --all-targets -- -D warnings` | untested |
| 16 | XMPP bridge contract crate | same two commands with `--manifest-path openclaw-ports/xmpp/bridge/Cargo.toml` | untested |
| 17 | Unix-socket client | `cargo test -j18 --locked --manifest-path unix-socket-client/Cargo.toml -- --test-threads=1` then `cargo clippy -j18 --locked --manifest-path unix-socket-client/Cargo.toml --all-targets -- -D warnings` | untested |
| 18 | Standalone deliverables | `python3 .gitlab/scripts/standalone-deliverables.py` | untested |
| 19 | Sidecars (voice + OCR) | `python3 .gitlab/scripts/standalone-sidecars-check.py` | untested; needs native deps and the checked sherpa-onnx libraries |
| 20 | WASM tools (plan-driven) | `rustup target add --toolchain 1.101.0 wasm32-wasip2` then `python3 .gitlab/scripts/wasm-tools-check.py --list` and `python3 .gitlab/scripts/wasm-tools-check.py` | untested |
| 21 | WASM channel artifacts | `cargo build -j18 --locked --release --target wasm32-wasip2 --manifest-path <channels-src/xmpp \| ../lunarwing_weechat_wss/weechat_relay \| ../darkirc_channel_for_lunarwing/darkirc \| channels-src/multica \| tests/fixtures/test-echo-tool>/Cargo.toml` | untested |
| 22 | WASM channel unit tests | `cargo test -j18 --locked --lib --manifest-path <same four>/Cargo.toml -- --test-threads=1` | untested |
| 23 | Cavepony component | `cargo build -j18 --locked --release --target wasm32-wasip2 --manifest-path tools-src/cavepony/Cargo.toml` then `cargo test -j18 --locked --test wit_compat cavepony_component_actions_fit_ten_million_fuel -- --exact` | untested |

Worker builds:

| # | Check | Command | Status |
|---|---|---|---|
| 24 | Pebble worker Rust suite | `cargo test -j18 --locked --manifest-path ../pebble4lunarwing/Cargo.toml` | untested |
| 25 | Worker images rebuild | `.gitlab/scripts/build-worker-image.sh` for `pebble`, `opencode`, `opencode2`, `kimi`, `lunardepth` | untested; `lunardepth` has no Rust toolchain and is unaffected |
| 26 | Daemon and sidecar images | `docker build` of `ic/Dockerfile`, `ic/Dockerfile.test`, `ic/Dockerfile.worker`, `projects/voice-sidecar/Dockerfile`, `projects/ocr-sidecar/Dockerfile` | untested |

Configuration validation:

| # | Check | Command | Status |
|---|---|---|---|
| 27 | `ci-config` | `python3 .gitlab/scripts/validate_config.py` | untested; must pass with the new constant and digests |
| 28 | CI config unit tests | `python3 -u -m unittest discover -v -s .gitlab/tests -p 'test_*.py'` | untested; the fixtures in [§2.6](#26-ci-test-fixtures-coupled-to-the-pin) must be updated first |

### 4.3 Known blocker found by this plan: Clippy on 1.101.0

`cargo clippy -j18 --locked --all --benches --tests --examples --all-features -- -D warnings`
**fails on 1.101.0** (RC 101) with 18 distinct findings. The identical command
on 1.96.1 exits 0 with zero errors and zero warnings, so every finding below is
new or newly triggered by 1.101.0's Clippy. `rust-clippy-all` is a **blocking**
job under a zero-warning policy, so the toolchain bump cannot merge until all of
them are fixed.

| Lint | Site | Target |
|---|---|---|
| `needless_range_loop` | `ic/crates/lunarwing_skills/src/types.rs:392` | `lunarwing_skills` lib test |
| `needless_range_loop` | `ic/src/skills/mod.rs:445` | `lunarwing` lib test |
| `deprecated` — `Atomic::fetch_update` renamed to `try_update` | `ic/src/channels/web/sse.rs:264` | lib |
| `deprecated` — same | `ic/src/channels/unix_socket_repl/writer.rs:100` | lib |
| `deprecated` — same | `ic/src/history/activity.rs:29` | lib |
| `deprecated` — same | `ic/src/tools/mcp/transport.rs:46` | lib |
| `deprecated` — same | `ic/src/bin/lunarwing-darkirc-key-helper/unix.rs:1091` | bin |
| `deprecated` — same | `ic/src/workspace/embedding_cache.rs:450`, `:462` | lib test |
| `unnecessary_box_pin` | `ic/src/channels/web/sse.rs:466`, `:498`, `:499` | lib |
| `needless_bool` | `ic/src/tools/builtin/path_utils.rs:304`, `:320` | lib |
| `needless_bool` | `ic/src/tools/mcp/stdio_transport.rs:186` | lib |
| `drain_collect` | `ic/src/agent/session.rs:374` | lib |
| `question_mark` | `ic/src/channels/web/util.rs:305` | lib |
| `unnecessary_lazy_evaluations` | `ic/src/estimation/diagnostics.rs:393` | lib |
| `chunks_exact_to_as_chunks` | `ic/src/db/libsql/reflex.rs:22` | lib (libSQL feature) |

That is every `fetch_update` call site in the tree (7 of them, 5 production and
2 test-only), plus 11 other lints. Two `needless_range_loop` sites are inside
`#[cfg(test)]` modules (`ic/crates/lunarwing_skills/src/types.rs:312`,
`ic/src/skills/mod.rs:291`); they still fail the job because `--tests` lints them.

Every finding is mechanical to fix and none changes behaviour, but each is a
source edit, so the fixes must land as **separate commits before the pin change**
(step 1 of the plan) — a rollback of the pin must not revert a source fix. Note
that `panic-policy` (`ic/scripts/check_no_panics.py`) flags added `assert_eq!`
lines; rewriting the two range loops should reuse the existing assertions rather
than add new ones.

Coverage caveat: because the run failed, **benches and examples were not linted**
on 1.101.0, and the crates that depend on `lunarwing` did not get a clean pass.
More findings are possible. The implementation MR must treat a clean full run as
a precondition, not an expectation.

### 4.4 Untested areas, recorded explicitly

- **Non-x86_64 hosts.** Everything verified here ran on `x86_64-unknown-linux-gnu`.
  The `aarch64-unknown-linux-gnu` toolchain and image variants, and the arm64
  rustup tarballs referenced by the opencode/opencode2/kimi Dockerfiles, are
  untested.
- **`rust-test-postgres-integration`.** Needs PostgreSQL 18 with OpenSSL ≥ 3.5,
  which is why it alone uses the trixie image. Its `db_tls_kex_policy` and
  `db_tls_kex_handshake` suites are the reason the trixie digest must be
  re-resolved and pinned, not just the bookworm one.
- **Release builds.** No `cargo build --release` was run; the WASM, daemon,
  sidecar and worker release artifacts are untested. Per the build constraints,
  full debug builds are out of scope and were not run either.
- **`cargo deny check advisories`.** Not run. A compiler bump alone should not
  change it, but the toolchain bump and a lock change must never share a commit
  ([§3](#3-separate-decision-the-toolchain-bump-is-not-a-dependency-upgrade)).
- **macOS / launchd.** The watchdog has a launchd variant; no macOS build was
  attempted.
- **Behavioural equivalence.** A compiler bump can change codegen and optimisation
  without changing warnings. No benchmark, no tenant smoke test and no
  `mt-admin worker-smoke` run was performed. The implementation MR should run one
  test-tenant upgrade before the release tag.

## 5. Ordered implementation plan

Each step is its own commit. Steps 1–2 land **before** any pin change and are
safe on their own; step 3 is the atomic pin change; steps 4–6 are verification
and rollout. No step touches `Cargo.lock`, `ic/vendor/` or `ic/patches/`.

### Step 1 — Fix the Clippy blocker on the current toolchain (no pin change)

- Fix all 18 findings listed in
  [§4.3](#43-known-blocker-found-by-this-plan-clippy-on-11010): the two
  `needless_range_loop` sites, the seven `fetch_update` → `try_update`
  deprecations, and the eleven remaining lints. Each is mechanical; group them
  by lint so a reviewer can check each class once.
- Confirm `cargo clippy -j18 --locked --all --benches --tests --examples --all-features -- -D warnings`
  passes on **both** 1.96.1 and 1.101.0, and that `ic/scripts/check_no_panics.py`
  is satisfied.
- Merge on its own. This step is independently revertible and unblocks step 3.

### Step 2 — Make the CI test fixtures derive the version (no pin change)

- In `.gitlab/tests/test_rust_bootstrap.py`, derive the fixture rustc version and
  the `rustup run` / `component add` expectations from
  `validate_config.EXPECTED_RUST_VERSION` (or a single module-level constant) so
  the next bump needs no fixture edit.
- Do the same for the hardcoded `1.96.1` in `.gitlab/tests/test_goal1_ci.py`
  (lines 2223, 2225, 2717, 2721, 2850, 2852, 3005, 3007, 3676, 3686),
  `.gitlab/tests/test_tool_compile_coverage.py:219` and
  `.gitlab/tests/test_pebble_build_inputs.py:705`.
- Confirm `python3 -m unittest discover -s .gitlab/tests -p 'test_*.py'` passes
  **before** the constant changes, so a later failure is attributable to the pin
  and not to the fixture refactor.

### Step 3 — The atomic pin change (one commit, no other edits)

Change these together; `ci-config` fails if any single one is missed:

1. `.gitlab/scripts/validate_config.py:215` — `EXPECTED_RUST_VERSION = "1.101.0"`,
   plus the two pinned cache-key literals at `:1481` and `:1490`.
2. `ic/rust-toolchain.toml:2` — `channel = "1.101.0"`.
3. `ic/Cargo.toml:33` and the five `ic/crates/*/Cargo.toml` — `rust-version = "1.101.0"`.
4. `projects/voice-sidecar/Cargo.toml:5` — `rust-version = "1.101.0"`.
5. `.gitlab/ci/defaults.yml` — `CI_RUST_IMAGE` and `CI_PG_TLS_KEX_IMAGE` tags and
   freshly re-resolved digests ([§2.2](#22-ci-images-digests-and-cache-keys)); the
   four cache prefixes at `:127`, `:135`, `:161`, `:169`.
6. `.gitlab/ci/rust.yml:32,91` and `.gitlab/ci/integration.yml:47,100` — cache
   keys and the `rustup target add --toolchain 1.101.0 wasm32-wasip2` lines.
7. `.gitlab/scripts/bootstrap-rust.sh:23-29` and `.gitlab/scripts/bootstrap-msrv.sh:23-26`
   — the asserted rustc version and the `ensure-rust-components.sh` argument.
8. `.gitlab/scripts/wasm-tools-check.py:217` — the error-message hint.
9. Worker Dockerfiles — `opencode4lunarwing/Dockerfile:244`,
   `opencode2.4lunarwing/Dockerfile:268`, `kimicode4lunarwing/Dockerfile:219`.
10. `.gitlab/README.md` — both Rust OCI digests, the prose pins (`:85`, `:694`,
    `:1063`) and the runner example image (`:1128`).

### Step 4 — Images and docs (may be the same MR, separate commits)

- `ic/Dockerfile:10`, `ic/Dockerfile.test:12`, `ic/Dockerfile.worker:12,51`,
  `projects/voice-sidecar/Dockerfile:3`, `projects/ocr-sidecar/Dockerfile:4`,
  `pebble4lunarwing/Dockerfile:5,205`.
- Contributor and agent docs from [§2.5](#25-contributor-documentation-and-agent-context):
  `README.md:143`, `AGENTS.md`, `ic/AGENTS.md:56`, `context7.json:34`,
  `docs/guides/CODE-CONTRIBUTION-POLICY.md:26`, the five `*_PACKAGE_LIST.md`
  files, `docs/guides/MIGRATE_IRONCLAW_TO_LUNARWING.md:14`,
  `docs/ops/WORKER-CONTAINERS.md:2227,4601`, and a supersession note on
  `docs/ops/WI920_MSRV_MIGRATION_SCOPE.md`.
- Add this plan to `docs/plans/README.md` and a pointer in `docs/ops/README.md`.

### Step 5 — Verification

Run the full matrix in [§4.2](#42-required-checks) (checks 1–28) on the branch.
The four that gate the merge are:

- `python3 .gitlab/scripts/validate_config.py` plus the `.gitlab/tests` suite;
- `cargo clippy -j18 --locked --all --benches --tests --examples --all-features -- -D warnings`;
- `cargo check -j18 --locked` for default, PostgreSQL, libSQL and all-features;
- `python3 ic/scripts/check-vendor-git-sources.py --offline`.

Resolve the three new warning classes from [§4.1](#41-compatibility-evidence-recorded-for-this-plan)
or record an explicit, reviewed decision for each. In particular decide what to do
about `package.homepage` on the vendored `libsignal-protocol{,-sys}` manifests,
which cannot be edited.

### Step 6 — Rollout

- Rebuild every worker, daemon and sidecar image from [§2.4](#24-worker-toolchains-daemon-and-sidecar-images).
- Run one test-tenant upgrade through `ic/scripts/lunarwing-mt-admin.sh` and a
  `mt-admin worker-smoke <tenant>` before the release tag.
- Record the results, including the untested areas from
  [§4.4](#44-untested-areas-recorded-explicitly), in the MR and in the 2.2.8.0
  release notes.

### Rollback

The bump is designed to be revertible by reverting the step 3 commit, because it
touches no lock, vendor or source file:

1. Revert step 3 (and step 4 if it landed) — one `git revert` restores the
   constant, toolchain file, manifests, CI images, cache keys, bootstrap asserts
   and worker Dockerfile pins together. A partial revert fails `ci-config`.
2. Rebuild the affected images; the old 1.96.1 images remain pullable by digest.
3. Step 1 and step 2 can stay: both are correct on 1.96.1 and are not part of the
   rollback.

Rollback costs a full CI cache miss (the cache prefixes are versioned), so a
revert mid-release means a slow pipeline, not a broken one. Anything that
re-resolves `Cargo.lock` or refreshes `ic/vendor/` is **not** covered by this
rollback — which is why [§3](#3-separate-decision-the-toolchain-bump-is-not-a-dependency-upgrade)
forbids it in this migration.

## 6. Separate dependency upgrades and blockers

Each of these is now *unblocked by the floor* but is **not** part of this
migration. Each keeps the gates already written for it in
[`WI920_MSRV_MIGRATION_SCOPE.md`](../ops/WI920_MSRV_MIGRATION_SCOPE.md).

| Dependency | Locked | Candidate | Floor | Still required, independent of the toolchain |
|---|---|---|---|---|
| `html-to-markdown-rs` | 3.19.1 | 3.24.0 / 4.3.1 | 1.99 | Its own work item. The 3.20.0+ switch to `astral-html` is a parser change: run `ic/tests/html_to_markdown.rs` and the converter unit tests for article extraction, error handling and feature-disabled passthrough. Do not disable the default `html-to-markdown` feature to claim the `astral-tl` unmaintained notice (RUSTSEC-2026-0444) cleared; require no `astral-tl` entries in either lock root and a clean `cargo tree --locked --all-features --target all` |
| `rig-core` | 0.40.0 + WI#292 vendor patch | 0.48.0 | 1.97.1 | Its own work item. Finish-reason parity matrix against 0.40.0 (blocking with and without tools, streaming, `stop`/`length`/`tool_calls`/`content_filter`, missing/empty and unfamiliar reasons, the usage-only trailing frame) before touching the vendor pin. Keep the patch and the `refresh-vendor.sh` marker contract in step until parity is proven; the local patch and API compatibility need independent review |
| `astral-html` | not locked | 0.0.4 | 1.97 | Pulled in only by `html-to-markdown-rs` ≥ 3.20.0; no separate work |
| `wasmtime` / `wasmtime-wasi` | 48.0.10 (landed by WI#936) | — | 1.95.0 | No toolchain dependency. Its gates (cache patch rebase, `WasmtimeSecurityFloorTests`, host capability tests) are unrelated to this bump |

**Blockers for the toolchain migration itself:**

1. **Clippy on 1.101.0** — 18 findings, listed in
   [§4.3](#43-known-blocker-found-by-this-plan-clippy-on-11010), fail the blocking
   `rust-clippy-all` job; the same command is clean on 1.96.1. Fixed by step 1 of
   the plan. Further findings are possible: benches and examples were not linted
   because the run failed first.
2. **Three new warning classes** ([§4.1](#41-compatibility-evidence-recorded-for-this-plan))
   under a zero-warning policy, including one that cannot be fixed in-tree
   (`package.homepage` on vendored `libsignal-protocol{,-sys}`).
3. **Mutable image tags** — the digests in [§2.2](#22-ci-images-digests-and-cache-keys)
   must be re-resolved at implementation time.
4. **No approval yet** — the pins in [§1](#1-recommendation) are a
   recommendation. This item does not change them.

## 7. Follow-ups not in this migration

- **Stale Rust tag detector.** `.gitlab/scripts/validate_config.py:5884` matches
  `rust:1\.9[0-6](?:\.\d+)?-bookworm`. Once the pin is 1.101.0 it matches nothing,
  so a stale bookworm tag in `.gitlab/README.md` would go undetected. Replace the
  version-shaped regex with a comparison against the current tag, or extend it to
  cover the 1.10x series.
- **`rust-msrv-check` stays observational.** Its removal condition
  (`.gitlab/ci/rust.yml:121-123`, `.gitlab/README.md:1063`) is unchanged: block it
  once the declared MSRV is confirmed green. This migration does not discharge
  that condition, because a passing MSRV check on 1.101.0 says nothing about the
  previous floor.
- **Split pins, if wanted.** A release compiler above the declared MSRV needs a
  second validator constant, a separate MSRV image variable and digest, a
  reworked `.rust-msrv-job` bootstrap and a separate cache namespace
  ([§1.1](#11-why-the-two-pins-move-together)). Own work item.
- **`package.homepage` on vendored crates.** A repo-wide policy decision, since
  `ic/vendor/` must not be hand-edited.
- **Version-deriving CI fixtures.** Step 2 removes the hardcoded `1.96.1` from
  `.gitlab/tests/`; any fixture added later should derive the constant too.
