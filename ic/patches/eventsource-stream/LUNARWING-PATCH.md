# LunarWing patch: correct byte offset when skipping a leading UTF-8 BOM

Base: crates.io `eventsource-stream` 0.2.3, copied without other source changes
(`ic/vendor/eventsource-stream` at the same version is the pristine re-apply
base; the archive's SHA-256 is
`74fef4569247a5f429d9156b9d0a2599914385dd189c539334c625d8099d90ab` and its
`.cargo_vcs_info.json` git sha1 is
`3d46f1c758f9ee4681e9da0427556d24c53f9c01`).

Selected with `[patch.crates-io]` in `ic/Cargo.toml` **and**
`ic/bridges/xmpp-bridge/Cargo.toml`, the two lock roots that resolve
`eventsource-stream` (via `lunarwing -> rig-core 0.40.0 -> eventsource-stream
0.2.3`).

## Why

WI#1301 / RUSTSEC-2026-0733 (filed 2026-01-25, `denial-of-service`). The
advisory declares `patched = []` and `unaffected = ["< 0.2.0"]`, so no
published release carries a fix and the only unaffected range lies below
`rig-core 0.40.0`'s `eventsource-stream = "0.2.3"` requirement. `EventStream`
strips a leading U+FEFF BYTE ORDER MARK by slicing the first chunk at byte
index 1. U+FEFF is three bytes in UTF-8, so the slice does not land on a
character boundary and the call panics:

```text
start byte index 1 is not a char boundary; it is inside '\u{feff}' (bytes 0..3 of string)
```

Any stream whose first bytes are `EF BB BF` triggers it, and the event stream
format allows a leading byte order mark, so such a stream is valid. The
advisory's own workaround — "remove a leading byte order mark from the first
chunk before passing the stream to the parser" — cannot be applied at our call
sites: `rig-core` constructs the `EventStream` internally
(`ic/vendor/rig-core/src/http_client/sse.rs:182,226`) over the raw provider
response body, so LunarWing never holds the byte stream it would have to
sanitize. A `[patch]` is therefore the smallest place to fix the defect.

The upstream fix exists as
[jpopesculian/eventsource-stream#10](https://github.com/jpopesculian/eventsource-stream/pull/10)
(BrianHung, 2026-01-25, still open and unreviewed by the maintainer at the
time of this patch). This directory applies that PR's diff verbatim, so the
change stays a reviewed backport of upstream work rather than a local
invention; it is not a LunarWing-authored modification.

## Changed lines

Exactly the three lines from upstream PR #10:

- `src/parser.rs`
  - New `pub const BOM_LEN: usize = '\u{feff}'.len_utf8();` after `is_bom`.
- `src/event_stream.rs`
  - `use crate::parser::{is_bom, is_lf, line, RawEventLine, BOM_LEN};` (imports
    the new constant).
  - `&string[1..]` becomes `&string[BOM_LEN..]` in the not-yet-started branch of
    `Stream::poll_next`, so the leading BOM is skipped by its real byte
    length.

No public item is removed, renamed or added; `BOM_LEN` is `pub` only because
`parser` is a private module and `event_stream` imports it. Nothing else in
the crate differs from the crates.io archive.

## Regression coverage

`src/event_stream.rs`'s test module gains three cases that the unpatched
0.2.3 fails (the first two panic):

- `leading_bom_is_skipped` — a BOM-prefixed stream yields the first event with
  its data and id intact, and streams normally afterwards.
- `leading_bom_split_across_chunks` — a BOM arriving in its own first chunk is
  still stripped; the event assembled from later chunks is complete.
- `no_leading_bom_is_unchanged` — the BOM-free path keeps the pre-patch
  behaviour (regression guard).

```sh
cd ic/patches/eventsource-stream
taskset -c 0-17 cargo test
```

The patched crate has no committed `Cargo.lock` of its own (a path dependency
does not use one), so run the tests from a scratch copy **outside** `ic/`:
`ic/.cargo/config.toml` source-replaces crates.io with `ic/vendor/`, which
holds no `futures`/`tokio` dev-dependencies. A scratch copy resolves them from
the network or a warm registry cache, and `cargo test --offline` works there
once that cache is warm.

Verified: 7 lib tests pass on the patched crate; the same three cases run
against the pristine 0.2.3 archive fail with
`start byte index 1 is not a char boundary; it is inside '\u{feff}'`.

`ic`'s own jobs do not exercise these tests — `cargo clippy --all` /
`cargo test --workspace` cover workspace members only, and a `[patch]` path
dependency is not one — so this is a manual gate until upstream ships a
release and the patch is dropped.

## Refreshing

An upstream bump loses this patch. Re-apply the two edits onto the new
sources, keep this file, and commit both together with the lockfile change.
The pristine vendor copy (`ic/vendor/eventsource-stream`) is deliberately kept
by the `refresh-vendor.sh` set check as the re-apply base. Vendored in-place
patching is not used here, so `vendor-artifact-guard.sh` needs no case for it.

If upstream releases a version containing PR #10 (or closes the advisory by
other means), delete this directory, drop both `[patch.crates-io]` entries,
regenerate both lockfiles, and run `ic/scripts/refresh-vendor.sh` — the
advisory is then cleared by the upgrade rather than by the patch.
