# LunarWing patch: advisory-fixed zstd for Wasmtime's compilation cache

Base: crates.io `wasmtime-internal-cache` 48.0.12, copied without source
changes. The upstream crate archive SHA-256 is
`25099a61a98a8bcab41fb1a99ac06aba48138364831b22e71c22d0c822353ac5`.

Change: the normalized `Cargo.toml` requires `zstd = "0.14.3"` instead of
`zstd = "0.13.0"`. The v2.2.1.0 sweep resolved this to `zstd` 0.14.4 with
`zstd-safe` 8.3.0 (the requirement is a caret range, so later 0.14.x clears
the floor), and it addresses the advisories
reported in master pipeline 6502 (RUSTSEC-2026-0391 and RUSTSEC-2026-0395
through RUSTSEC-2026-0406). Wasmtime 36, current newer releases, and upstream
`main` still required `zstd = "0.13.0"` when this patch was introduced on
2026-10-26; Wasmtime 48.0.10 still has that requirement, so a normal lockfile
update cannot select the fixed implementation. The 2026-10-30 rebase kept
this patch selected alongside the Wasmtime 36.0.20 fix for
RUSTSEC-2026-0424 (WI#524); it does not restore the old zstd acceptance.

The 2026-11-19 rebase (WI#767, v2.2.1.0 crate sweep) moves the base to
36.0.21 after `cargo update` took Wasmtime from 36.0.20 to 36.0.21. The patch
is pinned to the exact crate version, so leaving it at 36.0.20 made Cargo
silently drop the override and the locks fell back to `zstd` 0.13.5 /
`zstd-safe` 7.4.1. `src/` is byte-identical between 36.0.20 and 36.0.21, so
only the version and the `LICENSE` copy change; the `zstd` requirement stays
at 0.14.3 (resolving to 0.14.4 / zstd-safe 8.3.0, which remains advisory-clear).
Wasmtime 36.0.21 sits outside the WI#524 `deny.toml` ban
`wasmtime >=36.0.0, <36.0.20`, which exists to block downgrades below the
36.0.20 fix for RUSTSEC-2026-0424.

The 2026-11-20 rebase moves the base to 36.0.23 with the Wasmtime bump for
RUSTSEC-2026-0587 (a WASI filesystem sandbox escape on Windows in
`wasmtime-wasi`, fixed in 36.0.22). 36.0.23 is 36.0.22 plus a fix to
upstream's release workflow; apart from version numbers and the release
notes, nothing else differs between the two tags.

The 2026-11-29 rebase (WI#936) moves the base to 48.0.10 for the LTS
migration. This is a real source rebase, not just a version bump: the 48
cache adds `wasmtime-environ` (for `error::Result` and the crate prelude),
splits some configuration code into `src/config/`, and upstream's tests moved
alongside it. `Cargo.toml.orig` is copied from the 48.0.10 archive unchanged
as provenance; the normalized `Cargo.toml` that Cargo actually uses for this
path dependency keeps upstream's dependencies except for the `zstd`
requirement, which stays at 0.14.3.

The 2026-12-05 rebase (WI#1048) moves the base to 48.0.11 for the 14-advisory
RUSTSEC-2026-0633..-0648 batch. `src/`, `tests/` and `build.rs` are
byte-identical between 48.0.10 and 48.0.11, so only the version lines and the
`=48.0.11` pin on `wasmtime-environ` change; the `zstd` requirement stays at
0.14.3 (resolving to 0.14.5 / zstd-safe 8.4.0, which remains advisory-clear).

The 2026-12-18 rebase (WI#1220) moves the base to 48.0.12 for the
three-advisory RUSTSEC-2026-0691..-0693 batch. `src/`, `tests/` and `build.rs`
are byte-identical between 48.0.11 and 48.0.12, so only the version line and
the `=48.0.12` pin on `wasmtime-environ` change; upstream still requires
`zstd = "0.13.0"`, so the patched `zstd = "0.14.3"` requirement stays
(resolving to 0.14.5 / zstd-safe 8.4.0, which remains advisory-clear).

The cache crate still uses only `zstd::encode_all`, `zstd::decode_all`, and
`zstd::DEFAULT_COMPRESSION_LEVEL`; all three APIs are present with the same
signatures in zstd 0.14.3.

Remove this patch when the selected Wasmtime release natively accepts a
zstd/zstd-safe version clear of these advisories.
