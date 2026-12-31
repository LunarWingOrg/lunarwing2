# LunarWing patch: negotiated-TLS-KEX telemetry on reqwest's `TlsInfo` and proxy matcher cleanup

Base: crates.io `reqwest` 0.13.5, copied without other source changes
(`ic/vendor/reqwest` at the same version is the pristine re-apply base; its
`.cargo_vcs_info.json` SHA-256 is
`dbafdf8a7d169124d6e1a995ad00745d0e78324d96ecee0472333a6956d61fa9`).

Selected with `[patch.crates-io]` in `ic/Cargo.toml` **and**
`ic/bridges/xmpp-bridge/Cargo.toml`, the two lock roots that resolve reqwest.

## Why

WI#1073. `LUNARWING_TLS_KEX_POLICY` was advertised but inert on the outbound
HTTPS path. Enforcing the policy is simple (install the policy provider as the
process default, which `ic/src/net/tls_kex.rs::activate()` now does at
startup), but *observing* the result was not: `TlsInfo` carried only the peer
certificate and the TLS version, and rustls 0.23.48 keeps
`negotiated_key_exchange_group()` on `CommonState` with no reqwest accessor, so
nothing could classify or log a completed handshake. Rustls offers no
extension point for a caller to read the connection either, so a `[patch]` is
the smallest place to add two getters.

## Changed lines

- `src/tls.rs`
  - `TlsInfo` gains two `pub(crate)` fields, `key_exchange_group` and
    `cipher_suite`, and derives `Default`.
  - Public getters `key_exchange_group()` and `cipher_suite()` return the
    names as `Option<&str>`; algorithm names only, never key material.
  - Public `with_negotiated()` sets both in one call. The fields are crate
    private (the connector fills them), so a downstream test or a synthetic
    row needs a constructor.
- `src/connect.rs`
  - One helper, `tls_info_from_rustls_conn(&rustls::CommonState)`, copies the
    peer certificate and version as before and additionally formats
    `negotiated_key_exchange_group()` and `negotiated_cipher_suite()` with
    their `Debug` names.
  - Every rustls `TlsInfoFactory` impl delegates to it. The six native-tls
    impls keep their behaviour and take the two new fields from `Default`.
- `src/proxy.rs`
  - WI#1325: the four `matcher::Matcher::builder()...build()` calls (lines
    385, 396, 407 and 791 in the unpatched tree) become `build_lossy()`.
    `MatcherBuilder::build()` is deprecated in hyper-util 0.1.23 and its
    implementation is exactly `self.build_lossy()`, so behaviour and error
    handling are unchanged.

No public reqwest item is removed or renamed; the change is additive.

## Refreshing

Upstream bumps lose this patch. Re-apply the edits onto the new sources,
keep this file, and commit both together with the lockfile change. The
pristine vendor copy (`ic/vendor/reqwest`) is deliberately kept by the
`refresh-vendor.sh` set check as the re-apply base; that script warns when its
version and this directory's version drift apart. Vendored in-place patching
is not used here, so `vendor-artifact-guard.sh` does not need a case for it.
