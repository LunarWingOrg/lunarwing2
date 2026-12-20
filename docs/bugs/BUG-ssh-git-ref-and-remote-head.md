# SSH Git ref handling and bare-remote HEAD diagnostics

> **Overall status: PARTIALLY-FIXED (verified against current source on
> 2026-12-20).** Null-like `ref` values are normalized. A bare repository whose
> remote HEAD points at a missing branch still produces an empty/unborn checkout
> that `ssh_git` marks successful, with only Git's raw stderr warning.
>
> **Severity: Low.** The clone exits 0 and Git's own stderr warning is returned
> in the tool output, so the failure is visible to an attentive reader; there is
> no data loss and an explicit valid `ref` works. The bare-HEAD diagnostic is
> a [README follow-up](README.md#open-follow-ups) without a separate work item.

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
git init --bare --initial-branch=master test-repo.git
git clone test-repo.git seed
echo test > seed/README.md
git -C seed add README.md
git -C seed commit -m initial
git -C seed branch -M main
git -C seed push origin main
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

The August 2026 checks (`7e813db4`, `2d10832a`, `57e8a36f`) established the
two dispositions above. On 2026-12-20 (`39fac98a1`), source inspection
confirmed the normalization and exit-code handling. In a disposable local
repository the final clone exited 0 with `warning: remote HEAD refers to
nonexistent ref, unable to checkout` and no `README.md`. Both `--branch main`
and correcting the bare repository's `HEAD` restored the file. No SSH
service was used.
