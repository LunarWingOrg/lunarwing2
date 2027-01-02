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
