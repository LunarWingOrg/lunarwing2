# Dependency freshness baseline (WI#1359)

`DEPENDENCY_FRESHNESS_BASELINE.md` and `DEPENDENCY_FRESHNESS_SUMMARY.txt` are
the published output of one full run of
`.gitlab/scripts/dependency-freshness.py` against the tree named in the
report's `source` line. They are a point-in-time record, not a live view:

- Regenerate with `python3 .gitlab/scripts/dependency-freshness.py
  --json-out dependency-freshness.json --summary-out dependency-freshness.txt
  --baseline-out dependency-freshness.md` (about eight minutes against the
  public registries).
- The recurring inventory is the scheduled/manual `dependency-freshness` CI
  job, which keeps the JSON, the summary and the Markdown as artifacts. See
  `.gitlab/README.md` → "Dependency freshness inventory (WI#1359)".
- Reviewed deferrals live in `.gitlab/dependency-freshness-exceptions.json`.

The JSON is deliberately not committed: it is ~6.5 MB of per-dependency detail
and is regenerated in full on every run.
