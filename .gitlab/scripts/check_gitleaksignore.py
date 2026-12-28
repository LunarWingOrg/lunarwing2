#!/usr/bin/env python3
"""Structural guard for /.gitleaksignore (WI#1291).

`.gitleaksignore` pins suppress current-tree Gitleaks findings by exact
``path:rule:line`` fingerprint. A pin is only a fingerprint, never a rule or a
path allowlist, so a pin that has drifted silently suppresses nothing while
still reading like coverage. Two drift shapes make a release branch red for a
reason nobody can see from the diff:

* a line-number shift in a pinned file turns a live pin into a dead one, so
  the finding it used to suppress comes back and fails ``secret-detection``;
* a pin that names a file which is no longer tracked, or a line past the end
  of that file, can never match and is pure noise in the review surface.

This module refuses both shapes before a tag is cut, so the red shows up on
the merge request that introduced the drift instead of on the release branch.
It is deliberately structural: it reads the tree, not the scanner, so it needs
no Gitleaks image and no network. Whether a *valid* pin still matches a live
finding is a scanner question and stays with the `secret-detection` job.

It also refuses the shapes the project forbids outright: a glob in the path
(`.gitleaksignore` is fingerprint-only, broad path or rule exclusions are
forbidden), a duplicate pin, and a malformed entry.
"""

from __future__ import annotations

import pathlib
import re
import subprocess
import sys


ROOT = pathlib.Path(__file__).resolve().parents[2]
GITLEAKSIGNORE = ROOT / ".gitleaksignore"

# A pin is exactly three colon-separated fields. Rule ids contain hyphens but
# no colons, and line numbers are decimal, so the split is unambiguous.
PIN_SHAPE = re.compile(r"^(?P<path>[^:]+):(?P<rule>[^:]+):(?P<line>\d+)$")
GLOB_CHARACTERS = frozenset("*?[]")


class PinError(ValueError):
    """A pin that cannot be parsed as a path:rule:line fingerprint."""


def read_pins(path: pathlib.Path = GITLEAKSIGNORE) -> list[str]:
    """The pin entries of a .gitleaksignore file, comments and blanks removed.

    A file that does not exist is reported by the caller rather than treated
    as an empty pin set: a missing .gitleaksignore would silently un-suppress
    every known current-tree finding.
    """
    pins: list[str] = []
    for raw in path.read_text(encoding="utf-8").splitlines():
        entry = raw.strip()
        if not entry or entry.startswith("#"):
            continue
        pins.append(entry)
    return pins


def parse_pin(pin: str) -> tuple[str, str, int]:
    """Split a pin into its path, rule id and 1-based line number."""
    match = PIN_SHAPE.match(pin)
    if match is None:
        raise PinError(
            f"{pin!r} is not a path:rule:line fingerprint; broad path or rule "
            "exclusions are forbidden in .gitleaksignore"
        )
    path = match.group("path")
    if set(path) & GLOB_CHARACTERS:
        raise PinError(
            f"{pin!r} uses a glob in its path; .gitleaksignore pins are exact "
            "fingerprints, never path allowlists"
        )
    return path, match.group("rule"), int(match.group("line"))


def tracked_files() -> set[str] | None:
    """Tracked repo-relative paths, or None when git cannot answer.

    A glob would also see untracked scratch files in a dirty checkout, so the
    tracked set is the only truth that matches what CI archives and scans.
    """
    try:
        result = subprocess.run(
            ["git", "ls-files"], cwd=ROOT, capture_output=True, text=True, check=False
        )
    except FileNotFoundError:
        return None
    if result.returncode != 0:
        return None
    return set(result.stdout.splitlines())


def check_pin(
    pin: str, tracked: set[str] | None, root: pathlib.Path = ROOT
) -> list[str]:
    """Every structural problem with one pin. Empty means the pin is well formed.

    A file that cannot be read is reported by the tracked-set or existence
    check instead, because a missing file has no line count to compare
    against. ``root`` exists so the checks can be exercised against a fixture
    tree rather than the repository itself.
    """
    try:
        path, _rule, line = parse_pin(pin)
    except PinError as error:
        return [str(error)]

    problems: list[str] = []
    if tracked is not None and path not in tracked:
        problems.append(
            f"{pin}: {path} is not tracked in this tree; a pin naming a file "
            "that no longer exists can never suppress a finding"
        )
        return problems

    target = root / path
    if not target.is_file():
        # No git binary to answer with; fall back to checkout existence.
        problems.append(
            f"{pin}: {path} does not exist in this checkout; a pin naming a "
            "file that no longer exists can never suppress a finding"
        )
        return problems

    try:
        line_count = len(target.read_text(encoding="utf-8", errors="replace").splitlines())
    except OSError as error:
        problems.append(f"{pin}: {path} could not be read ({error})")
        return problems

    if line < 1:
        problems.append(
            f"{pin}: line {line} is not a 1-based line number; the pin has "
            "drifted and now suppresses nothing"
        )
    elif line > line_count:
        problems.append(
            f"{pin}: line {line} is past the end of {path} ({line_count} lines); "
            "the pin has drifted and now suppresses nothing"
        )
    return problems


def validate_pins(
    pins: list[str],
    tracked: set[str] | None = None,
    root: pathlib.Path = ROOT,
) -> list[str]:
    """Every problem in a whole pin set, duplicates included."""
    if tracked is None:
        tracked = tracked_files()
    errors: list[str] = []
    seen: set[str] = set()
    for pin in pins:
        if pin in seen:
            errors.append(f"{pin}: duplicated pin; one fingerprint is enough")
            continue
        seen.add(pin)
        errors.extend(check_pin(pin, tracked, root))
    return errors


def main() -> int:
    if not GITLEAKSIGNORE.is_file():
        print(
            f"ERROR: {GITLEAKSIGNORE.relative_to(ROOT)} is missing; every known "
            "current-tree Gitleaks finding would go un-suppressed",
            file=sys.stderr,
        )
        return 1

    errors = validate_pins(read_pins())
    if errors:
        print("\n".join(f"ERROR: {error}" for error in errors), file=sys.stderr)
        return 1

    print(f"Validated {len(read_pins())} .gitleaksignore pins against the tree.")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
