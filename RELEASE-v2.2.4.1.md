# Release Notes for LunarWing v2.2.4.1

## Codename: Saki-yomi (先読み) — "Foresight." (patch release)

v2.2.4.1 is a patch release of v2.2.4.0. It contains no functional changes.

The single change restores the codename heading in `RELEASE-v2.2.4.0.md`, which
the protected-tag `release-version` job requires. The guard at
`.gitlab/scripts/verify_release_version.py:111-116` looks for a line containing
the word `codename` that is not `UNKNOWN`; the v2.2.4.0 notes carried the
codename only in the H1 title and a bare italic gloss, so no line matched and
the tag pipeline failed with "RELEASE-v2.2.4.0.md must name a non-UNKNOWN
codename".

Commit `87614aa51` ("(chore) updated final revision of release notes") replaced
the 845-line draft with an 82-line revision that dropped the heading, and that
side won the merge into master. The full draft, carrying
`## Codename: Saki-yomi (先読み) — "Foresight."`, still exists at `d0c8ec9e5`,
which is an ancestor of the v2.2.4.0 tag — nothing was lost, the merge took the
other side.

Crate versions are unchanged (2.2.4).
