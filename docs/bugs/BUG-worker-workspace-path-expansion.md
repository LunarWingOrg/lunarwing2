# Worker workspace path expansion

> **Status: PARTIALLY-FIXED (verified against current source on 2026-12-20;
> Pebble project_dir confinement added 2026-09-15).** Structured worker
> project directories now normalize `~`; prompt text and the executor still
> pass user-supplied paths without that normalization.
>
> **Severity: Low.** The remaining gaps affect only paths the model writes into
> prompt text (an easily corrected placement) and have no security boundary
> impact — Pebble `project_dir` confinement is in place. No tracking work item
> was opened.

This consolidates `BUG-opencode-worker-tilde-expansion.md`. Historical Nanocode
coverage became obsolete when that worker was retired.

## Original opencode symptom and reproduction

An opencode task that writes to `~/.lunarwing/projects/hello-test/hello.txt`
could create a literal `~` directory under `/workspace`, placing the file at
`<tenant>/opencode-workspace/~/.lunarwing/...` rather than at the intended
workspace path. The original report reproduced this on a rootless Podman
tenant.

The root cause was an expectation mismatch: the worker runs as a non-root user,
uses `/workspace` as its mounted working directory, and SDK project-directory
arguments are not shell-expanded.

Misplaced files were recoverable under the literal `~` directory, but follow-up
tasks could not find them at the expected path. The original proposed options
were setting `HOME=/workspace`, rewriting paths in the bridge, or relying on a
prompt-only instruction; the current implementation chose the structured-path
helper and did not implement those broader options.

## Fixes present

- `opencode4lunarwing/scripts/workspace_path.ts:1-6` maps `~` and `~/...` to
  `WORKSPACE_ROOT` and maps relative paths under that root.
- `opencode_task_executor.ts:102-104,446-448` applies the helper to structured
  `request.context.project_dir`, and `lunarwing_bridge.ts:54-56` normalizes the
  same field for per-workspace task serialization.
- The pure self-check covers `~`, `~/a/b`, absolute, relative, and `~user`
  inputs (`opencode4lunarwing/scripts/path_expand_test.ts:3-13`).

The `feat/opencode-tilde-expand` fix is contained in this branch: `bef99a3` is
an ancestor of `HEAD` (`merge-base --is-ancestor` succeeded).

## Remaining gaps

The original user prompt puts `~/.lunarwing/...` in `request.prompt`. The
OpenCode executor forwards that prompt unchanged
(`opencode4lunarwing/scripts/opencode_task_executor.ts:228,231-238`;
`lunarwing_runtime.ts:63-109`), so the helper cannot rewrite paths generated
later by the worker. No `HOME=/workspace` override is present in the opencode
image (`opencode4lunarwing/Dockerfile`: non-root user with home
`/home/opencode` at `:184-189`, `USER 10001:10001` at `:230`, no `ENV HOME`).

The Pebble side is now confined (2026-09-15, v2.1.2.0 goal #18):
`pebble4lunarwing/src/workspace_path.rs` ports kimi's
`resolveWorkspacePath`/`workspacePathsOverlap`, the bridge rejects a
`project_dir` that escapes `WORKSPACE_ROOT` with an error envelope before
spawning and enforces one-task-per-workspace-subtree, and `spawn_pebble`
re-resolves the path fail-closed as defense in depth. Prompt-text paths
remain un-normalized on every worker, exactly as before.

The daemon also forwards `project_dir` to workers verbatim
(`ic/src/orchestrator/external_worker.rs:100-114`); confinement is therefore
enforced on the worker side, which is the enforcement point that matters.

## Verification record

Verification used source inspection and Git ancestry. The checked-in OpenCode
TypeScript self-check covers the helper; Bun is no longer on `PATH` in this
environment, so on 2026-08-13 (revision `7e813db4`) the five assertions were
re-run under Node against a byte-identical port of `workspace_path.ts`
(`diff`-confirmed) and passed; the same Node port was re-run on 2026-08-20
(revision `2d10832a`) and passed again. No worker container or Cargo command
was run. Runtime prompt behavior remains unverified. The OpenCode Dockerfile
line references (`:184-189`, `:230`) were re-confirmed after the v1.18.18 bump
and again on 2026-08-20. The daemon-side reference was widened to
`external_worker.rs:100-114` so it covers the whole `build_task_context`
forwarding body; the `project_dir` field is still mapped verbatim.
Re-verified on 2026-08-25 (revision `57e8a36f`): `opencode4lunarwing/`,
`pebble4lunarwing/`, and `ic/src/orchestrator/external_worker.rs` are all
unchanged since the previous pass, so every cited reference still matches
exactly; `bef99a3` remains an ancestor of `HEAD`. Runtime prompt behavior
remains unverified; no worker container or Cargo command was run.

Re-verified on 2026-12-20 (revision `39fac98a1`): status unchanged — PARTIAL.
The structured-path fix is still present and both remaining gaps are still open.
`opencode4lunarwing/scripts/workspace_path.ts` still exports
`expandWorkspacePath`, which maps `~` to `workspaceRoot` and `~/...` to
`${workspaceRoot}/...` (`:6-8`); the self-check file
`opencode4lunarwing/scripts/path_expand_test.ts` exists and was not re-run for
this pass. `pebble4lunarwing/src/workspace_path.rs` is present. The daemon side
still maps `project_dir` verbatim: `build_task_context` is at
`ic/src/orchestrator/external_worker.rs:148-157` (with `project_dir` at `:133`
and `:157`), so prompt-generated paths and Pebble `project_dir` are still
unnormalized. Runtime prompt behavior remains unverified; no worker container or
Cargo command was run. Severity re-assessed as Low, so no tracking work item was
opened.
