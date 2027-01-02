#!/usr/bin/env python3
"""Repeatable dependency freshness inventory across tracked package roots.

WI#1359. The scanner enumerates every tracked first-party package root (Cargo
manifests and lockfiles, npm/Bun manifests and lockfiles, Go modules, Python
requirement files and ``pyproject`` projects), resolves the versions each
registry currently offers, and writes a deterministic machine-readable report
plus a compact human summary.

It is inventory and triage support, never an updater: nothing under the
repository is mutated, no registry is written to, and no upgrade is applied.
Registry errors, incomplete responses and rate limits are recorded and force
``complete: false`` plus a non-zero exit, so an unreachable registry can never
be reported as "everything is current".
"""

from __future__ import annotations

import argparse
import dataclasses
import datetime
import json
import pathlib
import re
import subprocess
import sys
import time
import tomllib
import urllib.error
import urllib.parse
import urllib.request
from typing import Callable, Iterable, Sequence

TOOL = "dependency-freshness"
SCHEMA = 1

USER_AGENT = (
    "lunarwing-dependency-freshness/1.0 "
    "(+https://git.lunarwing.org/lunarwing/lunarwing2)"
)

DEFAULT_TIMEOUT = 20.0
DEFAULT_RETRIES = 2
DEFAULT_MAX_RPS = 4.0
DEFAULT_MAX_AGE_DAYS = 14
DEFAULT_RETRY_BACKOFF = 1.5

CRATES_VERSIONS_API = "https://crates.io/api/v1/crates/{name}/versions"
NPM_PACKUMENT = "https://registry.npmjs.org/{name}"
PYPI_JSON = "https://pypi.org/pypi/{name}/json"
GO_PROXY_LIST = "https://proxy.golang.org/{module}/@v/list"
GO_PROXY_LATEST = "https://proxy.golang.org/{module}/@latest"

# ic/vendor/ is pinned third-party source replaced into the ic workspace by
# ic/.cargo/config.toml; its manifests and locks are not first-party roots.
EXCLUDED_PREFIXES = ("ic/vendor/",)
EXCLUDED_SEGMENTS = frozenset({"node_modules", "target", ".venv"})

# Coverage this scanner deliberately does not claim (WI#1359 proposed
# approach 3). Recorded in every report so a reader never mistakes the
# inventory for a complete supply-chain picture.
DEFERRED_COVERAGE = (
    {
        "scope": "container base images and pinned tool upstreams",
        "reason": (
            "image digests are pinned per Dockerfile ARG and reviewed by the "
            "worker promotion lanes; freshness needs registry digest tooling "
            "this scanner does not carry"
        ),
    },
    {
        "scope": "OS package pins (Debian snapshot, apt packages)",
        "reason": (
            "CI_DEBIAN_SNAPSHOT and the worker snapshot pins are validated by "
            "validate_config.py and refreshed deliberately; querying apt "
            "indices is out of scope for a manifest scanner"
        ),
    },
    {
        "scope": "git-sourced and path-sourced dependencies",
        "reason": (
            "no registry publishes a comparable version list; the report keeps "
            "the source and marks the entry unresolvable instead of guessing"
        ),
    },
)

EXIT_OK = 0
EXIT_INCOMPLETE = 1
EXIT_USAGE = 2
EXIT_STALE = 3


# --------------------------------------------------------------------------
# versions
# --------------------------------------------------------------------------


@dataclasses.dataclass(frozen=True)
class Version:
    """A parsed release version with a total order."""

    major: int
    minor: int
    patch: int
    pre: tuple = ()
    phase: int = 2
    phase_number: int = 0
    raw: str = ""

    @property
    def release(self) -> tuple:
        return (self.major, self.minor, self.patch)

    @property
    def is_prerelease(self) -> bool:
        return bool(self.pre) or self.phase in (0, 1)

    def sort_key(self) -> tuple:
        return (self.major, self.minor, self.patch, self.phase, self.phase_number, self.pre)

    def __lt__(self, other: "Version") -> bool:
        return self.sort_key() < other.sort_key()


_SEMVER_RE = re.compile(
    r"^v?(?P<major>\d+)\.(?P<minor>\d+)(?:\.(?P<patch>\d+))?"
    r"(?:-(?P<pre>[0-9A-Za-z.\-]+))?"
    r"(?:\+(?P<build>[0-9A-Za-z.\-]+))?$"
)

_PEP440_RE = re.compile(
    r"^v?(?P<release>\d+(?:\.\d+)*)"
    r"(?P<rest>[-_.]?(?:a|b|c|rc|alpha|beta|pre|preview|dev|post|rev|r)?"
    r"[-_.]?\d*(?:[-_.]?(?:a|b|c|rc|alpha|beta|pre|preview|dev|post|rev|r)"
    r"[-_.]?\d*)*)"
    r"(?:\+[0-9A-Za-z.\-_]+)?$"
)


def _pre_identifiers(text: str) -> tuple:
    identifiers = []
    for part in text.split("."):
        if part.isdigit():
            identifiers.append((0, int(part), ""))
        else:
            identifiers.append((1, 0, part))
    return tuple(identifiers)


def parse_semver(text: str) -> Version | None:
    match = _SEMVER_RE.match(text.strip())
    if not match:
        return None
    pre = match.group("pre")
    return Version(
        major=int(match.group("major")),
        minor=int(match.group("minor")),
        patch=int(match.group("patch") or 0),
        pre=_pre_identifiers(pre) if pre else (),
        phase=1 if pre else 2,
        raw=text.strip(),
    )


def parse_pep440(text: str) -> Version | None:
    match = _PEP440_RE.match(text.strip())
    if not match:
        return None
    release = [int(part) for part in match.group("release").split(".")]
    while len(release) < 3:
        release.append(0)
    rest = (match.group("rest") or "").lower()
    phase, number = 2, 0
    if "dev" in rest:
        phase = 0
        number = _trailing_int(rest.split("dev", 1)[1])
    elif re.search(r"(^|[-_.])(a|b|c|rc|alpha|beta|pre|preview)", rest):
        phase = 1
        number = _trailing_int(rest)
    elif re.search(r"(post|rev)", rest):
        phase = 3
        number = _trailing_int(rest.split("post", 1)[-1].split("rev", 1)[-1])
    return Version(
        major=release[0],
        minor=release[1],
        patch=release[2],
        pre=(),
        phase=phase,
        phase_number=number,
        raw=text.strip(),
    )


def _trailing_int(text: str) -> int:
    digits = re.findall(r"\d+", text)
    return int(digits[0]) if digits else 0


def parse_version(text: str, ecosystem: str) -> Version | None:
    if not isinstance(text, str) or not text.strip():
        return None
    if ecosystem == "python":
        return parse_pep440(text)
    return parse_semver(text)


def semver_compatible(base: Version, candidate: Version) -> bool:
    """Cargo/npm compatibility: same major, or same minor below 1.0."""
    if base.major >= 1:
        return candidate.major == base.major
    if base.minor >= 1:
        return candidate.major == 0 and candidate.minor == base.minor
    return (
        candidate.major == 0
        and candidate.minor == 0
        and candidate.patch == base.patch
    )


# --------------------------------------------------------------------------
# requirement ranges
# --------------------------------------------------------------------------


class Requirement:
    """A manifest range that may or may not be parseable."""

    def __init__(self, raw: str | None, ecosystem: str) -> None:
        self.raw = raw
        self.ecosystem = ecosystem
        self.clauses: list[list[tuple[str, Version]]] = []
        self.parse_error: str | None = None
        if raw is None:
            self.parse_error = "no requirement recorded"
            return
        if ecosystem == "python":
            self._parse_pep440(raw)
        else:
            self._parse_semver(raw)

    # -- parsing ---------------------------------------------------------
    def _parse_semver(self, raw: str) -> None:
        alternatives = [part.strip() for part in raw.split("||") if part.strip()]
        if not alternatives:
            self.parse_error = f"empty range {raw!r}"
            return
        for alternative in alternatives:
            constraints: list[tuple[str, Version]] = []
            for token in _split_range_tokens(alternative):
                parsed = _semver_token_constraints(token, self.ecosystem)
                if parsed is None:
                    self.parse_error = f"unparsed range token {token!r}"
                    self.clauses = []
                    return
                constraints.extend(parsed)
            self.clauses.append(constraints)

    def _parse_pep440(self, raw: str) -> None:
        specifiers = [part.strip() for part in raw.split(",") if part.strip()]
        constraints: list[tuple[str, Version]] = []
        for specifier in specifiers:
            match = re.match(r"^(===|==|!=|~=|>=|<=|>|<)\s*(.+)$", specifier)
            if not match:
                self.parse_error = f"unparsed specifier {specifier!r}"
                self.clauses = []
                return
            operator, text = match.group(1), match.group(2).strip()
            if text.endswith(".*"):
                text = text[:-2]
                operator = "=="
            version = parse_pep440(text)
            if version is None:
                self.parse_error = f"unparsed specifier version {text!r}"
                self.clauses = []
                return
            constraints.append((operator, version))
        self.clauses.append(constraints)

    # -- evaluation ------------------------------------------------------
    def matches(self, version: Version) -> bool | None:
        """True/False, or None when the range could not be parsed."""
        if self.parse_error or not self.clauses:
            return None
        for constraints in self.clauses:
            if all(_constraint_holds(op, bound, version) for op, bound in constraints):
                return True
        return False


def _split_range_tokens(text: str) -> list[str]:
    hyphen = re.match(r"^(\S+)\s+-\s+(\S+)$", text.strip())
    if hyphen:
        return [f">={hyphen.group(1)}", f"<={hyphen.group(2)}"]
    return [token for token in re.split(r"[\s,]+", text.strip()) if token]


def _semver_token_constraints(token: str, ecosystem: str) -> list[tuple[str, Version]] | None:
    token = token.strip()
    if token in {"*", "x", "X", ""}:
        return [(">=", Version(0, 0, 0, raw="0.0.0"))]
    if token.startswith(("npm:", "file:", "link:", "git", "http", "workspace:")):
        return None
    operator = ""
    for candidate in (">=", "<=", ">", "<", "=", "^", "~"):
        if token.startswith(candidate):
            operator = candidate
            token = token[len(candidate):].strip()
            break
    if not token:
        return None
    wildcard = re.match(r"^(\d+)(?:\.(\d+|x|X|\*))?(?:\.(x|X|\*))?$", token)
    if wildcard and (operator in {"", "^", "=", "~"}):
        lower, upper = _expand_partial(wildcard, operator)
        return [(">=", lower), ("<", upper)]
    version = parse_semver(token)
    if version is None:
        return None
    if operator in {"", "^"}:
        lower, upper = _caret_bounds(version)
        return [(">=", lower), ("<", upper)]
    if operator == "~":
        upper = Version(version.major, version.minor + 1, 0, raw="")
        return [(">=", version), ("<", upper)]
    if operator == "=":
        return [("==", version)]
    return [(operator, version)]


def _expand_partial(match: re.Match, operator: str) -> tuple[Version, Version]:
    major = int(match.group(1))
    minor_raw = match.group(2)
    patch_raw = match.group(3)
    minor = int(minor_raw) if minor_raw and minor_raw.isdigit() else None
    if operator == "~" and minor is not None:
        return Version(major, minor, 0), Version(major, minor + 1, 0)
    if minor is None:
        return Version(major, 0, 0), Version(major + 1, 0, 0)
    if patch_raw is None or not patch_raw.isdigit():
        return Version(major, minor, 0), Version(major, minor + 1, 0)
    return Version(major, minor, int(patch_raw)), Version(major, minor + 1, 0)


def _caret_bounds(version: Version) -> tuple[Version, Version]:
    if version.major >= 1:
        upper = Version(version.major + 1, 0, 0)
    elif version.minor >= 1:
        upper = Version(0, version.minor + 1, 0)
    else:
        upper = Version(0, 0, version.patch + 1)
    return version, upper


def _constraint_holds(operator: str, bound: Version, version: Version) -> bool:
    left, right = version.sort_key(), bound.sort_key()
    if operator == ">=":
        return left >= right
    if operator == ">":
        return left > right
    if operator == "<=":
        return left <= right
    if operator == "<":
        return left < right
    if operator == "!=":
        return left != right
    if operator == "==":
        return left == right
    if operator == "~=":
        upper = Version(bound.major, bound.minor + 1, 0)
        return left >= right and left < upper.sort_key()
    return False
