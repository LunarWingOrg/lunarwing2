# LunarWing patch: negotiated-TLS-KEX telemetry on reqwest's `TlsInfo`

Base: crates.io `reqwest` 0.13.6, copied without other source changes
(`ic/vendor/reqwest` at the same version is the pristine re-apply base).

- Archive SHA-256: `0e0653e9e1f72c9407e6ce9b60f1b71b1a8a1d73ad6ba82a8060205ac785ebe6`
  (matches the crates.io index entry for 0.13.6).
- Upstream revision (`Cargo.toml.orig` / `.cargo_vcs_info.json`): `a2c30e4c23248aff9177afd8a5e82ea5f5153c4c`.
- Pristine base file SHA-256 for `.cargo_vcs_info.json`:
  `8c715831b527d17239a671531e3792e311ca1263ed7465d017b555f9705f1e02`.
- All 47 pristine base files verified byte-for-byte against the archive on
  2027-01-02 (WI#1355); `ic/vendor/reqwest/.cargo-checksum.json` carries the
  per-file hashes plus the archive checksum under `package`.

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

Two files differ from the pristine 0.13.6 tree; nothing else is touched.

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

No public reqwest item is removed or renamed; the change is additive.

### WI#1325 proxy matcher cleanup — retired, now upstream

The 0.13.5 patch also carried WI#1325: the four
`matcher::Matcher::builder()...build()` calls became `build_lossy()`, because
`MatcherBuilder::build()` is deprecated in hyper-util 0.1.23 and its
implementation is exactly `self.build_lossy()`.

Upstream 0.13.6 supersedes that hunk and this patch no longer touches
`src/proxy.rs` (it is byte-identical to the pristine base). 0.13.6 raises its
`hyper-util` floor to 0.1.23 and reworks proxy handling on top of it:

- The three explicit-proxy builders in `Proxy::into_matcher()` now use
  `build_strict().map_err(crate::error::builder)?`, so an unsupported
  explicit proxy URL fails `ClientBuilder::build()` instead of being
  silently dropped.
- `into_matcher()` returns `crate::Result<Matcher>`; `ClientBuilder::proxy()`
  records the error in `config.error` for `build()` to return.
- The system-proxy fallback in `ProxyMatcher::system()` gained the
  `no_proxy` exclusion and uses `build_lossy()`.

Behaviour therefore changes for LunarWing relative to 0.13.5: a proxy that
0.13.5 accepted and quietly ignored now fails client construction with a
builder error. No LunarWing call site passes an unsupported explicit proxy
scheme, so the daemon and the XMPP bridge are unaffected; the stricter
failure is the upstream intent.

## Upstream 0.13.5 → 0.13.6 deltas

Recorded so a future bump can tell upstream changes from LunarWing ones. The
twelve `TlsInfoFactory` impls and `src/tls.rs` are byte-identical between the
two versions, which is why the telemetry hunks re-applied unchanged.

- **Read timeout** (`src/async_impl/body.rs`): `ReadTimeoutBody` tracks an
  `armed` flag instead of recomputing an unused `now() + timeout` deadline on
  every poll, and arms a fresh `tokio::time::sleep(timeout)` only when it is
  not already armed; a ready frame disarms it. Both versions already restarted
  the deadline after every chunk, so the per-chunk stall contract LunarWing
  relies on is unchanged; 0.13.6 just stops re-arming a sleep that has already
  fired. `src/blocking/body.rs` separately distinguishes a body-read error
  from a request that finished early (`BodySendError`).
- **Retries** (`src/retry.rs`): `clone_request()` no longer short-circuits on
  `retry_cnt > 0 && !scope.applies_to(req)`, so the retry scope is evaluated
  on every attempt.
- **Proxy handling** (`src/proxy.rs`, `src/async_impl/client.rs`,
  `src/connect.rs`, `src/error.rs`): as above, plus local transports
  (unix socket / named pipe) disable proxies in `ClientBuilder::build()`
  before the connector shares the list, proxy connect failures surface as
  `connect::ProxyError` with a new `Error::proxy_url()` accessor (credentials
  redacted), and `hyper_tls`/`hyper_rustls` connectors propagate the proxy
  endpoint through `proxy_connect()`.
- **Multipart** (`src/async_impl/multipart.rs`): quoted `name`/`filename`
  values are escaped by a shared `write_quoted_value()` (`\` and `"` are
  backslash-escaped, CR/LF percent-encoded as `%0D`/`%0A`), and extended
  `name*` values additionally escape `;` and `\`.
- **Other**: new `ClientBuilder` options (`tcp_linger`,
  `http2_header_table_size`, `http2_max_concurrent_streams`), `Accepts::none()`,
  and `hickory-dns` no longer pulls `once_cell`.
- **Manifest floors**: `hyper-util` 0.1.12 → 0.1.23, `tower-http` 0.6.8 →
  0.7.1, `h3` 0.0.8 → 0.0.9, `h3-quinn` 0.0.10 → 0.0.12, `base64` gains an
  explicit `std` feature with default features off. The `tower-http` floor is
  what re-points reqwest's edge to `tower-http 0.7.1` in both lock roots.

## Refreshing

Upstream bumps lose this patch. Re-apply the edits onto the new sources,
keep this file, and commit both together with the lockfile change. The
pristine vendor copy (`ic/vendor/reqwest`) is deliberately kept by the
`refresh-vendor.sh` set check as the re-apply base; that script warns when its
version and this directory's version drift apart. Vendored in-place patching
is not used here, so `vendor-artifact-guard.sh` does not need a case for it.

Verify the new base before trusting it: the archive SHA-256 must match the
crates.io index entry, and every file hash in the regenerated
`ic/vendor/reqwest/.cargo-checksum.json` must match the archive contents.
