#!/usr/bin/env python3
"""WI#1127 worker exposure policy — static assertions for the kimi lane.

!3182 (the #1120 fix) binds this lane's unauthenticated health listener to
container loopback, but nothing in CI pinned it: the lane had no
exposure-policy assert at all, so reverting the ``--host`` default or dropping
a ``--host`` flag from a launcher would have merged silently.

This script is deliberately scoped to the health listener. The opencode2
assert's tunnel / share / wrapper checks describe a different lane
architecture and are not imported here.

Scope of the pin (the opencode2 ``check_health_bind`` does not cover the last
two, which is what the #1127 study-lane verification measured):

* launcher **discovery** rather than a hardcoded two-name list — a newly added
  launcher that starts ``health_server.py`` without ``--host 127.0.0.1`` must
  fail, not escape inspection;
* every discovered launcher that does not start ``health_server.py`` at all
  must fail, so deleting a launcher (or renaming the server out of the launch
  path) cannot silently leave the lane with no pinned launch site.

Run standalone::

    python3 kimicode4lunarwing/scripts/exposure_policy_assert.py \
        --lane kimicode4lunarwing
"""

from __future__ import annotations

import argparse
import re
import sys
from pathlib import Path

HEALTH_SERVER = "health_server.py"
LOOPBACK = "127.0.0.1"
# The launchers this lane is known to run the health server from. Discovery
# covers any launcher added later; this set pins what exists today, so deleting
# or renaming one is a failure rather than a silently narrower gate.
EXPECTED_LAUNCHERS = ("entrypoint.sh", "entrypoint-split.sh")
# The parser default must be an explicit --host argument whose default is
# exactly loopback: an explicit flag wins over the default, so neither half of
# the pin is trusted alone.
HOST_DEFAULT = re.compile(r'add_argument\(\s*["\']--host["\']\s*,\s*default=["\']([^"\']*)["\']')
HOST_FLAG = re.compile(r"--host[= ]+" + re.escape(LOOPBACK) + r"\b")
# A launcher may mention health_server.py without running it (a log line, an
# echo of a probe URL, a comment). Only real launch lines are pinned.
NON_LAUNCH_PREFIXES = ("log ", "echo ", "printf ", "die ", "warn ", "note ")


class PolicyViolation(Exception):
    """Every failed exposure-policy assertion, reported together."""


def _launcher_code(text: str) -> list[str]:
    """Return the launcher's code lines: comments and blanks dropped."""
    return [
        line
        for line in text.splitlines()
        if line.strip() and not line.lstrip().startswith("#")
    ]


def _launch_lines(code: list[str]) -> list[str]:
    return [
        line
        for line in code
        if HEALTH_SERVER in line
        and not line.lstrip().startswith(NON_LAUNCH_PREFIXES)
    ]


def check_health_default(lane: Path) -> list[str]:
    """The health server must default its bind to loopback."""
    server = lane / HEALTH_SERVER
    try:
        text = server.read_text(encoding="utf-8")
    except OSError as error:
        return [f"{server} unreadable: {error}"]
    default = HOST_DEFAULT.search(text)
    if default is None:
        return [f"{server} must keep an explicit --host default (WI#1127)"]
    if default.group(1) != LOOPBACK:
        return [
            f"{server} defaults --host to {default.group(1)!r}; the health "
            "listener is unauthenticated and must default to loopback (WI#1127)"
        ]
    return []


def discover_launchers(lane: Path) -> list[Path]:
    """The launchers to inspect, sorted for stable messages.

    Discovery rather than a hardcoded list: a launcher added later is inspected
    too (WI#1127 study-lane leg F). The launchers the lane has today are also
    pinned explicitly, so a missing one is a failure rather than a silently
    narrower gate (leg G).
    """
    discovered = set(lane.glob("entrypoint*.sh"))
    return sorted(discovered | {lane / name for name in EXPECTED_LAUNCHERS})


def check_launchers(lane: Path) -> list[str]:
    """Every launcher that starts the health server must pin it to loopback.

    An expected launcher that is absent, unreadable, or that starts no health
    server at all fails: the health server is what the orchestration probes
    depend on, so it may not be dropped or renamed out of the launch path. A
    launcher outside :data:`EXPECTED_LAUNCHERS` that never starts the server
    (the sourced task-setup helper, today) is not a health launcher and is not
    pinned — but if it ever starts one, every such line is checked.
    """
    problems: list[str] = []
    for launcher in discover_launchers(lane):
        expected = launcher.name in EXPECTED_LAUNCHERS
        try:
            text = launcher.read_text(encoding="utf-8")
        except OSError as error:
            problems.append(f"{launcher.name}: unreadable: {error}")
            continue
        launches = _launch_lines(_launcher_code(text))
        if not launches:
            if expected:
                problems.append(f"{launcher.name}: starts no {HEALTH_SERVER} at all")
            continue
        for line in launches:
            if not HOST_FLAG.search(line):
                problems.append(f"{launcher.name}: {line.strip()}")
    return problems


def check_health_bind(lane: Path) -> list[str]:
    """Both halves of the WI#1120 bind pin, enforced for the kimi lane."""
    return check_health_default(lane) + check_launchers(lane)


def assert_policy(lane: Path) -> None:
    """Raise :class:`PolicyViolation` when the lane violates the policy."""
    problems = check_health_bind(lane)
    if problems:
        raise PolicyViolation(
            "kimi worker exposure policy violated (WI#1127):\n  - "
            + "\n  - ".join(problems)
        )


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument(
        "--lane",
        type=Path,
        default=Path(__file__).resolve().parents[1],
        help="kimi lane root (default: the directory above scripts/)",
    )
    args = parser.parse_args()
    lane = args.lane.resolve()
    try:
        assert_policy(lane)
    except PolicyViolation as error:
        print(f"ERROR: {error}", file=sys.stderr)
        return 1
    print(f"kimi exposure policy: all checks passed for {lane}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
