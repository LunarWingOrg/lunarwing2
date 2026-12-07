# LunarWing local patch — rig-core 0.40.0

This vendored copy of rig-core carries a **local LunarWing patch** on top of
pristine crates.io `rig-core 0.40.0`. `cargo vendor` regenerates this directory
from the registry tarball on every run and **silently drops the patch**, so
`ic/scripts/refresh-vendor.sh` handles it explicitly:

- **Before vendoring** it fails fast unless this directory is committed
  clean (the post-vendor restore resets it from git, so uncommitted changes
  here would be lost) and the patch marker is present in **every**
  marker-bearing patched file (`RIGCORE_MARKER_FILES` in the script), so a
  committed revert of any single file is caught, not just the first one. It
  also warns, without failing, about any file in this directory that carries
  the marker but is missing from that list.
- **After vendoring** it restores the committed patched tree — patched
  sources, this file, and `.cargo-checksum.json` — from git
  (`git checkout HEAD -- vendor/rig-core`) and re-checks every marker,
  making a same-version refresh fully self-healing. If `cargo vendor` itself
  fails or is interrupted (an error, Ctrl-C, SIGTERM or SIGHUP; not SIGKILL)
  after rewriting this directory, the same restore runs before the script
  exits, also dropping any files cargo added, so a plain re-run starts
  clean.
- If the refresh **bumped rig-core to a new version**, the restore is refused
  and the script exits nonzero, leaving the new pristine sources in place
  (this file is gone from the working tree then; read it with
  `git show HEAD:ic/vendor/rig-core/LUNARWING-PATCH.md`). Re-apply the patch
  onto them (file list below; the original patch is commit `4b810a082`,
  `git show 4b810a082 -- ic/vendor/rig-core/src` from the repo root), bring
  this file back with the new version, regenerate the per-file SHA-256
  entries in `.cargo-checksum.json`, commit, then re-run the refresh. To back
  out of the bump instead, revert the rig-core version change in the
  lockfiles and discard the new sources from the repo root with
  `git checkout HEAD -- ic/vendor/rig-core && git clean -fd -- ic/vendor/rig-core`
  (the clean drops files the new version added).

Editing any file under `vendor/rig-core/` (including this one) without
regenerating its entry in `.cargo-checksum.json` breaks cargo's
directory-source verification on the next build.

## WI#292 — finish_reason pass-through

Marker string in patched sources: `LUNARWING_WI292_FINISH_REASON_PATCH`.

Problem: the provider's real `finish_reason` was destroyed on both paths —
the OpenAI-compatible streaming aggregator collapsed `stop`/`length`/
`content_filter` into a generic `Other`, and downstream consumers re-guessed
the reason from content shape.

Patched files (every one except the `#[cfg(test)]`-only test profiles
carries the marker; when the patch grows, drops or moves a file, update the
markers, `RIGCORE_MARKER_FILES` in `ic/scripts/refresh-vendor.sh` and
`MARKER_FILES` in `ic/scripts/tests/test-refresh-vendor-rigcore-guard.sh` to
match; CI checks that all three agree):

- `src/providers/internal/openai_chat_completions_compatible.rs` —
  `CompatibleFinishReason` widened with `Stop`/`Length`/`ContentFilter`;
  the stream aggregator records the last real finish reason and passes it to
  `CompatibleStreamProfile::build_final_response` (new parameter).
- `src/providers/openai/completion/streaming.rs` — the chunk mapping keeps
  the canonical reasons; `StreamingCompletionResponse` gains a
  `finish_reason: Option<FinishReason>` field; its `GetTokenUsage` impl
  reports the canonical spelling.
- `src/providers/openai/completion/mod.rs` — blocking `Choice.finish_reason`
  is `#[serde(default)]` so gateways that omit it no longer fail
  deserialization (empty string = "not reported").
- `src/providers/copilot/mod.rs` — same mapping widening;
  `CopilotStreamingResponse` forwards the finish reason for the chat route.
- `src/completion/request.rs` — `GetTokenUsage` gains a defaulted
  `finish_reason()` method (`None` = provider did not say), so consumers can
  read the real reason without new trait bounds.
- `src/test_utils/internal_streaming_profiles.rs` — test profiles updated for
  the new `build_final_response` signature.

Upstream candidates: widen rig's streaming finish-reason surface so this
patch can be dropped on the next rig upgrade.

## WI#1073 — negotiated-TLS metadata at the reqwest boundary

`src/http_client/mod.rs` carries the shared marker
`LUNARWING_WI292_FINISH_REASON_PATCH` and is listed with the other marker files
above so refresh guards cannot lose this patch independently.

Problem: `HttpClientExt` converts reqwest responses into lazy bodies and drops
the response's `TlsInfo` extension. The daemon therefore cannot see the
negotiated key-exchange group and cipher suite on primary rig LLM requests,
even when it builds rig's client with reqwest TLS information enabled.

`set_tls_info_observer` registers a shared thread-safe callback, called by
`observe_tls_info` when each plain or middleware HTTP response arrives. It runs
before unary, multipart, streaming, and non-success handling. Only optional
group and cipher-suite string slices cross the hook: no request, response body,
headers, peer certificates, or key bytes are exposed. LunarWing installs its
algorithm-only classifier from `net/tls_kex::activate` and retains ownership of
policy parsing and verdict logging.

Upstream candidate: expose negotiated TLS algorithms from the configured
backend before provider response conversion, or provide an HTTP middleware hook
that preserves them without a host-global observer.
