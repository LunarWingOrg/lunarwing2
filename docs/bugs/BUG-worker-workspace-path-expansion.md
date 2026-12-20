# Worker workspace path expansion

> **Status: PARTIALLY-FIXED (2026-12-20, `39fac98a1`).** OpenCode and Pebble
> expand `~` in structured `project_dir` values for ordinary tasks. Paths
> embedded in prompts remain a separate question.
>
> **Severity: Low.** The remaining concern is file placement when a worker
> interprets free text. No separate work item was opened.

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

The daemon copies `project_dir` into `TaskContext` unchanged
(`ic/src/orchestrator/external_worker.rs:148-163`). The workers resolve it:

- **OpenCode:** `opencode4lunarwing/scripts/workspace_path.ts:6-11,74-83`
  expands `~`, `~/...` and relative paths under `WORKSPACE_ROOT`. The bridge
  calls the resolver at `lunarwing_bridge.ts:84`; the executor uses the
  expansion helper at `opencode_task_executor.ts:185-187,653-655`.
  `path_expand_test.ts:115-119` covers home, absolute, relative and `~user` inputs.
- **Pebble:** `pebble4lunarwing/src/bridge.rs:421-440` resolves the directory
  before registering the workspace. For ordinary tasks, `resolve_task_workspace`
  defaults a missing directory to `~` and calls `resolve_workspace_path`
  (`workspace_path.rs:239-266`). `~` maps to the root; `~/src` and `src`
  both resolve to its `src` child if it exists. The resolver canonicalizes
  the paths and rejects results outside the root (`:14-51`). The executor
  resolves the directory again and uses it as the working directory
  (`executor.rs:524-532,584`). Cron ticks have a separate directory creation
  path requiring relative components (`workspace_path.rs:80-96,244-251`).

The `feat/opencode-tilde-expand` fix is contained in this branch: `bef99a3` is
an ancestor of `HEAD` (`merge-base --is-ancestor` succeeded).

## Remaining gaps

The original example puts `~/.lunarwing/...` in `request.prompt`. Neither
prompt builder expands paths in that text
(`opencode4lunarwing/scripts/opencode_task_executor.ts:317`,
`lunarwing_runtime.ts:117-162`; `pebble4lunarwing/src/executor.rs:671-688`).
In the split OpenCode task container, `HOME` is `/home/opencode` while the
working directory is
`WORKSPACE_ROOT` (`opencode4lunarwing/entrypoint-split.sh:103-105`).
Whether a free-text request still creates a literal `~` directory needs a
worker run. Use a structured project directory and workspace-relative
filenames to avoid that ambiguity.

## Verification record

The five OpenCode expansion assertions passed under Node on 2026-08-13
(`7e813db4`) and 2026-08-20 (`2d10832a`); the 2026-08-25 pass (`57e8a36f`)
confirmed the source and ancestry. On 2026-12-20 the five assertions from
`path_expand_test.ts:115-119` passed under Node against `workspace_path.ts`.
All 14 Pebble `workspace_path::tests` passed, including the expansion and
resolution cases at `workspace_path.rs:286-356`. No worker container was started.
