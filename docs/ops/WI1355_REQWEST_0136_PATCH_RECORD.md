# WI#1355 — patched reqwest 0.13.5 → 0.13.6 (daemon and XMPP bridge)

Evidence record for [work item #1355](https://git.lunarwing.org/lunarwing/lunarwing2/-/work_items/1355).
Recorded 2027-01-02 on the dev/test rig. **This record authorizes nothing:** it
records what was verified for the patch bump. Deployment and tenant rollout stay
outside this item.

## Run identity

| Field | Value |
|---|---|
| Branch | `aj/kimi-wi1355-20270102-0700` |
| Base | `0b6d8d870` (`aragents/kimil00p/v2.2.7.0`) |
| Toolchain | `cargo 1.96.1 (356927216 2026-06-26)`, `rustc 1.96.1 (31fca3adb 2026-06-26)` |
| Host | Linux 6.18.54-2-lts, x86_64, 12 cores (`taskset -c 0-11`, `-j12`) |
| Cargo context | offline, vendored sources only (`ic/.cargo/config.toml`), `--locked` everywhere |

## What changed

| Area | Change |
|---|---|
| `ic/patches/reqwest/` | Base replaced with the pristine crates.io reqwest 0.13.6 archive; WI#1073 negotiated-KEX/cipher telemetry re-applied on `src/tls.rs` and `src/connect.rs`. `src/proxy.rs` is no longer patched. |
| `ic/vendor/reqwest/` | Pristine re-apply base refreshed to 0.13.6 with a regenerated `.cargo-checksum.json`. Not compiled — reqwest resolves from `ic/patches/reqwest`. |
| `ic/Cargo.lock`, `ic/bridges/xmpp-bridge/Cargo.lock` | reqwest `0.13.5` → `0.13.6`; reqwest's `tower-http` edge `0.6.11` → `0.7.1`; the now-unreferenced `tower-http 0.6.11` package removed. |
| `ic/patches/reqwest/LUNARWING-PATCH.md` | Rewritten for the 0.13.6 base: provenance, remaining hunks, retired WI#1325 hunk, upstream deltas, refresh procedure. |
| `docs/security/crypto-inventory.md`, `ic/patches/eventsource-stream/LUNARWING-PATCH.md` | Live version references updated to 0.13.6. |

### WI#1325 proxy matcher cleanup — checked against upstream, retired

0.13.6 raises its `hyper-util` floor to 0.1.23 and supersedes the WI#1325 hunk
upstream, so `src/proxy.rs` is byte-identical to the pristine base. The three
explicit-proxy builders now use `build_strict()` and `Proxy::into_matcher()`
returns `crate::Result<Matcher>`, so an unsupported explicit proxy URL fails
`ClientBuilder::build()` instead of being silently dropped. The system-proxy
fallback gained the `no_proxy` exclusion and uses `build_lossy()`.

Behaviour change relative to 0.13.5: a proxy URL with an unsupported scheme
(e.g. `ftp://`) used to be accepted and quietly ignored; it now fails client
construction with a builder error. No LunarWing call site constructs such a
proxy (see "Proxy behaviour" below), so the daemon and bridge are unaffected.

## Pristine base verification

| Check | Result |
|---|---|
| Archive SHA-256 | `0e0653e9e1f72c9407e6ce9b60f1b71b1a8a1d73ad6ba82a8060205ac785ebe6` — matches the crates.io index entry for 0.13.6 (`yanked = false`) |
| Upstream revision | `a2c30e4c23248aff9177afd8a5e82ea5f5153c4c` (`.cargo_vcs_info.json`) |
| File set | 47 files; every one verified byte-for-byte against the archive, on disk and in `.cargo-checksum.json` |
| Patch vs base | `diff -rq ic/vendor/reqwest ic/patches/reqwest` reports exactly `src/connect.rs` and `src/tls.rs` (plus the patch doc and `Cargo.lock`) |
| `refresh-vendor.sh` version comparison (lines 167-187) | `patch=0.13.6 vendor=0.13.6` — no warning emitted |
| `refresh-vendor.sh` set check | reqwest exempt; 1147 vendor dirs, **no strays** |

`vendor/tower-http-0.6.11/` is deliberately left in place: it is a superseded
version of a crate still locked at other versions, and `--prune-version`
requires an explicit reviewed invocation. Removing it is not needed for this
item.

## Lock resolution — both roots, offline

| Root | Command | Result |
|---|---|---|
| Daemon | `cargo metadata --offline --locked` | exit 0; `reqwest 0.13.6` from `ic/patches/reqwest/Cargo.toml` (path), `tower-http 0.7.1` |
| XMPP bridge | `cargo metadata --offline --locked --manifest-path bridges/xmpp-bridge/Cargo.toml` | exit 0; same |

Vendor coverage re-checked across every tracked lock under `ic/`: 938 locked
registry/git packages, **0 missing** from `ic/vendor/`.

The locks were edited surgically rather than re-resolved. A full
`cargo metadata` re-resolve churned unrelated pins (`socket2 0.6.7` → `0.5.10`
for `quinn`/`quinn-udp`, `windows-sys 0.61.2` → `0.59.0`, `getrandom 0.4.4` →
`0.3.4`), which `refresh-vendor.sh` forbids ("fix the locks, do not re-resolve").
The committed diff touches only the reqwest version, its `tower-http` edge, the
`tower-http 0.7.1` dependency list and the removed `tower-http 0.6.11` package.

## Compile — both roots

| Root | Command | Result |
|---|---|---|
| Daemon | `cargo check --offline --locked -j12` | `DAEMON_EXIT=0`, no warnings from `patches/reqwest` |
| XMPP bridge | `cargo check --offline --locked -j12 --manifest-path bridges/xmpp-bridge/Cargo.toml` | `BRIDGE_EXIT=0`, no warnings from `patches/reqwest` |

## Tests

All runs used `--offline --locked --no-default-features` (the CI
`rust-test-kex-policy` feature set), `-j12`, `--test-threads=1`.

| Suite | Command | Result |
|---|---|---|
| TLS KEX telemetry (`ic/src/net/tls_kex.rs`) | `cargo test --lib net::tls_kex` | **27 passed, 0 failed** |
| MCP gateway data plane (`ic/src/tools/mcp/gateway_control.rs`) | `cargo test --lib gateway_control` | **18 passed, 0 failed** |
| reqwest handshake (`ic/tests/tls_kex_reqwest.rs`) | `cargo test --test tls_kex_reqwest` | **4 passed, 0 failed** |
| Proxy behaviour (all `--lib` cases matching `proxy`) | `cargo test --lib proxy` | **124 passed, 0 failed** |

Policy enforcement and algorithm-only logging are preserved: the telemetry suite
still logs `group=X25519MLKEM768 cipher_suite="TLS13_AES_256_GCM_SHA384"`
(algorithm names only, no key material) and
`a_missing_tls_info_logs_nothing_under_the_observation_contract` and
`telemetry_logs_algorithm_names_only` both pass.

### Active streams and stalled reads (acceptance criterion 4)

0.13.6 reworks `ReadTimeoutBody`: an `armed` flag replaces the per-poll
`now() + timeout` deadline, the sleep is armed only when not already armed, and
a ready frame disarms it. Both versions already restarted the deadline after
every chunk, so the per-chunk stall contract the gateway relies on is
unchanged. Verified:

| Case | Result |
|---|---|
| `data_plane_stalled_upstream_is_cut_by_read_timeout` | pass — an upstream that sends one event then goes silent is still cut at the 200 ms read deadline |
| `data_plane_streams_sse_and_forwards_response_headers` | pass — active SSE stream |
| `data_plane_sse_streams_past_buffered_body_cap` | pass — 4.6 MiB across nine events, no cumulative lifetime cap severs a progressing stream |
| `data_plane_post_sse_streams_without_method_gate` | pass |
| `data_plane_downstream_disconnect_cancels_upstream_stream` | pass |
| `data_plane_stream_quota_does_not_starve_transient_posts` | pass |
| `data_plane_request_body_timeout_releases_transient_capacity` | pass |

Production budgets are unchanged: `DEFAULT_OVERALL_TIMEOUT` 30 s,
`DEFAULT_STREAM_READ_TIMEOUT` 300 s (per-read stall, resets on every chunk).

### Multipart uploads

0.13.6 changes multipart header encoding: quoted `name`/`filename` values go
through a shared `write_quoted_value()` (`\` and `"` backslash-escaped, CR/LF
percent-encoded as `%0D`/`%0A`), and extended `name*` values additionally
escape `;` and `\`.

| Caller | Filename / field names | Exposure |
|---|---|---|
| `ic/src/llm/transcription/openai.rs` | `audio.{ogg,mp3,mp4,wav,webm,flac,m4a}`; fields `model`, `response_format`, `file` | None — fixed ASCII names, no quotes, backslashes or CR/LF |
| `ic/src/tools/builtin/image_edit.rs` | `image`; fields `model`, `prompt`, `response_format` | None — fixed ASCII names |

`rig_multipart_and_unary_handshakes_use_one_policy_verdict` passes: a real
multipart request completes a handshake and reports one policy verdict. That
case asserts the handshake outcome, not the encoded header bytes; byte-level
multipart encoding is covered by reqwest's own in-crate unit tests, which this
patch tree carries unchanged from upstream.

### Proxy behaviour

| Case | Result |
|---|---|
| `tools::builtin::skill_tools::tests::skill_client_bypasses_a_configured_proxy` | pass |
| `tools::wasm::http_security::tests::vetted_client_bypasses_a_configured_proxy` | pass |

Both construct `reqwest::Proxy::http("http://127.0.0.1:1")` — a supported
scheme, so `build_strict()` accepts it — and prove the client bypasses it. The
only two `reqwest::Proxy` constructions in the tree are these tests; every
production client calls `.no_proxy()`. `ic/Cargo.toml` requests reqwest with
`default-features = false` and does not list `system-proxy`, so automatic
system-proxy discovery is off and the stricter `build_strict()` path is never
reached from configuration or environment.

### Retry handling

0.13.6 changes `retry::clone_request()` to drop the
`retry_cnt > 0 && !scope.applies_to(req)` short-circuit, so the retry scope is
evaluated on every attempt.

**No LunarWing code path is affected.** Neither the daemon nor the XMPP bridge
installs a reqwest retry policy: there is no `reqwest::retry`, `retry::Builder`
or `ClientBuilder::retry(` call anywhere under `ic/src`, `ic/tests` or
`ic/crates`. Vendored `rig-core` has its own SSE retry policy
(`ic/vendor/rig-core/src/http_client/sse.rs`) that does not use reqwest's.
`ic/src/llm/retry.rs` is LunarWing's own layer, also independent. So the change
is inert here, and no retry test was added for it.

## Dependency advisory check

`bash .gitlab/scripts/cargo-deny-check.sh` (unvendored context, so the crates.io
index is really consulted and `yanked = "deny"` is enforced):

```
advisories ok, bans ok, licenses ok, sources ok
advisory-db commit: 4aa6f0f063d6bc82de71ffb96c2e6ac5477029e2 (2027-01-01)
DENY_EXIT=0
```

Two pre-existing `warning` diagnostics are unrelated to this change:
`unmatched-source` for the `monty.git` allow entry and `unused-wrapper` for
`heapless`/`postcard`. Neither is an error and neither touches reqwest.

## Not done in this item

- `cargo deny check advisories` over the bridge lock root on its own (the
  wrapper audits the `ic` workspace graph only; the bridge shares the same
  patched reqwest and `tower-http 0.7.1`).
- `cargo clippy` over the whole workspace (no first-party Rust source changed;
  `cargo check` is clean for both roots).
- Removal of the superseded `ic/vendor/tower-http-0.6.11/` directory.
- The `projects/ocr-sidecar` root still pins registry reqwest **0.13.5**
  (`projects/ocr-sidecar/Cargo.lock`); it is outside the `ic/` vendoring
  boundary and out of scope per the work item ("keep unrelated lock roots out
  of scope"). `pebble`/`pebble4lunarwing` pin 0.12.28 and are likewise untouched.
