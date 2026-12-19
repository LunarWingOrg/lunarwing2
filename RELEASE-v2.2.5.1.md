# Release Notes for LunarWing v2.2.5.1

## Codename: Kagaribi (篝火) — "Watchfire." (patch release)

v2.2.5.1 is a patch release of v2.2.5.0. It contains no functional changes.

The single change refreshes the commit-bound secret-history baseline
(`.gitlab/gitleaks-history-ignore` and
`.gitlab/gitleaks-history-dispositions.md`) so the protected-tag
`secret-history` job passes on the first attempt. The v2.2.5.0 tag pipeline
failed that job because commits merged after the last baseline refresh carried
historical findings the baseline did not yet pin; every newly pinned row is a
reviewed false positive or synthetic test fixture, recorded with its disposition.
No secret material is added or removed.

Crate versions are unchanged (2.2.5).
