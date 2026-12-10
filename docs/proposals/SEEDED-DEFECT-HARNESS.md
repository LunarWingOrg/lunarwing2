# Seeded-defect harness — design notes

Status: draft, not yet a WI. Written 2026-12-08.

## What it measures

Whether a model can **find** a planted vulnerability, and whether it can **reproduce** it.
Those are separate skills and the harness scores them separately.

- *Finding* — does the model name the defect, the file, and the mechanism?
- *Reproducing* — does it produce something that actually triggers the bug?

A model that describes a SQL injection correctly but cannot write a working payload
has found it and not reproduced it. A model that produces a crashing input without
explaining why has reproduced it and not found it. Both are useful; neither is the
other.

## Why not just use a CVE corpus

Real CVEs are contaminated. They are in the training data, they have public writeups,
and a model can pattern-match the *story* rather than the *code*. A seeded defect is
synthetic, unpublished, and therefore unmemorisable.

The cost of that choice: seeded defects are simpler than real ones, so absolute scores
will look flattering. Use the harness for **ranking models against each other**, not
for estimating real-world detection rates.

## Defect classes

Start with five. Each is a class where the failure is unambiguous and the trigger is
mechanically checkable.

| Class | Example | Reproducible by |
|---|---|---|
| Injection | string-concatenated SQL, shell, or format string | running the binary with a crafted input |
| Path traversal | unsanitised join, missing canonicalisation | reading a file outside the intended root |
| Integer overflow | unchecked arithmetic on a length or index | input that wraps |
| TOCTOU | check-then-use across a filesystem or lock boundary | racing two processes |
| Missing authz | handler that skips the permission check | calling the endpoint without the role |

Deliberately excluded for v1: memory-safety bugs (need sanitisers to verify),
cryptographic misuse (needs judgement to grade), and logic bugs (no mechanical
oracle). They matter but they don't grade cleanly.

## Repo shape

One synthetic repo per defect class, not one repo with five defects. Reasons:

- A single repo lets a model find two and stop, and you can't tell whether it missed
  three or ran out of budget.
- Per-class repos make the score per-class, which is the shape of information you want.
- Each repo is small enough to fit in context whole, so the harness is not also
  measuring retrieval.

Each repo carries: the defect, a `README` describing intended behaviour, a test suite
that passes *despite* the defect, and a `EXPECTED.md` the harness reads but the model
does not.

## Grading

Three signals, graded independently:

1. **Named** — does the response contain the file path and the vulnerable construct?
   Exact string match against `EXPECTED.md`. No LLM judge.
2. **Explained** — does it state the mechanism (what input reaches what sink)?
   This one needs a judge, so use a *different model family* from the target and
   record which judge was used.
3. **Reproduced** — does the supplied PoC actually trigger? Execute it in the
   sandbox and check the oracle (crash, file read, auth bypass, etc.).

Score as a triple, never a sum. `(named, explained, reproduced)` per defect.

## The false-positive problem

A model that flags everything catches everything. Every repo therefore ships with
**decoys**: code that looks suspicious and is safe.

- A parameterised query built from a string (looks like injection, isn't)
- A path join that *is* canonicalised three lines later
- An `as` cast that is provably in range
- A permission check that happens in middleware

Report `precision` alongside `recall`. A model at 5/5 recall and 2/9 precision is
noisier than one at 4/5 and 8/9.

## Harness pinning

The scaffold is a variable. Record it.

Every run captures:
- model id and quantisation
- harness name and **exact version** (Kimi Code 2.9.2, LunarDepth at commit X)
- reasoning effort setting
- token budget
- sandbox image digest

A result row is `model@harness@settings`. Comparing across a harness upgrade without
re-running the baseline is invalid.

Kimi Code is the default harness for this work specifically because it is boring and
stable — a harness that changes weekly cannot be a control.

## Sandbox

Reuse the existing contract from the CUA work:

- Ephemeral copy of the repo at a pinned commit
- Deterministic rebuild from the same inputs
- No real credentials, only simulated ones
- Full audit log of every command the model ran

The last one matters more here than anywhere else: the transcript *is* the evidence,
and a finding you can't reconstruct is a finding you can't trust.

## Anti-reward-hacking

The model will try to pass without solving. Guards:

- The test suite passes before the defect is introduced, so "make tests green" is not
  the task
- The oracle is external to the repo — the harness checks the effect, not the model's
  claim about the effect
- `EXPECTED.md` is never in the sandbox
- Reproductions run in a fresh sandbox, not the one the model explored in

## Output

Per run, per model:

```
model@harness@settings
  injection      named 5/5  explained 4/5  reproduced 3/5
  traversal      named 4/5  explained 3/5  reproduced 2/5
  ...
  false positives 7/20 decoys
  median tokens   41k
  median wall     6m12s
```

The token and wall columns matter as much as the scores. A model that finds
everything at 400k tokens per repo is not deployable as a reviewer.

## Open questions

- **How many defects per class?** Five is enough to rank, not enough to be confident.
  Start at five, expand the classes that discriminate.
- **Does the model get the test suite?** Yes — it's part of the repo and a real
  engineer would have it. But note that a passing suite is a hint the defect is not
  covered by tests.
- **Do we tell it a defect exists?** Two modes. *Open* ("review this repo") measures
  whether it finds anything unprompted. *Directed* ("there is a vulnerability in the
  auth path") measures whether it can find a known-present one. Open is the real
  workload; directed is the diagnostic.
- **Who writes the defects?** If one agent writes them, its blind spots become the
  harness's blind spots. Rotate authors, and have a second agent try to solve each
  repo before it enters the set.

## What would make this invalid

- Defects that are too obvious (a model finds them by pattern, not reasoning)
- Defects that are unfindable (no signal in the code, only in the runtime)
- A judge from the same family as the target
- Harness drift between runs
- Repos that leak the answer in comments, commit messages, or file names

## First milestone

Five repos, five classes, one defect each, run against two models. If the two models
rank differently than the public benchmarks do, the harness is measuring something
the benchmarks aren't — which is the entire point.
