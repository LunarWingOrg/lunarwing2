# WeeChat relay `rand_check` stub

> **Status: PARTIALLY-FIXED (verified against current source on 2026-12-20).** The
> stale `HttpEndpointConfig` import warning is gone; `rand_check` still ignores
> its probability argument and always returns `false`.
>
> **Severity: Low.** No call sites exist, so nothing user-facing is affected today;
> the defect is a latent contract/implementation mismatch. No tracking work item
> was opened.

The former history record `history/BUG-FIXED-WEECHAT-WARNINGS.md` originally
mixed these two independent findings; it is now a pure pointer to this report.
The second finding remains unresolved, so this report stays active.

## Fixed import warning

The relay imports only the channel types it uses at
`lunarwing_weechat_wss/weechat_relay/src/lib.rs:46-50`; there is no unused
`HttpEndpointConfig` import in the current file.

## Open latent behavior bug

`rand_check(_probability: f64) -> bool` at
`lunarwing_weechat_wss/weechat_relay/src/lib.rs:2546-2554` unconditionally
returns `false`. Any future feature that calls it would be silently disabled
regardless of the requested probability. A repository search finds no current
call site, so this is a dead/unreferenced latent stub rather than a currently
observed user-facing failure. Severity remains Low, but the function contract
and implementation disagree.

Possible resolutions are to implement a small deterministic state-based PRNG
with a threshold, or remove the parameter and the now-dead random feature. No
fix is present in reachable history; do not mark this resolved until behavior
or call sites change and a focused test exists.

## Verification record

Status comes from current source inspection and `git log --all`; no Rust build
or test command was run. Re-verified on 2026-08-13 (revision `7e813db4`):
`rand_check` is unchanged at `lib.rs:2164-2172`, still has no call sites, and
the import block at `:44-51` remains free of unused imports. Re-verified on
2026-08-20 (revision `2d10832a`): `rand_check` moved to `lib.rs:2243-2251`
(file growth below it) but is byte-identical in behavior, still has no call
sites, and the import block at `:44-50` remains free of unused imports.
Re-verified on 2026-08-25 (revision `57e8a36f`): `lib.rs` is unchanged since
the previous pass (only `Cargo.toml`/`Cargo.lock` version metadata moved);
`rand_check` is still at `lib.rs:2243-2251`, still returns `false`
unconditionally, still has no call sites, and the import block at `:44-51`
(channel types at `:46-50`) remains free of unused imports.

Re-verified on 2026-12-20 (revision `39fac98a1`): status unchanged. `rand_check`
moved again to `lib.rs:2546-2554` (the file grew by roughly 300 lines below it
from the WI#929/WI#933/WI#1170/WI#1191 WeeChat work) but is byte-identical in
behavior: it still returns `false` unconditionally, still ignores its
`_probability` argument, and a repository-wide search for `rand_check` still
finds only the definition and no call site. The import block remains free of the
stale `HttpEndpointConfig` import. Severity re-assessed as Low (dead latent stub,
no user-facing effect), so no separate tracking work item was opened.
