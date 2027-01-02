# LunarWing patch: correct byte offset when skipping a leading UTF-8 BOM (WI#1301), warning-free build (WI#1334)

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

WI#1301 / RUSTSEC-2026-0733 (`denial-of-service`). RustSec's record lists it
as **reported 2026-01-25** and **issued 2026-12-29** — the report date is when
the flaw was filed upstream, the issue date is when the advisory ID was
assigned and published. The advisory declares `patched = []` and
`unaffected = ["< 0.2.0"]`, so no published release carries a fix and the only
unaffected range lies below `rig-core 0.40.0`'s
`eventsource-stream = "0.2.3"` requirement. `EventStream` strips a leading
U+FEFF BYTE ORDER MARK by slicing the first chunk at byte index 1. U+FEFF is
three bytes in UTF-8, so the slice does not land on a character boundary and
the call panics:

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

Production sources differ from the crates.io archive by the three lines from
upstream PR #10 (WI#1301) plus the five warning fixes of WI#1334:

- `src/parser.rs`
  - New `pub const BOM_LEN: usize = '\u{feff}'.len_utf8();` after `is_bom`
    (WI#1301).
  - `RawEventLine::Comment(&'a str)` becomes `RawEventLine::Comment`
    (WI#1334). The payload was never read — `EventBuilder::add` matches
    `RawEventLine::Comment(_)` and discards it — so rustc reported it as
    `dead_code` ("field is never read") on every build. `parser` is a private
    module and `RawEventLine` is not re-exported from `lib.rs`, so no
    consumer outside the crate can observe the variant.
  - `comment` still parses the whole comment line
    (`preceded(colon, terminated(take_while(is_any_char), end_of_line))`) and
    now discards the parsed text at the mapping step: `|(input, _)| (input,
    RawEventLine::Comment)`. Consumption, and therefore the ignoring of
    comments, is unchanged.
  - The four `IResult<&str, RawEventLine>` signatures — `comment`, `field`,
    `empty` and `line` — become `IResult<&str, RawEventLine<'_>>`. rustc's
    `mismatched_lifetime_syntaxes` lint flagged each of them ("hiding a
    lifetime that's elided elsewhere is confusing"); `'_` states the lifetime
    the elided input borrow already implies. Signatures and behaviour are
    otherwise identical.
- `src/event_stream.rs`
  - `use crate::parser::{is_bom, is_lf, line, RawEventLine, BOM_LEN};` (imports
    the new constant).
  - `&string[1..]` becomes `&string[BOM_LEN..]` in the not-yet-started branch of
    `Stream::poll_next`, so the leading BOM is skipped by its real byte
    length.
  - `RawEventLine::Comment(_) => {}` becomes `RawEventLine::Comment => {}` in
    `EventBuilder::add` (WI#1334), matching the payload-free variant.

No public item is removed, renamed or added; `BOM_LEN` is `pub` only because
`parser` is a private module and `event_stream` imports it. Outside the
`#[cfg(test)]` module, nothing else in the crate differs from the crates.io
archive.

The `#[cfg(test)]` module in `src/event_stream.rs` is LunarWing-authored and
is **not** part of the upstream PR #10 diff: it holds the six regression
cases described below. Test-only additions carry no production behaviour, so
the backport claim above stays scoped to the parser fix.

## Regression coverage

`src/event_stream.rs`'s test module gains six cases. The three BOM cases all
panic on unpatched 0.2.3; the controls do not:

- `leading_bom_is_skipped` — a BOM-prefixed stream yields the first event with
  its data and id intact, and streams normally afterwards.
- `leading_bom_in_its_own_chunk` — the **whole** BOM arrives in its own first
  chunk, and the event is assembled from later chunks.
- `leading_bom_split_across_byte_chunks` — the BOM's three bytes `EF BB BF`
  are divided across chunk boundaries, so no chunk ever holds the whole BOM.
  `Utf8Stream` buffers the incomplete leading sequence and reassembles it
  before `EventStream` sees it, so the defect is still reached and the fix is
  still required.
- `no_leading_bom_is_unchanged` — the BOM-free path keeps the pre-patch
  behaviour (regression guard).

The two WI#1334 cases pin the comment behaviour the payload removal must not
change:

- `comments_are_consumed_and_ignored` — a comment line before an event and a
  bare comment between events are consumed in full and yield no event of their
  own; the surrounding events still parse.
- `comment_text_never_reaches_the_event` — a comment whose text looks like a
  field (`":data: not an event"`) contributes nothing to the data or id
  buffers, and the field on the next line is still parsed.

### Verifying the warnings are gone

`cargo check -p eventsource-stream` from `ic/` compiles the patched crate
through the `[patch.crates-io]` entry and prints the crate's diagnostics. All
five warnings of WI#1334 were reported there before the fix (four
`mismatched_lifetime_syntaxes` at `parser.rs` lines 90, 99, 114 and 118, plus
the `dead_code` on the `Comment` payload at line 28) and none afterwards:

```sh
cd ic
taskset -c 0-11 cargo check -j12 --offline -p eventsource-stream
```

A green `ic` job is **not** evidence for this: the release check and clippy
jobs passed with all five warnings present, because they are warnings and not
errors. Compare the diagnostics, not the job status.

### Reproducing the tests

The in-tree manifest is **not** a workspace member: a `[patch.crates-io]` path
dependency is skipped by `cargo test --workspace` and `cargo clippy --all`, and
`ic/patches/` is not in `ic/Cargo.toml`'s `members`. Running `cargo test` from
inside `ic/patches/eventsource-stream` therefore cannot resolve dependencies —
`ic/.cargo/config.toml` source-replaces crates.io with `ic/vendor/`, which is
reachable only from a manifest under `ic/`. Export an isolated copy **outside**
`ic/` and point `--manifest-path` at it from `ic/`, so the vendor replacement
applies while the crate stays outside the workspace:

```sh
SCRATCH=$(mktemp -d)
cp -r ic/patches/eventsource-stream/. "$SCRATCH"/
```

The scratch copy needs one edit. `[dev-dependencies.reqwest]` (`Cargo.toml`)
pins `0.11`, which only `tests/eventsource-stream.rs` uses and which the
vendored tree does not carry (`ic/vendor/reqwest` is 0.13.6, and it would be
the `ic/patches/reqwest` WI#1073 path patch besides). Delete that stanza **in
the scratch copy only** — never in the committed manifest — and run `--lib`,
which skips the integration target that needed it:

```sh
python3 - "$SCRATCH/Cargo.toml" <<'EOF'
import pathlib, sys
path = pathlib.Path(sys.argv[1])
text = path.read_text()
stanza = '[dev-dependencies.reqwest]\nversion = "0.11"\nfeatures = ["stream"]\n\n'
assert stanza in text, "reqwest 0.11 dev-dependency stanza not found"
path.write_text(text.replace(stanza, ""))
EOF
```

Every remaining dev-dependency resolves from `ic/vendor/` offline — `futures`,
`tokio`, `http 0.2` (`ic/vendor/http-0.2.12`), `nom 7.1`
(`ic/vendor/nom-7.1.3`), `url` and `pin-project-lite` are all present — so no
registry cache or network access is needed:

```sh
cd ic
taskset -c 0-11 cargo test -j12 --offline --lib \
  --manifest-path "$SCRATCH/Cargo.toml" -- --test-threads=12
```

`taskset -c 0-11` is this host's CPU cap (`AGENTS.md`), not an 18-CPU range.
The scratch copy carries no `Cargo.lock` of its own, so cargo writes one under
`$SCRATCH`; `ic/`'s lockfiles are untouched.

Verified on the patched crate: **10 lib tests pass** (the crate's own 4 plus
the 6 added here). Running the three BOM cases against the pristine 0.2.3
archive (`ic/vendor/eventsource-stream`, same scratch procedure) fails each
with
`start byte index 1 is not a char boundary; it is inside '\u{feff}'`.

`ic`'s own jobs do not exercise these tests — `cargo clippy --all` /
`cargo test --workspace` cover workspace members only, and a `[patch]` path
dependency is not one — so this is a manual gate until upstream ships a
release and the patch is dropped.

## Refreshing

An upstream bump loses this patch. Re-apply the edits onto the new sources —
the BOM fix (`BOM_LEN`, the `&string[BOM_LEN..]` slice, the `BOM_LEN` import)
and, if the new sources still carry them, the warning fixes (the `'_` on the
four `IResult<&str, RawEventLine<'_>>` signatures, the payload-free
`RawEventLine::Comment` variant, its `|(input, _)|` mapping in `comment` and
the `RawEventLine::Comment => {}` arm in `EventBuilder::add`) — keep this
file, and commit everything together with the lockfile change. An upstream
release that fixes the lint itself (for example by carrying a lifetime on
`RawEventLine` in the signatures, or by dropping the comment payload) makes
the corresponding re-apply step unnecessary; check the new sources before
copying the edits over. The pristine vendor copy
(`ic/vendor/eventsource-stream`) is deliberately kept by the
`refresh-vendor.sh` set check as the re-apply base. Vendored in-place
patching is not used here, so `vendor-artifact-guard.sh` needs no case for it.

If upstream releases a version containing PR #10 (or closes the advisory by
other means), delete this directory, drop both `[patch.crates-io]` entries,
regenerate both lockfiles, and run `ic/scripts/refresh-vendor.sh` — the
advisory is then cleared by the upgrade rather than by the patch.
