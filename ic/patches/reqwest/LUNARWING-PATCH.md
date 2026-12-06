# LunarWing local patch — reqwest 0.13.5

This directory is a full copy of vendored `reqwest 0.13.5` (`vendor/reqwest`)
selected with a `[patch.crates-io]` entry in `ic/Cargo.toml` and
`ic/bridges/xmpp-bridge/Cargo.toml`. Path patches are not vendored, so
`scripts/refresh-vendor.sh` needs no case for it.

## Why

WI#1073: `LUNARWING_TLS_KEX_POLICY` was advertised but inert on the outbound
HTTPS path. Enforcing the policy is straightforward (install the policy
provider as the process default). *Observing* the result was not: reqwest's
`TlsInfo` carried only the peer certificate and the TLS version, and rustls
0.23.48 keeps `negotiated_key_exchange_group()` on `CommonState` with no reqwest
accessor, so nothing could classify or log a completed handshake.

## Changed lines

- `src/tls.rs` — `TlsInfo` gains two `pub(crate)` fields, `key_exchange_group`
  and `cipher_suite`; two public getters of the same names return `Option<&str>`
  (algorithm names only, no bytes); the struct derives `Default` so the
  non-rustls backends do not repeat the new fields.
- `src/connect.rs` — one helper, `tls_info_from_rustls_conn(&rustls::CommonState)`,
  fills the two fields from `negotiated_key_exchange_group()` and
  `negotiated_cipher_suite()` via their `Debug` names. Every rustls
  `TlsInfoFactory` impl now delegates to it; the native-tls impls keep their
  existing behaviour and take the new fields from `Default`.

No public reqwest API is removed or renamed, so the patch is additive.

## Refreshing

Upstream bumps (and delete-on-regenerate) lose this patch. Re-apply the two
edits on the new sources, keep this file, and commit both together with the
lockfile change. Vendored in-place patching is not used here, so
`vendor-artifact-guard.sh` does not track this directory.
