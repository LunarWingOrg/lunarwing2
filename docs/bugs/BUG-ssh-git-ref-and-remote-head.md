# SSH Git ref handling and bare-remote HEAD diagnostics

> **Overall status: PARTIALLY-FIXED (verified against current source on
> 2026-12-20).** Null-like `ref` values are normalized. A bare repository whose
> remote HEAD points at a missing branch still produces an empty/unborn checkout
> that `ssh_git` marks successful, with only Git's raw stderr warning.
>
> **Severity: Low.** The clone exits 0 and Git's own stderr warning is returned
> in the tool output, so the failure is visible to an attentive reader; there is
> no data loss and no wrong-result for an explicit `ref`. A tracking work item
> exists for it as an open follow-up (see the README), but it was not rated
> medium/high enough to open a new one in the 2026-12-20 pass.

This consolidates `BUG-ssh-git-bare-repo-head-mismatch.md` and
`BUG-ssh-git-null-ref-serialization.md`.

## 1. Null-like `ref` values

**Status: FIXED (static/unit-test evidence; full SSH runtime not run).**

The actual boundary bug was acceptance of an upstream literal string `"null"`,
blank text, or whitespace after JSON serialization. Missing fields and JSON
`null` already became `None` in Rust; the old report incorrectly blamed the
tool for serializing JSON null itself.

Current normalization is centralized in
`ic/src/tools/builtin/ssh_git.rs:72-78`: it trims the value and drops missing,
JSON-null, empty, whitespace-only, and case-insensitive `"null"`. The execute
path uses that result (`:145`, with option-injection and destructive-refspec
validation at `:160` and the shared validators at `:480-500`), and argv
construction adds `--branch` only when a real ref is present (`:435`).
Regression cases and preservation of `main` are covered at `:777-800`.

The fix commit `c8b277d` is contained in `HEAD` (`merge-base --is-ancestor`
passed; the branch tip is an ancestor). The historical repro and workaround are
kept for context, but no longer describe current behavior.

## 2. Bare remote HEAD mismatch

**Status: STILL-OPEN (tool diagnostics/UX).**

### Reproduction

```bash
git init --bare test-repo.git
git clone test-repo.git seed
cd seed
echo test > README.md
git add README.md && git commit -m initial
git branch -M main
git push origin main
git clone test-repo.git clone-test
```

When the bare repository still points `HEAD` at `refs/heads/master`, the final
clone command exits successfully but prints Git's warning that the remote HEAD
refers to a nonexistent ref. The checkout is empty/unborn; the old title and
symptom saying the clone command fails are inaccurate. A local reproduction of
this exact Git sequence returned exit 0 with that warning (re-run again on
2026-08-13 and on 2026-08-20 with the same result).

### Current code evidence

`ref` remains optional in the tool schema
(`ic/src/tools/builtin/ssh_git.rs:116-119`). With no ref, argv is ordinary
`git clone` (`:435` adds `--branch` only when a ref is present), and result
handling reports the process exit/stderr without checking whether the remote
HEAD resolved to an actual branch (`:247-259`). The raw Git warning is returned
in `stderr`, but `success` remains `true` (it is `code == 0` at `:257`, and Git
exits 0 on this warning); no regression test or structured warning detector for
this state was found.

### Workarounds and follow-up

Normalize a bare repository with:

```bash
git --git-dir=test-repo.git symbolic-ref HEAD refs/heads/main
```

or pass `ref=main` explicitly. A future tool fix could inspect clone output and
return a specific warning, but making `ref` mandatory is not current behavior.

## Verification record

Verification used current Rust source/tests, Git ancestry for `c8b277d`, and a
local bare-Git reproduction (re-run on 2026-08-13 against revision `7e813db4`
and re-run again on 2026-08-20 against revision `2d10832a`:
exit 0, `warning: remote HEAD refers to nonexistent ref, unable to checkout`,
empty checkout). No Cargo command or SSH service was run. The only source
change since the previous pass is an added `allows_autonomous_execution() ->
false` override (`ssh_git.rs:267-271`), which does not affect either finding.
All cited line references were re-confirmed unchanged on 2026-08-20.
Re-verified on 2026-08-25 (revision `57e8a36f`): `ssh_git.rs` is unchanged
since the previous pass — `optional_git_ref` normalization (`:68-74`, used at
`:140`), optional-`ref` schema (`:111-122`), `code == 0` success reporting
(`:255` within `:246-258`), `--branch` argv construction (`:363-378`), the
null-ref regression cases (`:646-667`), and the autonomous-execution override
(`:267-271`) all still match. The bare-HEAD diagnostic gap remains open.

Re-verified on 2026-12-20 (revision `39fac98a1`): both findings are unchanged in
status — null-like `ref` normalization is still FIXED, the bare-remote HEAD
diagnostic gap is still OPEN. Every cited line reference drifted, because
`ssh_git.rs` gained the WI#818 destructive-refspec rejection, the WI#1052 KEX
policy work, and the WI#1070 client-capability gating since the previous pass.
The current references are: `optional_git_ref` at `:72-78` (used at `:145`),
optional-`ref` schema at `:116-119`, option-injection/destructive-refspec
validation at `:160` (validators at `:480-500`), `--branch` argv construction at
`:435`, `code == 0` success reporting at `:257` (within `:247-259`), the
null-ref regression cases at `:777-800`, and the autonomous-execution override
at `:269-272`. No Cargo command or SSH service was run for this pass. Severity
re-assessed as Low, so no new tracking work item was opened.
