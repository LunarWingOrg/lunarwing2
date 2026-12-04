# Release Notes for LunarWing v2.2.3.1

## Codename: Metsuke (目付) — "Inspector." (patch release)

v2.2.3.1 is a patch release of v2.2.3.0. It contains no functional changes.

The single change is a refresh of the committed secret-history baseline
(`.gitlab/gitleaks-history-ignore`): four findings from three vendor refreshes
that merged after the v2.2.3.0 sweep's baseline refresh (item-937, WI#969,
item-983) are pinned with recorded dispositions in
`.gitlab/gitleaks-history-dispositions.md`, so the protected-tag
`secret-history` job passes for this tag.

Crate versions are unchanged (2.2.3).
